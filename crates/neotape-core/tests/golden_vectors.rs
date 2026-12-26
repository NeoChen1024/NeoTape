//! Independent golden-vector conformance tests for `neotape-core`.
//!
//! All expected digests, 512-byte frame records, and Ed25519 signatures under
//! `tests/vectors/golden/` are generated independently by `tests/vectors/gen_vectors.py`
//! using system `b3sum` and out-of-tree `3rdparty/signify`.

use std::fs;
use std::path::{Path, PathBuf};

use neotape_core::common::{CREATED_UTC_UNSPECIFIED, hex_decode_fixed, hex_encode};
use neotape_core::format::{
    ArchiveEndSideband, ChannelType, FLAG_END, FLAG_SIDEBAND, FLAG_SIGNED, FormatError,
    PayloadKind, build_record, default_header_template, derive_archive_uid, rebind_record_volume,
    verify_record_integrity,
};
use neotape_core::signature::{
    AUTH_RESPONSE_SIZE, SignifyPublicKey, SignatureError, TrustedKeyRing, load_signify_public_key,
    load_signify_secret_key, sign_auth_response, sign_frame_hash, verify_auth_response,
    verify_frame_hash_signature,
};
use neotape_core::validate::{
    FrameDecision, FrameValidator, SignaturePolicy, SignatureStatus, ValidationError,
    ValidationMode,
};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn golden_dir() -> PathBuf {
    repo_root().join("tests/vectors/golden")
}

fn keys_dir() -> PathBuf {
    repo_root().join("tests/vectors/keys")
}

/// Minimal dependency-free JSON string value extractor for our flat golden `manifest.json`.
fn manifest_hex_field(manifest: &str, key: &str) -> String {
    let needle = format!("\"{key}\": \"");
    let start = manifest
        .find(&needle)
        .unwrap_or_else(|| panic!("missing key {key} in manifest.json"))
        + needle.len();
    let end = manifest[start..].find('"').expect("closing quote") + start;
    manifest[start..end].to_owned()
}

#[test]
fn archive_uid_derivation_matches_b3sum_golden_vectors() {
    let manifest = fs::read_to_string(golden_dir().join("manifest.json")).unwrap();
    let zero = [0u8; 32];

    let uid_full = derive_archive_uid(
        PayloadKind::Pax,
        4,
        "golden-full",
        &zero,
        1_718_400_000,
        b"salt-full-01",
    )
    .unwrap();
    let expected_full = hex_decode_fixed::<32>(
        &manifest_hex_field(&manifest, "archive_uid_hex"),
        "archive_uid_hex",
    )
    .unwrap();
    assert_eq!(uid_full, expected_full);

    let uid_dep = derive_archive_uid(
        PayloadKind::Raw,
        256,
        "golden-inc-raw",
        &uid_full,
        CREATED_UTC_UNSPECIFIED,
        b"salt-dep-02",
    )
    .unwrap();
    // Look up dependent expected_uid_hex inside the dependent section.
    let dep_section = &manifest[manifest.find("\"dependent\"").unwrap()..];
    let expected_dep = hex_decode_fixed::<32>(
        &manifest_hex_field(dep_section, "expected_uid_hex"),
        "expected_uid_hex",
    )
    .unwrap();
    assert_eq!(uid_dep, expected_dep);
}

