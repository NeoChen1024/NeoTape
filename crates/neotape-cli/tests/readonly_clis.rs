//! End-to-end integration tests for Phase 2 read-only CLIs (`neotape-inspect`,
//! `neotape-scan`, `neotape-catalog`, `neotape-dump`) driven by independent Python
//! golden vectors and multi-volume spool fixtures.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use neotape_core::format::{
    ArchiveEndSideband, ChannelType, FLAG_END, FLAG_SIDEBAND, PayloadKind, build_record,
    chain_archive_digest_step, default_header_template, rebind_record_volume,
};
use neotape_core::resume::read_resume_file;
use neotape_media::spool::SpoolWriter;
use neotape_media::tape::MediaDevice;
use tempfile::TempDir;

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

#[test]
fn inspect_verifies_golden_unsigned_signed_dependent_and_rejects_negative_frames() {
    // 1. Unsigned 3-frame golden archive with BOT RECOVERY.TAR + replayed frame 2 on vol 2.
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("RECOVERY.TAR"), b"ignored-recovery-bundle").unwrap();
    fs::write(
        dir.path().join("NT000000.NTS"),
        fs::read(golden_dir().join("unsigned_f1_catalog.bin")).unwrap(),
    )
    .unwrap();
    fs::write(
        dir.path().join("NT000001.NTS"),
        [
            fs::read(golden_dir().join("unsigned_f2_content.bin")).unwrap(),
            fs::read(golden_dir().join("unsigned_f2_replay_vol2.bin")).unwrap(),
        ]
        .concat(),
    )
    .unwrap();
    fs::write(
        dir.path().join("NT000002.NTS"),
        fs::read(golden_dir().join("unsigned_f3_end.bin")).unwrap(),
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_neotape-inspect"))
        .args(["--spool"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stdout.contains("GblSeq") && stdout.contains("Volume block:      4.0K (4096 bytes)"));
    assert!(stdout.contains("Warnings (1):") && stdout.contains("Compliance: PASS"));
    assert!(
        stderr.contains("volume_seq_num changed within backend volume from 1 to 2 at global_seq=2"),
        "expected intra-volume volume_seq_num warning on stderr:\n{stderr}"
    );
    assert!(stdout.contains("Archive completeness: verified") && stdout.contains("Replayed frames:   1"));

    // --json summary (omits frames) and --json --no-summary (includes frames) produce valid JSON.
    let json_sum = Command::new(env!("CARGO_BIN_EXE_neotape-inspect"))
        .args(["--spool"]).arg(dir.path()).arg("--json").output().unwrap();
    let json_full = Command::new(env!("CARGO_BIN_EXE_neotape-inspect"))
        .args(["--spool"]).arg(dir.path()).args(["--json", "--no-summary"]).output().unwrap();
    assert_eq!((json_sum.status.code(), json_full.status.code()), (Some(0), Some(0)));
    let json_sum_str = String::from_utf8_lossy(&json_sum.stdout);
    let json_full_str = String::from_utf8_lossy(&json_full.stdout);
    let py_check = Command::new("python3")
        .args([
            "-c",
            "import json,sys; d1=json.loads(sys.argv[1]); d2=json.loads(sys.argv[2]); assert d1['compliance']=='PASS' and 'frames' not in d1; assert len(d1['warnings'])==1 and 'from 1 to 2 at global_seq=2' in d1['warnings'][0]; assert len(d2['frames'])==4 and d2['warnings']==d1['warnings']",
        ])
        .arg(json_sum_str.as_ref())
        .arg(json_full_str.as_ref())
        .status()
        .unwrap();
    assert!(py_check.success());

    // 2. Signed golden archive with --verify-key --require-signed (pass) and wrong key (fail).
    let signed_dir = TempDir::new().unwrap();
    fs::write(
        signed_dir.path().join("NT000000.NTS"),
        fs::read(golden_dir().join("signed_f1_content.bin")).unwrap(),
    )
    .unwrap();
    fs::write(
        signed_dir.path().join("NT000001.NTS"),
        fs::read(golden_dir().join("signed_f2_end.bin")).unwrap(),
    )
    .unwrap();

    let ok_signed = Command::new(env!("CARGO_BIN_EXE_neotape-inspect"))
        .args(["--spool"])
        .arg(signed_dir.path())
        .args(["--verify-key"])
        .arg(keys_dir().join("test_nopass.pub"))
        .arg("--require-signed")
        .output()
        .unwrap();
    assert_eq!(ok_signed.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&ok_signed.stdout).contains("Signatures valid:  2"));

    let bad_key = Command::new(env!("CARGO_BIN_EXE_neotape-inspect"))
        .args(["--spool"])
        .arg(signed_dir.path())
        .args(["--verify-key"])
        .arg(keys_dir().join("test_second.pub"))
        .arg("--require-signed")
        .output()
        .unwrap();
    assert_eq!(bad_key.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad_key.stdout).contains("Compliance: FAIL"));

    // Usage error: --require-signed without --verify-key exits 2.
    let usage_err = Command::new(env!("CARGO_BIN_EXE_neotape-inspect"))
        .args(["--spool"])
        .arg(signed_dir.path())
        .arg("--require-signed")
        .output()
        .unwrap();
    assert_eq!(usage_err.status.code(), Some(2));
}

