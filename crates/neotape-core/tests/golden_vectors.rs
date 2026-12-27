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
    PayloadKind, build_record, chain_archive_digest_step, default_header_template,
    derive_archive_uid, rebind_record_volume, verify_record_integrity,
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

    let second_pub = load_signify_public_key(&keys_dir().join("test_second.pub")).unwrap();
    let mut ring = TrustedKeyRing::new();
    ring.insert(nopass_pub.clone()).unwrap();
    ring.insert(nopass_pub.clone()).unwrap();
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
    let f1 = fs::read(golden_dir().join("unsigned_f1_catalog.bin")).unwrap();
    let f2 = fs::read(golden_dir().join("unsigned_f2_content.bin")).unwrap();
    let f2_rep = fs::read(golden_dir().join("unsigned_f2_replay_vol2.bin")).unwrap();
    let f3 = fs::read(golden_dir().join("unsigned_f3_end.bin")).unwrap();

    // Validate full 1-based stream including volume-2 replay of frame 2.
    let mut validator =
        FrameValidator::new(ValidationMode::Normal, SignaturePolicy::IntegrityOnly).unwrap();
    let d1 = validator.validate_record(&f1).unwrap();
    assert!(matches!(d1, FrameDecision::Accepted { is_replay: false, .. }));
    let d2 = validator.validate_record(&f2).unwrap();
    let (h2, lh2) = match d2 {
        FrameDecision::Accepted {
            header,
            logical_hash,
            is_replay: false,
            ..
        } => (header, logical_hash),
        other => panic!("unexpected {other:?}"),
    };
    let d2_rep = validator.validate_record(&f2_rep).unwrap();
    assert!(matches!(
        d2_rep,
        FrameDecision::Accepted {
            is_replay: true,
            ..
        }
    ));
    let d3 = validator.validate_record(&f3).unwrap();
    assert!(matches!(d3, FrameDecision::Accepted { is_replay: false, .. }));
    assert!(validator.archive_closed());
    assert_eq!(
        hex_encode(&validator.archive_digest()),
        manifest_hex_field(&manifest, "archive_digest_hex")
    );

    // Multi-frame replay ending at archive_end after archive is closed must be suppressed cleanly.
    assert!(matches!(
        validator.validate_record(&f2_rep).unwrap(),
        FrameDecision::Accepted {
            is_replay: true,
            ..
        }
    ));
    assert!(matches!(
        validator.validate_record(&f3).unwrap(),
        FrameDecision::Accepted {
            is_replay: true,
            ..
        }
    ));
    assert!(validator.archive_closed());

    // Verify Rust `build_record` + `rebind_record_volume` reproduce golden bytes bit-for-bit.
    let payload = b"NeoTape golden archive payload 01234567\n";
    let (mut built_rec, built_logical, built_frame_hash) =
        build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h2, payload, None).unwrap();
    assert_eq!(built_rec, f2);
    assert_eq!(built_logical, lh2);
    assert_eq!(
        hex_encode(&built_frame_hash),
        manifest_hex_field(&manifest, "f2_frame_hash_hex")
    );

    let rep_fh = rebind_record_volume::<fn(&[u8; 32]) -> [u8; 72]>(
        &mut built_rec,
        2,
        &built_logical,
        None,
    )
    .unwrap();
    assert_eq!(built_rec, f2_rep);
    assert_eq!(
        hex_encode(&rep_fh),
        manifest_hex_field(&manifest, "f2_replay_frame_hash_hex")
    );
}

#[test]
fn signed_golden_archive_matches_3rdparty_signify_byte_for_byte() {
    let s1 = fs::read(golden_dir().join("signed_f1_content.bin")).unwrap();
    let s2 = fs::read(golden_dir().join("signed_f2_end.bin")).unwrap();

    let nopass_pub = load_signify_public_key(&keys_dir().join("test_nopass.pub")).unwrap();
    let nopass_sec = load_signify_secret_key(&keys_dir().join("test_nopass.sec"), None).unwrap();
    let mut ring = TrustedKeyRing::new();
    ring.insert(nopass_pub.clone()).unwrap();

    let mut validator =
        FrameValidator::new(ValidationMode::Normal, SignaturePolicy::RequireSigned(ring)).unwrap();
    let d1 = validator.validate_record(&s1).unwrap();
    let h1 = match d1 {
        FrameDecision::Accepted {
            header,
            signature_status: SignatureStatus::Verified,
            ..
        } => header,
        other => panic!("unexpected {other:?}"),
    };
    assert!(verify_frame_hash_signature(
        &h1.signature,
        &h1.frame_hash,
        &nopass_pub
    ));
    let d2 = validator.validate_record(&s2).unwrap();
    assert!(matches!(
        d2,
        FrameDecision::Accepted {
            signature_status: SignatureStatus::Verified,
            ..
        }
    ));
    assert!(validator.archive_closed());

    let (rust_s1, _, _) = build_record(
        &h1,
        b"signed-frame-payload",
        Some(|fh: &[u8; 32]| sign_frame_hash(&nopass_sec, fh)),
    )
    .unwrap();
    assert_eq!(rust_s1, s1);
}