#[test]
fn signify_keys_and_104b_auth_response_match_3rdparty_signify() {
    let manifest = fs::read_to_string(golden_dir().join("manifest.json")).unwrap();
    let nopass_pub = load_signify_public_key(&keys_dir().join("test_nopass.pub")).unwrap();
    let nopass_sec = load_signify_secret_key(&keys_dir().join("test_nopass.sec"), None).unwrap();
    assert_eq!(nopass_pub.key_id, nopass_sec.key_id);
    assert_eq!(
        nopass_pub.verifying_key,
        nopass_sec.public_key().verifying_key
    );
    assert_eq!(
        hex_encode(&nopass_pub.key_id),
        manifest_hex_field(&manifest, "nopass_key_id_hex")
    );
    assert_eq!(
        hex_encode(nopass_pub.verifying_key.as_bytes()),
        manifest_hex_field(&manifest, "nopass_pubkey_hex")
    );

    // Encrypted secret key checks: missing passphrase, wrong passphrase, right passphrase.
    assert!(matches!(
        load_signify_secret_key(&keys_dir().join("test_pass.sec"), None),
        Err(SignatureError::PassphraseRequired)
    ));
    assert!(matches!(
        load_signify_secret_key(&keys_dir().join("test_pass.sec"), Some(b"")),
        Err(SignatureError::EmptyPassphrase)
    ));
    assert!(matches!(
        load_signify_secret_key(&keys_dir().join("test_pass.sec"), Some(b"wrong-pass")),
        Err(SignatureError::IncorrectPassphrase)
    ));
    let pass_pub = load_signify_public_key(&keys_dir().join("test_pass.pub")).unwrap();
    let pass_sec =
        load_signify_secret_key(&keys_dir().join("test_pass.sec"), Some(b"neotape-test-pass"))
            .unwrap();
    assert_eq!(pass_pub.key_id, pass_sec.key_id);
    assert_eq!(pass_pub.verifying_key, pass_sec.public_key().verifying_key);

    // TrustedKeyRing must reject duplicate 8-byte key IDs mapping to distinct public keys.
    let second_pub = load_signify_public_key(&keys_dir().join("test_second.pub")).unwrap();
    let mut ring = TrustedKeyRing::new();
    ring.insert(nopass_pub.clone()).unwrap();
    ring.insert(nopass_pub.clone()).unwrap(); // identical key is idempotent
    ring.insert(second_pub.clone()).unwrap();
    let colliding = SignifyPublicKey {
        key_id: nopass_pub.key_id,
        verifying_key: second_pub.verifying_key,
        comment: "collision".to_owned(),
    };
    assert!(matches!(
        ring.insert(colliding),
        Err(SignatureError::DuplicateKeyId(_))
    ));

    // Exact byte-for-byte RFC 8032 match on 104-byte auth_response against 3rdparty/signify.
    let nonce = hex_decode_fixed::<32>(&manifest_hex_field(&manifest, "auth_nonce_hex"), "nonce")
        .unwrap();
    let uid = hex_decode_fixed::<32>(
        &manifest_hex_field(&manifest, "auth_archive_uid_hex"),
        "uid",
    )
    .unwrap();
    let golden_resp = hex_decode_fixed::<AUTH_RESPONSE_SIZE>(
        &manifest_hex_field(&manifest, "auth_response_104_hex"),
        "auth_response",
    )
    .unwrap();
    let rust_resp = sign_auth_response(&nopass_sec, &nonce, &uid).unwrap();
    assert_eq!(rust_resp, golden_resp);

    let (authed_archive, authed_key_id) = verify_auth_response(&golden_resp, &nonce, &ring).unwrap();
    assert_eq!(authed_archive, uid);
    assert_eq!(authed_key_id, nopass_pub.key_id);

    // Mutating archive_uid or nonce must fail verification.
    let mut tampered = golden_resp;
    tampered[0] ^= 0x01;
    assert!(matches!(
        verify_auth_response(&tampered, &nonce, &ring),
        Err(SignatureError::InvalidSignature)
    ));
}