#[test]
fn inspect_warns_on_dependent_archive_and_fails_on_negative_frame() {
    // Dependent raw archive emits prominent stderr warning on non-zero base_archive_uid.
    let dep_dir = TempDir::new().unwrap();
    fs::write(
        dep_dir.path().join("NT000000.NTS"),
        fs::read(golden_dir().join("dep_raw_f1_content.bin")).unwrap(),
    )
    .unwrap();
    fs::write(
        dep_dir.path().join("NT000001.NTS"),
        fs::read(golden_dir().join("dep_raw_f2_end.bin")).unwrap(),
    )
    .unwrap();
    let dep_out = Command::new(env!("CARGO_BIN_EXE_neotape-inspect"))
        .args(["--spool"])
        .arg(dep_dir.path())
        .output()
        .unwrap();
    assert_eq!(dep_out.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&dep_out.stderr).contains("base_archive_uid"),
        "expected stderr warning, got: {}",
        String::from_utf8_lossy(&dep_out.stderr)
    );
    assert!(String::from_utf8_lossy(&dep_out.stdout).contains("Base archive UID:"));
    assert!(String::from_utf8_lossy(&dep_out.stdout).contains("Warnings (1):"));

    // 4. Negative golden frame fails compliance with exit 1; --no-summary prints per-frame table.
    let neg_dir = TempDir::new().unwrap();
    fs::write(
        neg_dir.path().join("NT000000.NTS"),
        fs::read(golden_dir().join("neg_bad_frame_hash.bin")).unwrap(),
    )
    .unwrap();
    let neg_sum = Command::new(env!("CARGO_BIN_EXE_neotape-inspect"))
        .args(["--spool"])
        .arg(neg_dir.path())
        .output()
        .unwrap();
    assert_eq!(neg_sum.status.code(), Some(1));
    let neg_sum_stdout = String::from_utf8_lossy(&neg_sum.stdout);
    assert!(!neg_sum_stdout.contains("GblSeq"), "stdout:\n{neg_sum_stdout}");
    assert!(neg_sum_stdout.contains("Compliance: FAIL"), "stdout:\n{neg_sum_stdout}");

    let neg_out = Command::new(env!("CARGO_BIN_EXE_neotape-inspect"))
        .args(["--spool"])
        .arg(neg_dir.path())
        .arg("--no-summary")
        .output()
        .unwrap();
    assert_eq!(neg_out.status.code(), Some(1));
    let neg_stdout = String::from_utf8_lossy(&neg_out.stdout);
    assert!(neg_stdout.contains("GblSeq"), "stdout:\n{neg_stdout}");
    assert!(neg_stdout.contains("MISMATCH"), "stdout:\n{neg_stdout}");
    assert!(neg_stdout.contains("Compliance: FAIL"), "stdout:\n{neg_stdout}");
}