#[test]
fn dependent_raw_archive_accepts_zero_volume_seq_and_warns_base_uid() {
    let d1 = fs::read(golden_dir().join("dep_raw_f1_content.bin")).unwrap();
    let d2 = fs::read(golden_dir().join("dep_raw_f2_end.bin")).unwrap();

    let mut validator =
        FrameValidator::new(ValidationMode::Normal, SignaturePolicy::IntegrityOnly).unwrap();
    match validator.validate_record(&d1).unwrap() {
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
    assert!(validator.validate_record(&d2).is_ok());
    assert!(validator.archive_closed());
}

type ErrorPredicate = fn(&FormatError) -> bool;

const NEGATIVE_GOLDEN_CASES: &[(&str, ErrorPredicate)] = &[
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
    ("bad_block_size_high", |e| {
        matches!(e, FormatError::InvalidBlockSizeKib(8193))
    }),
    ("bad_record_size_mismatch", |e| {
        matches!(
            e,
            FormatError::RecordSizeMismatch {
                actual: 4096,
                expected: 8192
            }
        )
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
    ("bad_global_seq_zero", |e| {
        matches!(e, FormatError::ZeroGlobalFrameSeqNum)
    }),
    ("bad_content_slice_zero", |e| {
        matches!(e, FormatError::InvalidSequenceForChannel(_))
    }),
    ("bad_content_ch_seq_zero", |e| {
        matches!(e, FormatError::InvalidSequenceForChannel(_))
    }),
    ("bad_catalog_slice_nonzero", |e| {
        matches!(e, FormatError::InvalidSequenceForChannel(_))
    }),
    ("bad_catalog_ch_seq_zero", |e| {
        matches!(e, FormatError::InvalidSequenceForChannel(_))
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
    ("bad_archive_end_no_end_flag", |e| {
        matches!(e, FormatError::InvalidArchiveEnd(_))
    }),
    ("bad_archive_end_no_sideband_flag", |e| {
        matches!(
            e,
            FormatError::InvalidSidebandForChannel(ChannelType::ArchiveEnd)
        )
    }),
    ("bad_archive_end_slice_nonzero", |e| {
        matches!(e, FormatError::InvalidArchiveEnd(_))
    }),
    ("bad_archive_end_ch_seq_nonzero", |e| {
        matches!(e, FormatError::InvalidArchiveEnd(_))
    }),
    ("bad_archive_end_payload_nonzero", |e| {
        matches!(e, FormatError::InvalidArchiveEnd(_))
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

#[test]
fn all_36_single_violation_negative_golden_frames_fail_for_exact_reason() {
    let disk_neg_count = fs::read_dir(golden_dir())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            let path = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with("neg_")
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("bin"))
        })
        .count();
    assert_eq!(NEGATIVE_GOLDEN_CASES.len(), 36);
    assert_eq!(disk_neg_count, NEGATIVE_GOLDEN_CASES.len());

    for (name, check) in NEGATIVE_GOLDEN_CASES {
        let data = fs::read(golden_dir().join(format!("neg_{name}.bin"))).unwrap();
        let err = verify_record_integrity(&data)
            .expect_err(&format!("expected negative vector {name} to fail"));
        assert!(
            check(&err),
            "negative vector {name} failed with wrong error: {err:?}"
        );
    }
}

#[test]
fn validator_enforces_catalog_ordering_replays_advisory_drop_and_empty_archives() {
    let f1 = fs::read(golden_dir().join("unsigned_f1_catalog.bin")).unwrap();
    let f2 = fs::read(golden_dir().join("unsigned_f2_content.bin")).unwrap();
    let f3 = fs::read(golden_dir().join("unsigned_f3_end.bin")).unwrap();

    // Conflicting replay at global_seq=2 must be rejected.
    let (h2, _) = verify_record_integrity(&f2).unwrap();
    let mut h2_conflict = h2.clone();
    h2_conflict.volume_seq_num = 2;
    let (bad_rep, _, _) =
        build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h2_conflict, b"DIFFERENT PAYLOAD!!", None)
            .unwrap();
    let mut v =
        FrameValidator::new(ValidationMode::Normal, SignaturePolicy::IntegrityOnly).unwrap();
    v.validate_record(&f1).unwrap();
    v.validate_record(&f2).unwrap();
    assert!(matches!(
        v.validate_record(&bad_rep),
        Err(ValidationError::Replay(_))
    ));

    // ch_catalog after ch_content MUST be rejected (no interleaving, leading catalog only).
    let mut late_cat_h = h2.clone();
    late_cat_h.channel_type = ChannelType::Catalog;
    late_cat_h.slice_seq_num = 0;
    late_cat_h.global_frame_seq_num = 3;
    late_cat_h.channel_frame_seq_num = 1;
    late_cat_h.flags = FLAG_END;
    let (late_cat, _, _) =
        build_record::<fn(&[u8; 32]) -> [u8; 72]>(&late_cat_h, b"late-catalog", None).unwrap();
    assert!(matches!(
        v.validate_record(&late_cat),
        Err(ValidationError::ChannelOrdering(_))
    ));

    // Pinned archive_uid rejects mismatched archive immediately.
    let mut pinned =
        FrameValidator::new(ValidationMode::Normal, SignaturePolicy::IntegrityOnly).unwrap();
    pinned.pin_archive_uid([0xEEu8; 32]);
    assert!(matches!(
        pinned.validate_record(&f1),
        Err(ValidationError::IdentityMismatch(_))
    ));

    // Advisory Catalog Exception in Restore mode downgrades damaged unsigned ch_catalog,
    // allows a subsequent clean replay of that catalog frame without colliding against the
    // corrupt hash, and downgrades the cascading archive_digest mismatch while keeping
    // ch_content intact.
    let mut damaged_f1 = f1.clone();
    damaged_f1[512] ^= 0xFF;
    let mut restore_v =
        FrameValidator::new(ValidationMode::Restore, SignaturePolicy::IntegrityOnly).unwrap();
    assert!(matches!(
        restore_v.validate_record(&damaged_f1).unwrap(),
        FrameDecision::AdvisoryCatalogDropped { .. }
    ));
    assert!(matches!(
        restore_v.validate_record(&f1).unwrap(),
        FrameDecision::Accepted {
            is_replay: true,
            ..
        }
    ));
    assert!(matches!(
        restore_v.validate_record(&f2).unwrap(),
        FrameDecision::Accepted {
            is_replay: false,
            ..
        }
    ));
    match restore_v.validate_record(&f3).unwrap() {
        FrameDecision::Accepted { warnings, .. } => {
            assert!(
                warnings.iter().any(|w| w.contains("archive_digest")),
                "expected archive_digest downgrade warning, got {warnings:?}"
            );
        }
        other => panic!("unexpected {other:?}"),
    }

    // Salvage mode (B3): pins to first archive_uid, suppresses replays across volumes,
    // ignores foreign archive_uid frames, and marks archive_closed on valid archive_end.
    let f2_rep = fs::read(golden_dir().join("unsigned_f2_replay_vol2.bin")).unwrap();
    let foreign_d1 = fs::read(golden_dir().join("dep_raw_f1_content.bin")).unwrap();
    let mut salvage_v =
        FrameValidator::new(ValidationMode::Salvage, SignaturePolicy::IntegrityOnly).unwrap();
    assert!(matches!(
        salvage_v.validate_record(&f2).unwrap(),
        FrameDecision::Accepted { .. }
    ));
    assert!(matches!(
        salvage_v.validate_record(&f2_rep).unwrap(),
        FrameDecision::Accepted {
            is_replay: true,
            ..
        }
    ));
    assert!(matches!(
        salvage_v.validate_record(&foreign_d1).unwrap(),
        FrameDecision::SalvageSkipped { .. }
    ));
    assert!(matches!(
        salvage_v.validate_record(&f3).unwrap(),
        FrameDecision::Accepted { .. }
    ));
    assert!(salvage_v.archive_closed());
}

#[test]
fn validator_handles_catalog_only_and_multi_archive_empty_sequences() {
    let f1 = fs::read(golden_dir().join("unsigned_f1_catalog.bin")).unwrap();
    let f2 = fs::read(golden_dir().join("unsigned_f2_content.bin")).unwrap();
    let f3 = fs::read(golden_dir().join("unsigned_f3_end.bin")).unwrap();
    let (h2, _) = verify_record_integrity(&f2).unwrap();

    // Catalog-only archive: ch_catalog frame 1 + archive_end frame 2 (total_slices = 0).
    let uid_cat_only = [0x99u8; 32];
    let mut cat_h = default_header_template(
        PayloadKind::Pax,
        4,
        "catalog-only".to_owned(),
        uid_cat_only,
        [0u8; 32],
        1_718_500_000,
    );
    cat_h.channel_type = ChannelType::Catalog;
    cat_h.slice_seq_num = 0;
    cat_h.global_frame_seq_num = 1;
    cat_h.channel_frame_seq_num = 1;
    cat_h.flags = FLAG_END;
    let (cat_f1, cat_lh1, _) =
        build_record::<fn(&[u8; 32]) -> [u8; 72]>(&cat_h, b"/neotape-plan/1\0\n", None).unwrap();
    let mut cat_end_h = cat_h;
    cat_end_h.channel_type = ChannelType::ArchiveEnd;
    cat_end_h.global_frame_seq_num = 2;
    cat_end_h.channel_frame_seq_num = 0;
    cat_end_h.flags = FLAG_END | FLAG_SIDEBAND;
    cat_end_h.sideband_data = ArchiveEndSideband {
        total_slices: 0,
        total_content_bytes: 0,
        archive_digest: chain_archive_digest_step(&[0u8; 32], &cat_lh1),
    }
    .encode();
    let (cat_f2, _, _) = build_record::<fn(&[u8; 32]) -> [u8; 72]>(&cat_end_h, &[], None).unwrap();
    let mut cat_v =
        FrameValidator::new(ValidationMode::Normal, SignaturePolicy::IntegrityOnly).unwrap();
    cat_v.validate_record(&cat_f1).unwrap();
    cat_v.validate_record(&cat_f2).unwrap();
    assert!(cat_v.archive_closed());

    // Multi-archive sequence: same archive_uid new frame after archive_end rejected;
    // empty archive (archive_end at global_seq=1) with new uid accepted.
    let mut multi =
        FrameValidator::new(ValidationMode::Normal, SignaturePolicy::IntegrityOnly).unwrap();
    multi.validate_record(&f1).unwrap();
    multi.validate_record(&f2).unwrap();
    multi.validate_record(&f3).unwrap();

    let mut bad_after_close = h2;
    bad_after_close.global_frame_seq_num = 4;
    let (bad_f4, _, _) =
        build_record::<fn(&[u8; 32]) -> [u8; 72]>(&bad_after_close, b"x", None).unwrap();
    assert!(matches!(
        multi.validate_record(&bad_f4),
        Err(ValidationError::ArchiveEnd(_))
    ));

    let uid2 = [0xABu8; 32];
    let mut empty_end = default_header_template(
        PayloadKind::Raw,
        4,
        "empty-archive".to_owned(),
        uid2,
        [0u8; 32],
        1_718_500_000,
    );
    empty_end.channel_type = ChannelType::ArchiveEnd;
    empty_end.slice_seq_num = 0;
    empty_end.global_frame_seq_num = 1;
    empty_end.channel_frame_seq_num = 0;
    empty_end.flags = FLAG_END | FLAG_SIDEBAND;
    empty_end.sideband_data = ArchiveEndSideband {
        total_slices: 0,
        total_content_bytes: 0,
        archive_digest: [0u8; 32],
    }
    .encode();
    let (empty_rec, _, _) =
        build_record::<fn(&[u8; 32]) -> [u8; 72]>(&empty_end, &[], None).unwrap();
    assert!(multi.validate_record(&empty_rec).is_ok());
    assert!(multi.archive_closed());
    let _ = FLAG_SIGNED;
}