#[test]
fn unsigned_archive_replay_and_rust_encoder_match_golden_bytes() {
    let manifest = fs::read_to_string(golden_dir().join("manifest.json")).unwrap();
    let f0 = fs::read(golden_dir().join("unsigned_f0_meta.bin")).unwrap();
    let f1 = fs::read(golden_dir().join("unsigned_f1_content.bin")).unwrap();
    let f1_rep = fs::read(golden_dir().join("unsigned_f1_replay_vol2.bin")).unwrap();
    let f2 = fs::read(golden_dir().join("unsigned_f2_end.bin")).unwrap();

    // Validate full stream including volume-2 replay of frame 1.
    let mut validator =
        FrameValidator::new(ValidationMode::Normal, SignaturePolicy::IntegrityOnly).unwrap();
    let d0 = validator.validate_record(&f0).unwrap();
    assert!(matches!(d0, FrameDecision::Accepted { is_replay: false, .. }));
    let d1 = validator.validate_record(&f1).unwrap();
    let (h1, lh1) = match d1 {
        FrameDecision::Accepted {
            header,
            logical_hash,
            is_replay: false,
            ..
        } => (header, logical_hash),
        other => panic!("unexpected {other:?}"),
    };
    let d1_rep = validator.validate_record(&f1_rep).unwrap();
    assert!(matches!(
        d1_rep,
        FrameDecision::Accepted {
            is_replay: true,
            ..
        }
    ));
    let d2 = validator.validate_record(&f2).unwrap();
    assert!(matches!(d2, FrameDecision::Accepted { is_replay: false, .. }));
    assert!(validator.archive_closed());
    assert_eq!(
        hex_encode(&validator.archive_digest()),
        manifest_hex_field(&manifest, "archive_digest_hex")
    );

    // Verify Rust `build_record` + `rebind_record_volume` reproduce golden bytes bit-for-bit.
    let payload = b"NeoTape golden archive payload 01234567\n";
    let (mut built_rec, built_logical, built_frame_hash) =
        build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h1, payload, None).unwrap();
    assert_eq!(built_rec, f1);
    assert_eq!(built_logical, lh1);
    assert_eq!(
        hex_encode(&built_frame_hash),
        manifest_hex_field(&manifest, "f1_frame_hash_hex")
    );

    let rep_fh = rebind_record_volume::<fn(&[u8; 32]) -> [u8; 72]>(
        &mut built_rec,
        2,
        &built_logical,
        None,
    )
    .unwrap();
    assert_eq!(built_rec, f1_rep);
    assert_eq!(
        hex_encode(&rep_fh),
        manifest_hex_field(&manifest, "f1_replay_frame_hash_hex")
    );
}

#[test]
fn signed_golden_archive_matches_3rdparty_signify_byte_for_byte() {
    let s0 = fs::read(golden_dir().join("signed_f0_content.bin")).unwrap();
    let s1 = fs::read(golden_dir().join("signed_f1_end.bin")).unwrap();

    let nopass_pub = load_signify_public_key(&keys_dir().join("test_nopass.pub")).unwrap();
    let nopass_sec = load_signify_secret_key(&keys_dir().join("test_nopass.sec"), None).unwrap();
    let mut ring = TrustedKeyRing::new();
    ring.insert(nopass_pub.clone()).unwrap();

    let mut validator =
        FrameValidator::new(ValidationMode::Normal, SignaturePolicy::RequireSigned(ring)).unwrap();
    let d0 = validator.validate_record(&s0).unwrap();
    let h0 = match d0 {
        FrameDecision::Accepted {
            header,
            signature_status: SignatureStatus::Verified,
            ..
        } => header,
        other => panic!("unexpected {other:?}"),
    };
    assert!(verify_frame_hash_signature(
        &h0.signature,
        &h0.frame_hash,
        &nopass_pub
    ));
    let d1 = validator.validate_record(&s1).unwrap();
    assert!(matches!(
        d1,
        FrameDecision::Accepted {
            signature_status: SignatureStatus::Verified,
            ..
        }
    ));
    assert!(validator.archive_closed());

    // Rust deterministic Ed25519 signing must match 3rdparty/signify byte-for-byte.
    let (rust_s0, _, _) =
        build_record(&h0, b"signed-frame-payload", Some(|fh: &[u8; 32]| sign_frame_hash(&nopass_sec, fh)))
            .unwrap();
    assert_eq!(rust_s0, s0);
}

#[test]
fn dependent_raw_archive_accepts_zero_volume_seq_and_warns_base_uid() {
    let d0 = fs::read(golden_dir().join("dep_raw_f0_content.bin")).unwrap();
    let d1 = fs::read(golden_dir().join("dep_raw_f1_end.bin")).unwrap();

    let mut validator =
        FrameValidator::new(ValidationMode::Normal, SignaturePolicy::IntegrityOnly).unwrap();
    match validator.validate_record(&d0).unwrap() {
        FrameDecision::Accepted {
            header, warnings, ..
        } => {
            assert_eq!(header.volume_seq_num, 0);
            assert!(header.has_base_archive());
            assert!(
                warnings.iter().any(|w| w.contains("base_archive_uid")),
                "expected base_archive_uid warning, got {warnings:?}"
            );
        }
        other => panic!("unexpected {other:?}"),
    }
    assert!(validator.validate_record(&d1).is_ok());
    assert!(validator.archive_closed());
}