#[test]
fn catalog_extracts_and_formats_golden_spool_and_local_plan() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("NT000000.NTS"),
        fs::read(golden_dir().join("unsigned_f1_catalog.bin")).unwrap(),
    )
    .unwrap();
    fs::write(
        dir.path().join("NT000001.NTS"),
        fs::read(golden_dir().join("unsigned_f2_content.bin")).unwrap(),
    )
    .unwrap();

    // --format raw extracts exact Plan v1 bytes to file.
    let plan_out = dir.path().join("extracted.plan");
    let raw = Command::new(env!("CARGO_BIN_EXE_neotape-catalog"))
        .args(["--spool"])
        .arg(dir.path())
        .args(["--format", "raw", "-o"])
        .arg(&plan_out)
        .output()
        .unwrap();
    assert_eq!(raw.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&raw.stderr));
    let plan_bytes = fs::read(&plan_out).unwrap();
    assert!(plan_bytes.starts_with(b"/neotape-plan/1\0\n"));

    // --format list on spool prints human-readable sizes by default.
    let list = Command::new(env!("CARGO_BIN_EXE_neotape-catalog"))
        .args(["--spool"])
        .arg(dir.path())
        .args(["--format", "list"])
        .output()
        .unwrap();
    assert_eq!(list.status.code(), Some(0));
    let list_str = String::from_utf8_lossy(&list.stdout);
    assert!(list_str.contains("hello.txt"), "stdout:\n{list_str}");
    assert!(list_str.contains("40B"), "expected default human-readable size:\n{list_str}");
    assert!(list_str.contains("alice/staff"), "stdout:\n{list_str}");
    assert!(list_str.contains("2024-06-14T21:20:00Z"), "stdout:\n{list_str}");

    // --format summary on local --plan prints human-readable sizes by default, and exact bytes with --bytes.
    let summary = Command::new(env!("CARGO_BIN_EXE_neotape-catalog"))
        .args(["--plan"])
        .arg(&plan_out)
        .args(["--format", "summary"])
        .output()
        .unwrap();
    assert_eq!(summary.status.code(), Some(0));
    let sum_str = String::from_utf8_lossy(&summary.stdout);
    assert!(
        sum_str.contains("total: slices=1 entries=1 size=40B (40 bytes)"),
        "stdout:\n{sum_str}"
    );

    let summary_bytes = Command::new(env!("CARGO_BIN_EXE_neotape-catalog"))
        .args(["--plan"])
        .arg(&plan_out)
        .args(["--format", "summary", "--bytes"])
        .output()
        .unwrap();
    assert_eq!(summary_bytes.status.code(), Some(0));
    let sum_bytes_str = String::from_utf8_lossy(&summary_bytes.stdout);
    assert!(
        sum_bytes_str.contains("total: slices=1 entries=1 bytes=40"),
        "stdout:\n{sum_bytes_str}"
    );

    // --format json was intentionally removed (Plan v1 raw is already machine-readable).
    let removed_json = Command::new(env!("CARGO_BIN_EXE_neotape-catalog"))
        .args(["--plan"])
        .arg(&plan_out)
        .args(["--format", "json"])
        .output()
        .unwrap();
    assert_eq!(removed_json.status.code(), Some(2));

    // Usage error: --verify-key with --plan exits 2.
    let bad_usage = Command::new(env!("CARGO_BIN_EXE_neotape-catalog"))
        .args(["--plan"])
        .arg(&plan_out)
        .args(["--verify-key"])
        .arg(keys_dir().join("test_nopass.pub"))
        .output()
        .unwrap();
    assert_eq!(bad_usage.status.code(), Some(2));
}