#[test]
fn all_24_single_violation_negative_golden_frames_fail_for_exact_reason() {
    type ErrorPredicate = fn(&FormatError) -> bool;
    let cases: &[(&str, ErrorPredicate)] = &[
        ("bad_magic", |e| matches!(e, FormatError::InvalidMagic)),
        ("bad_header_version", |e| {
            matches!(e, FormatError::UnsupportedHeaderVersion(2))
        }),
        ("bad_payload_kind", |e| {
            matches!(e, FormatError::InvalidPayloadKind(3))
        }),
        ("bad_block_size_low", |e| {
            matches!(e, FormatError::InvalidBlockSizeKib(3))
        }),
        ("bad_archive_reserved0", |e| {
            matches!(e, FormatError::NonZeroReserved("_archive_reserved0"))
        }),
        ("bad_archive_name_no_nul", |e| {
            matches!(e, FormatError::ArchiveNameMissingNul)
        }),
        ("bad_archive_name_nonzero_after_nul", |e| {
            matches!(e, FormatError::ArchiveNameNonZeroPadding)
        }),
        ("bad_archive_name_invalid_utf8", |e| {
            matches!(e, FormatError::ArchiveNameInvalidUtf8)
        }),
        ("bad_archive_uid_zero", |e| {
            matches!(e, FormatError::ZeroArchiveUid)
        }),
        ("bad_base_equals_uid", |e| {
            matches!(e, FormatError::BaseEqualsArchiveUid)
        }),
        ("bad_archive_reserved1", |e| {
            matches!(e, FormatError::NonZeroReserved("_archive_reserved1"))
        }),
        ("bad_channel_type", |e| {
            matches!(e, FormatError::InvalidChannelType(3))
        }),
        ("bad_frame_reserved0", |e| {
            matches!(e, FormatError::NonZeroReserved("_frame_reserved0"))
        }),
        ("bad_payload_size_overflow", |e| {
            matches!(e, FormatError::PayloadSizeOverflow { .. })
        }),
        ("bad_short_non_end", |e| {
            matches!(e, FormatError::ShortNonEndFrame { .. })
        }),
        ("bad_flags_reserved_bit63", |e| {
            matches!(e, FormatError::ReservedFlagsSet(_))
        }),
        ("bad_reserved_208", |e| {
            matches!(e, FormatError::NonZeroReserved("_reserved"))
        }),
        ("bad_sideband_flag_on_content", |e| {
            matches!(
                e,
                FormatError::InvalidSidebandForChannel(ChannelType::Content)
            )
        }),
        ("bad_sideband_nonzero_no_flag", |e| {
            matches!(
                e,
                FormatError::InvalidSidebandForChannel(ChannelType::Content)
            )
        }),
        ("bad_archive_end_sideband_reserved", |e| {
            matches!(e, FormatError::NonZeroSidebandReserved)
        }),
        ("bad_unsigned_nonzero_sig", |e| {
            matches!(e, FormatError::SignatureWithoutFlag)
        }),
        ("bad_signed_zero_sig", |e| {
            matches!(e, FormatError::SignedFlagWithZeroSignature)
        }),
        ("bad_payload_padding_nonzero", |e| {
            matches!(e, FormatError::NonZeroPayloadPadding)
        }),
        ("bad_frame_hash", |e| {
            matches!(e, FormatError::FrameHashMismatch)
        }),
    ];

    for (name, check) in cases {
        let data = fs::read(golden_dir().join(format!("neg_{name}.bin"))).unwrap();
        let err = verify_record_integrity(&data)
            .expect_err(&format!("expected negative vector {name} to fail"));
        assert!(check(&err), "negative vector {name} failed with wrong error: {err:?}");
    }
}