fn build_two_volume_resume_fixture(
    v1: &Path,
    v2: &Path,
) -> ([u8; 32], [u8; 32], [u8; 32]) {
    let uid = [0x42u8; 32];
    let mut h_cat = default_header_template(
        PayloadKind::Pax,
        4,
        "resume-demo".to_owned(),
        uid,
        [0u8; 32],
        1_718_400_000,
    );
    h_cat.channel_type = ChannelType::Catalog;
    h_cat.slice_seq_num = 0;
    h_cat.global_frame_seq_num = 1;
    h_cat.channel_frame_seq_num = 1;
    h_cat.volume_seq_num = 1;
    h_cat.flags = FLAG_END;
    let (f1, lh1, _) =
        build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h_cat, b"/neotape-plan/1\0\n", None).unwrap();

    let mut h_s1 = default_header_template(
        PayloadKind::Pax,
        4,
        "resume-demo".to_owned(),
        uid,
        [0u8; 32],
        1_718_400_000,
    );
    h_s1.slice_seq_num = 1;
    h_s1.global_frame_seq_num = 2;
    h_s1.channel_frame_seq_num = 1;
    h_s1.volume_seq_num = 1;
    h_s1.flags = FLAG_END;
    let (f2, lh2, _) =
        build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h_s1, b"slice-one-data", None).unwrap();

    let mut h_s2 = h_s1;
    h_s2.slice_seq_num = 2;
    h_s2.global_frame_seq_num = 3;
    h_s2.channel_frame_seq_num = 1;
    h_s2.volume_seq_num = 1;
    h_s2.flags = FLAG_END;
    let (f3_v1, lh3, _) =
        build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h_s2, b"slice-two-data", None).unwrap();

    let mut f3_v2 = f3_v1.clone();
    rebind_record_volume::<fn(&[u8; 32]) -> [u8; 72]>(&mut f3_v2, 2, &lh3, None).unwrap();

    let c1 = chain_archive_digest_step(&[0u8; 32], &lh1);
    let c2 = chain_archive_digest_step(&c1, &lh2);
    let c3 = chain_archive_digest_step(&c2, &lh3);

    let mut h_end = h_s2;
    h_end.channel_type = ChannelType::ArchiveEnd;
    h_end.slice_seq_num = 0;
    h_end.global_frame_seq_num = 4;
    h_end.channel_frame_seq_num = 0;
    h_end.volume_seq_num = 2;
    h_end.flags = FLAG_END | FLAG_SIDEBAND;
    h_end.sideband_data = ArchiveEndSideband {
        total_slices: 2,
        total_content_bytes: 28,
        archive_digest: c3,
    }
    .encode();
    let (f4, _, _) = build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h_end, &[], None).unwrap();

    fs::write(v1.join("NT000000.NTS"), b"BOT TAR PREFIX").unwrap();
    {
        let mut w1 = SpoolWriter::open(v1).unwrap();
        w1.write_record(&f1).unwrap();
        w1.write_filemark(1).unwrap();
        w1.write_record(&f2).unwrap();
        w1.write_filemark(1).unwrap();
        w1.write_record(&f3_v1).unwrap();
        w1.write_filemark(1).unwrap();
    }
    {
        let mut w2 = SpoolWriter::open(v2).unwrap();
        w2.write_record(&f3_v2).unwrap();
        w2.write_filemark(1).unwrap();
        w2.write_record(&f4).unwrap();
        w2.write_filemark(1).unwrap();
    }
    (uid, c1, c2)
}

#[test]
fn scan_deduplicates_archives_and_rebuilds_multi_volume_resume_file() {
    let v1 = TempDir::new().unwrap();
    let v2 = TempDir::new().unwrap();
    let out_dir = TempDir::new().unwrap();
    let (uid, c1, c2) = build_two_volume_resume_fixture(v1.path(), v2.path());

    // Fast scan on v1 alone skips BOT prefix and finds 1 archive across 3 tapefiles.
    let fast = Command::new(env!("CARGO_BIN_EXE_neotape-scan"))
        .args(["--spool"])
        .arg(v1.path())
        .arg("-v")
        .output()
        .unwrap();
    assert_eq!(fast.status.code(), Some(0));
    let fast_out = String::from_utf8_lossy(&fast.stdout);
    assert!(fast_out.contains("non-NeoTape prefix"), "stdout:\n{fast_out}");
    assert!(fast_out.contains("Unique archives found: 1"), "stdout:\n{fast_out}");
    assert!(fast_out.contains("Tapefiles scanned: 3"), "stdout:\n{fast_out}");

    // Multiple volumes without --resume-output exits 2.
    let multi_err = Command::new(env!("CARGO_BIN_EXE_neotape-scan"))
        .args(["--spool"])
        .arg(v1.path())
        .args(["--spool"])
        .arg(v2.path())
        .output()
        .unwrap();
    assert_eq!(multi_err.status.code(), Some(2));

    // Rebuild resume file across v1 + v2.
    let resume_path = out_dir.path().join("rebuilt.resume");
    let rebuilt = Command::new(env!("CARGO_BIN_EXE_neotape-scan"))
        .args(["--spool"])
        .arg(v1.path())
        .args(["--spool"])
        .arg(v2.path())
        .args(["--resume-output"])
        .arg(&resume_path)
        .output()
        .unwrap();
    assert_eq!(
        rebuilt.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&rebuilt.stderr)
    );
    let rebuilt_stderr = String::from_utf8_lossy(&rebuilt.stderr);
    assert!(
        !rebuilt_stderr.contains("volume_seq_num changed"),
        "expected no false intra-volume warning across separate volumes:\n{rebuilt_stderr}"
    );
    let state = read_resume_file(&resume_path).unwrap();
    assert_eq!(state.header.archive_uid, uid);
    assert_eq!(state.header.plan_blake3, None);
    assert_eq!(state.points.len(), 2);
    assert_eq!(state.points[0].slice, 1);
    assert_eq!(state.points[0].global_seq, 2);
    assert_eq!(state.points[0].volume, 1);
    assert_eq!(state.points[0].content_bytes, 0);
    assert_eq!(state.points[0].archive_digest, c1);
    // Slice 2's first frame was replayed on volume 2, so its checkpoint volume must be 2.
    assert_eq!(state.points[1].slice, 2);
    assert_eq!(state.points[1].global_seq, 3);
    assert_eq!(state.points[1].volume, 2);
    assert_eq!(state.points[1].content_bytes, 14);
    assert_eq!(state.points[1].archive_digest, c2);
    assert_eq!(state.archive_end, Some(4));

    // Passing only v2 (starts at global frame 3 != 1) must fail and write no resume file.
    let bad_resume = out_dir.path().join("should_not_exist.resume");
    let v2_only = Command::new(env!("CARGO_BIN_EXE_neotape-scan"))
        .args(["--spool"])
        .arg(v2.path())
        .args(["--resume-output"])
        .arg(&bad_resume)
        .output()
        .unwrap();
    assert_eq!(v2_only.status.code(), Some(1));
    assert!(!bad_resume.exists());
}

#[test]
fn dump_rejects_non_char_device_and_non_empty_target() {
    let dir = TempDir::new().unwrap();
    let fake_tape = dir.path().join("not_a_tape");
    fs::write(&fake_tape, b"regular-file").unwrap();
    let empty_target = dir.path().join("empty_out");

    let not_chr = Command::new(env!("CARGO_BIN_EXE_neotape-dump"))
        .args(["--tape"])
        .arg(&fake_tape)
        .args(["--spool"])
        .arg(&empty_target)
        .output()
        .unwrap();
    assert_eq!(not_chr.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&not_chr.stderr).contains("not a character device"),
        "stderr: {}",
        String::from_utf8_lossy(&not_chr.stderr)
    );

    let non_empty = dir.path().join("non_empty");
    fs::create_dir(&non_empty).unwrap();
    fs::write(non_empty.join("existing"), b"x").unwrap();
    let non_empty_out = Command::new(env!("CARGO_BIN_EXE_neotape-dump"))
        .args(["--tape"])
        .arg(&fake_tape)
        .args(["--spool"])
        .arg(&non_empty)
        .output()
        .unwrap();
    assert_eq!(non_empty_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&non_empty_out.stderr).contains("not empty"),
        "stderr: {}",
        String::from_utf8_lossy(&non_empty_out.stderr)
    );
}