#[test]
fn validator_enforces_conflicting_replay_advisory_metadata_and_pinned_uid() {
    let f0 = fs::read(golden_dir().join("unsigned_f0_meta.bin")).unwrap();
    let f1 = fs::read(golden_dir().join("unsigned_f1_content.bin")).unwrap();
    let f2 = fs::read(golden_dir().join("unsigned_f2_end.bin")).unwrap();

    // Conflicting replay at global_seq=1 must be rejected.
    let (h1, _) = verify_record_integrity(&f1).unwrap();
    let mut h1_conflict = h1.clone();
    h1_conflict.volume_seq_num = 2;
    let (bad_rep, _, _) =
        build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h1_conflict, b"DIFFERENT PAYLOAD!!", None)
            .unwrap();
    let mut v =
        FrameValidator::new(ValidationMode::Normal, SignaturePolicy::IntegrityOnly).unwrap();
    v.validate_record(&f0).unwrap();
    v.validate_record(&f1).unwrap();
    assert!(matches!(
        v.validate_record(&bad_rep),
        Err(ValidationError::Replay(_))
    ));

    // Pinned archive_uid rejects mismatched archive immediately.
    let mut pinned =
        FrameValidator::new(ValidationMode::Normal, SignaturePolicy::IntegrityOnly).unwrap();
    pinned.pin_archive_uid([0xEEu8; 32]);
    assert!(matches!(
        pinned.validate_record(&f0),
        Err(ValidationError::IdentityMismatch(_))
    ));

    // Advisory Metadata Exception in Restore mode downgrades damaged unsigned ch_metadata
    // and its cascading archive_digest mismatch, while keeping ch_content intact.
    let mut damaged_f0 = f0.clone();
    damaged_f0[512] ^= 0xFF;
    let mut restore_v =
        FrameValidator::new(ValidationMode::Restore, SignaturePolicy::IntegrityOnly).unwrap();
    assert!(matches!(
        restore_v.validate_record(&damaged_f0).unwrap(),
        FrameDecision::AdvisoryMetadataDropped { .. }
    ));
    assert!(matches!(
        restore_v.validate_record(&f1).unwrap(),
        FrameDecision::Accepted {
            is_replay: false,
            ..
        }
    ));
    match restore_v.validate_record(&f2).unwrap() {
        FrameDecision::Accepted { warnings, .. } => {
            assert!(
                warnings.iter().any(|w| w.contains("archive_digest")),
                "expected archive_digest downgrade warning, got {warnings:?}"
            );
        }
        other => panic!("unexpected {other:?}"),
    }

    // Multi-archive sequence: same archive_uid after archive_end rejected; new uid accepted.
    let mut multi =
        FrameValidator::new(ValidationMode::Normal, SignaturePolicy::IntegrityOnly).unwrap();
    multi.validate_record(&f0).unwrap();
    multi.validate_record(&f1).unwrap();
    multi.validate_record(&f2).unwrap();
    assert!(matches!(
        multi.validate_record(&f0),
        Err(ValidationError::ArchiveEnd(_))
    ));

    let uid2 = [0xABu8; 32];
    let mut new_h = default_header_template(
        PayloadKind::Raw,
        4,
        "second-archive".to_owned(),
        uid2,
        [0u8; 32],
        1_718_500_000,
    );
    new_h.flags = FLAG_END;
    let (n0, nlh0, _) =
        build_record::<fn(&[u8; 32]) -> [u8; 72]>(&new_h, b"second", None).unwrap();
    let mut new_end = default_header_template(
        PayloadKind::Raw,
        4,
        "second-archive".to_owned(),
        uid2,
        [0u8; 32],
        1_718_500_000,
    );
    new_end.channel_type = ChannelType::ArchiveEnd;
    new_end.flags = FLAG_END | FLAG_SIDEBAND;
    new_end.global_frame_seq_num = 1;
    let chain = neotape_core::format::chain_archive_digest_step(&[0u8; 32], &nlh0);
    new_end.sideband_data = ArchiveEndSideband {
        total_slices: 1,
        total_content_bytes: 6,
        archive_digest: chain,
    }
    .encode();
    let (n1, _, _) = build_record::<fn(&[u8; 32]) -> [u8; 72]>(&new_end, &[], None).unwrap();
    assert!(multi.validate_record(&n0).is_ok());
    assert!(multi.validate_record(&n1).is_ok());
    assert!(multi.archive_closed());
    let _ = FLAG_SIGNED;
}