#[test]
fn inspect_json_escapes_special_names_and_reports_mid_scan_media_error() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let spool = tmp.path().join("spool \"quoted\" \\ dir");
    fs::create_dir(&spool).unwrap();

    let special_name = "arch\"quote\\slash\t\n中文";
    let uid = [0x88u8; 32];
    let mut h1 = default_header_template(
        PayloadKind::Raw,
        4,
        special_name.to_owned(),
        uid,
        [0u8; 32],
        1_718_400_000,
    );
    h1.slice_seq_num = 1;
    h1.global_frame_seq_num = 1;
    h1.channel_frame_seq_num = 1;
    h1.volume_seq_num = 1;
    h1.flags = FLAG_END;
    let (f1, lh1, _) =
        build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h1, b"payload-data", None).unwrap();
    let digest = chain_archive_digest_step(&[0u8; 32], &lh1);
    let mut h2 = h1;
    h2.channel_type = ChannelType::ArchiveEnd;
    h2.slice_seq_num = 0;
    h2.global_frame_seq_num = 2;
    h2.channel_frame_seq_num = 0;
    h2.flags = FLAG_END | FLAG_SIDEBAND;
    h2.sideband_data = ArchiveEndSideband {
        total_slices: 1,
        total_content_bytes: 12,
        archive_digest: digest,
    }
    .encode();
    let (f2, _, _) = build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h2, &[], None).unwrap();

    fs::write(spool.join("NT000000.NTS"), &f1).unwrap();
    fs::write(spool.join("NT000001.NTS"), &f2).unwrap();

    let ok_json = Command::new(env!("CARGO_BIN_EXE_neotape-inspect"))
        .args(["--spool"])
        .arg(&spool)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(ok_json.status.code(), Some(0));
    let py = Command::new("python3")
        .args([
            "-c",
            "import json,sys; d=json.loads(sys.argv[1]); assert d['compliance']=='PASS'; assert d['archive']['archive_name']==sys.argv[2]",
        ])
        .arg(String::from_utf8_lossy(&ok_json.stdout).as_ref())
        .arg(special_name)
        .status()
        .unwrap();
    assert!(py.success(), "JSON check failed:\n{}", String::from_utf8_lossy(&ok_json.stdout));

    // Mid-scan media error (m5): make NT000001.NTS unreadable after valid NT000000.NTS.
    // Even if chmod 0o000 is bypassed under uid 0, skip only the EACCES portion cleanly.
    let f2_path = spool.join("NT000001.NTS");
    fs::set_permissions(&f2_path, fs::Permissions::from_mode(0o000)).unwrap();
    let unreadable = fs::File::open(&f2_path).is_err();
    if unreadable {
        let sum_out = Command::new(env!("CARGO_BIN_EXE_neotape-inspect"))
            .args(["--spool"])
            .arg(&spool)
            .output()
            .unwrap();
        let json_out = Command::new(env!("CARGO_BIN_EXE_neotape-inspect"))
            .args(["--spool"])
            .arg(&spool)
            .arg("--json")
            .output()
            .unwrap();
        let _ = fs::set_permissions(&f2_path, fs::Permissions::from_mode(0o600));

        assert_eq!(sum_out.status.code(), Some(1));
        let sum_str = String::from_utf8_lossy(&sum_out.stdout);
        assert!(
            sum_str.contains("Compliance: FAIL") && sum_str.contains("Media read error:"),
            "expected summary with mid-scan media error:\n{sum_str}"
        );

        assert_eq!(json_out.status.code(), Some(1));
        let json_str = String::from_utf8_lossy(&json_out.stdout);
        let py_err = Command::new("python3")
            .args([
                "-c",
                "import json,sys; d=json.loads(sys.argv[1]); assert d['compliance']=='FAIL'; assert d['stats']['total_frames']==1; assert any('Media read error:' in i for i in d['issues'])",
            ])
            .arg(json_str.as_ref())
            .status()
            .unwrap();
        assert!(py_err.success(), "mid-scan JSON check failed:\n{json_str}");
    } else {
        let _ = fs::set_permissions(&f2_path, fs::Permissions::from_mode(0o600));
    }
}

#[test]
fn inspect_clean_single_volume_emits_no_warnings() {
    let clean_dir = TempDir::new().unwrap();
    for (idx, name) in ["signed_f1_content.bin", "signed_f2_end.bin"]
        .iter()
        .enumerate()
    {
        fs::write(
            clean_dir.path().join(format!("NT{idx:06}.NTS")),
            fs::read(golden_dir().join(name)).unwrap(),
        )
        .unwrap();
    }
    let clean_text = Command::new(env!("CARGO_BIN_EXE_neotape-inspect"))
        .args(["--spool"])
        .arg(clean_dir.path())
        .args(["-k"])
        .arg(keys_dir().join("test_nopass.pub"))
        .arg("--require-signed")
        .output()
        .unwrap();
    assert_eq!(clean_text.status.code(), Some(0));
    let clean_stdout = String::from_utf8_lossy(&clean_text.stdout);
    assert!(!clean_stdout.contains("Warnings ("), "stdout:\n{clean_stdout}");
    assert!(clean_stdout.contains("Compliance: PASS"), "stdout:\n{clean_stdout}");
    assert!(
        String::from_utf8_lossy(&clean_text.stderr).is_empty(),
        "stderr: {}",
        String::from_utf8_lossy(&clean_text.stderr)
    );

    let clean_json = Command::new(env!("CARGO_BIN_EXE_neotape-inspect"))
        .args(["--spool"])
        .arg(clean_dir.path())
        .args(["-k"])
        .arg(keys_dir().join("test_nopass.pub"))
        .args(["--require-signed", "--json"])
        .output()
        .unwrap();
    assert_eq!(clean_json.status.code(), Some(0));
    let py_clean = Command::new("python3")
        .args(["-c", "import json,sys; d=json.loads(sys.argv[1]); assert d['compliance']=='PASS' and d['warnings']==[]"])
        .arg(String::from_utf8_lossy(&clean_json.stdout).as_ref())
        .status()
        .unwrap();
    assert!(py_clean.success());
}

#[test]
fn inspect_rejects_corrupt_or_zeroed_leading_frames_while_allowing_bot_and_mid_volume() {
    use neotape_session::frame_builder::{FrameBuilder, FrameBuilderConfig};

    let dir = TempDir::new().unwrap();
    let uid = [0x91u8; 32];
    let mut fb = FrameBuilder::new(FrameBuilderConfig {
        payload_kind: PayloadKind::Pax,
        volume_block_size_kib: 4,
        archive_name: "inspect-prefix".to_owned(),
        archive_uid: uid,
        base_archive_uid: [0u8; 32],
        created_utc: 1_718_400_000,
        signed: false,
        first_global_seq: 1,
        initial_content_bytes: 0,
        initial_archive_digest: [0u8; 32],
    })
    .unwrap();
    fb.begin_catalog().unwrap();
    assert!(fb.feed(b"/neotape-plan/1\0\n").unwrap().is_empty());
    let cat = fb.finish_stream().unwrap().record;
    fb.begin_content_slice(1).unwrap();
    let mut content_frames = fb.feed(&vec![0x61; 3584 * 3 + 4]).unwrap();
    content_frames.push(fb.finish_stream().unwrap());
    assert_eq!(content_frames.len(), 4);
    let (c1, c2, c3, c4) = (
        content_frames[0].record.clone(),
        content_frames[1].record.clone(),
        content_frames[2].record.clone(),
        content_frames[3].record.clone(),
    );
    let end = fb.build_archive_end().unwrap().record;

    let run_inspect = |sp: &Path| {
        Command::new(env!("CARGO_BIN_EXE_neotape-inspect"))
            .args(["--spool"])
            .arg(sp)
            .output()
            .unwrap()
    };

    // (1) First record magic bit-flipped inside multi-record file -> FAIL (same tape file).
    let sp1 = dir.path().join("magic_flip");
    fs::create_dir(&sp1).unwrap();
    let mut c1_bad = c1.clone();
    c1_bad[0] ^= 0x01;
    fs::write(sp1.join("NT000000.NTS"), [&c1_bad[..], &c2[..], &c3[..], &c4[..]].concat()).unwrap();
    fs::write(sp1.join("NT000001.NTS"), &end).unwrap();
    let out1 = run_inspect(&sp1);
    assert_eq!(out1.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out1.stdout).contains("same tape file"));

    // (2) First 3 records zeroed inside multi-record file -> FAIL (same tape file).
    let sp2 = dir.path().join("three_zeros");
    fs::create_dir(&sp2).unwrap();
    let z3 = vec![0u8; 4096 * 3];
    fs::write(sp2.join("NT000000.NTS"), [&z3[..], &c4[..]].concat()).unwrap();
    fs::write(sp2.join("NT000001.NTS"), &end).unwrap();
    let out2 = run_inspect(&sp2);
    assert_eq!(out2.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out2.stdout).contains("same tape file"));

    // (3) Single-record catalog file zeroed before Vol 1 gseq=2 -> FAIL (prefix before Vol 1 gseq!=1).
    let sp3 = dir.path().join("zero_catalog");
    fs::create_dir(&sp3).unwrap();
    fs::write(sp3.join("NT000000.NTS"), vec![0u8; 4096]).unwrap();
    fs::write(sp3.join("NT000001.NTS"), [&c1[..], &c2[..], &c3[..], &c4[..]].concat()).unwrap();
    fs::write(sp3.join("NT000002.NTS"), &end).unwrap();
    let out3 = run_inspect(&sp3);
    assert_eq!(out3.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out3.stdout).contains("global_frame_seq_num=2 instead of 1"));

    // (4) Real BOT prefix file (separate tape file) before Vol 1 gseq=1 -> PASS.
    let sp4 = dir.path().join("real_bot");
    fs::create_dir(&sp4).unwrap();
    fs::write(sp4.join("NT000000.NTS"), b"fake-bot-tar-bytes").unwrap();
    fs::write(sp4.join("NT000001.NTS"), &cat).unwrap();
    fs::write(sp4.join("NT000002.NTS"), [&c1[..], &c2[..], &c3[..], &c4[..]].concat()).unwrap();
    fs::write(sp4.join("NT000003.NTS"), &end).unwrap();
    let out4 = run_inspect(&sp4);
    assert_eq!(out4.status.code(), Some(0), "stdout:\n{}", String::from_utf8_lossy(&out4.stdout));

    // (5) Mid-volume Vol 1 inspection starting at gseq=2 with zero prefix records -> PASS.
    let sp5 = dir.path().join("mid_vol1");
    fs::create_dir(&sp5).unwrap();
    fs::write(sp5.join("NT000000.NTS"), [&c1[..], &c2[..], &c3[..], &c4[..]].concat()).unwrap();
    fs::write(sp5.join("NT000001.NTS"), &end).unwrap();
    let out5 = run_inspect(&sp5);
    assert_eq!(out5.status.code(), Some(0), "stdout:\n{}", String::from_utf8_lossy(&out5.stdout));
}
