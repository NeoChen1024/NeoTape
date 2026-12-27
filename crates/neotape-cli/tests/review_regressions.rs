//! End-to-end CLI regression tests covering all Phase 0-4 code-review findings:
//! - B3/B4/M3: `--salvage` replay dedup, foreign-UID skip, corrupt first frame, corrupt
//!   `archive_end` + `SIGTERM` clean flush.
//! - M5 (A4): `neotape-extractor` stays alive on wrong volume loaded mid-restore.
//! - A3: C99 `neotape_rescue` default Advisory Catalog Exception vs `--strict`.
//! - M4 (A2), M8, and minor CLI safety regressions (empty-spool inspect compliance,
//!   in-place atomic `neotape-catalog -p X -o X`, pre-validated plan on `neotape-archiver`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use neotape_core::format::{ChannelType, PayloadKind, rebind_record_volume};
use neotape_session::frame_builder::{FrameBuilder, FrameBuilderConfig};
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

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn id(&self) -> u32 {
        self.0.as_ref().expect("child present").id()
    }

    fn wait_with_timeout(mut self, timeout: Duration) -> Output {
        let mut child = self.0.take().expect("child present");
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait().expect("try_wait") {
                Some(_) => return child.wait_with_output().expect("wait_with_output"),
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let out = child.wait_with_output().expect("wait after kill");
                    panic!(
                        "child timed out after {timeout:?}; stderr:\n{}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                }
                None => thread::sleep(Duration::from_millis(20)),
            }
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_for_socket(path: &Path, child: &mut ChildGuard) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !path.exists() {
        if let Some(ref mut c) = child.0
            && let Ok(Some(status)) = c.try_wait()
        {
            panic!("server exited early with {status} before binding {}", path.display());
        }
        assert!(Instant::now() < deadline, "socket timeout: {}", path.display());
        thread::sleep(Duration::from_millis(15));
    }
}

fn build_four_frame_archive(uid: [u8; 32], name: &str) -> (Vec<Vec<u8>>, Vec<u8>) {
    let chunk_cap = 4096 - 512;
    let mut payload = Vec::with_capacity(chunk_cap * 2 + 200);
    for i in 0..(chunk_cap * 2 + 200) {
        payload.push(u8::try_from((i * 31 + 7) % 251).expect("fits"));
    }
    let mut fb = FrameBuilder::new(FrameBuilderConfig {
        payload_kind: PayloadKind::Raw,
        volume_block_size_kib: 4,
        archive_name: name.to_owned(),
        archive_uid: uid,
        base_archive_uid: [0u8; 32],
        created_utc: 1_718_400_000,
        signed: false,
        first_global_seq: 1,
        initial_content_bytes: 0,
        initial_archive_digest: [0u8; 32],
    })
    .unwrap();
    fb.begin_content_slice(1).unwrap();
    let mut built = fb.feed(&payload).unwrap();
    built.push(fb.finish_stream().unwrap());
    built.push(fb.build_archive_end().unwrap());
    assert_eq!(built.len(), 4);
    assert_eq!(built[3].channel_type, ChannelType::ArchiveEnd);
    let records = built.into_iter().map(|b| b.record).collect();
    (records, payload)
}

fn run_salvage_over_spools(spools: &[&Path], out_path: &Path, send_sigterm: bool) -> Output {
    let tmp = TempDir::new().unwrap();
    let sock = tmp.path().join("salvage.sock");
    let uri = format!("unix://{}", sock.display());

    let mut ext = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-extractor"))
            .args(["--listen", &uri, "-o"])
            .arg(out_path)
            .arg("--salvage")
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&sock, &mut ext);

    for spool in spools {
        let out = Command::new(env!("CARGO_BIN_EXE_neotape-read"))
            .args(["--spool"])
            .arg(spool)
            .args(["--connect", &uri])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "neotape-read failed on {}: {}",
            spool.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    if send_sigterm {
        let pid = ext.id().to_string();
        let st = Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap();
        assert!(st.success());
    }
    ext.wait_with_timeout(Duration::from_secs(15))
}

#[test]
fn salvage_deduplicates_replays_skips_foreign_uid_and_handles_corrupt_first_and_end_frames() {
    let tmp = TempDir::new().unwrap();
    let (records, payload) = build_four_frame_archive([0xA1u8; 32], "salvage-main");
    let (foreign_records, _) = build_four_frame_archive([0xB2u8; 32], "salvage-foreign");
    let chunk_cap = 4096 - 512;

    // Build a volume-2 replay of frame 2 (index 1).
    let mut f2_replay = records[1].clone();
    let (_, lh2) = neotape_core::format::verify_record_integrity(&records[1]).unwrap();
    rebind_record_volume::<fn(&[u8; 32]) -> [u8; 72]>(&mut f2_replay, 2, &lh2, None).unwrap();

    // Case A (B3): Vol 1 (f1, f2) + Vol 2 (replayed f2, foreign f1, f3, valid archive_end)
    // -> salvage produces exact source bytes with ZERO duplicated or foreign bytes!
    let v1 = tmp.path().join("v1");
    let v2 = tmp.path().join("v2");
    fs::create_dir_all(&v1).unwrap();
    fs::create_dir_all(&v2).unwrap();
    fs::write(v1.join("NT000000.NTS"), [&records[0][..], &records[1][..]].concat()).unwrap();
    fs::write(
        v2.join("NT000000.NTS"),
        [
            &f2_replay[..],
            &foreign_records[0][..],
            &records[2][..],
            &records[3][..],
        ]
        .concat(),
    )
    .unwrap();
    let out_a = tmp.path().join("out_a.bin");
    let res_a = run_salvage_over_spools(&[&v1, &v2], &out_a, false);
    assert_eq!(
        res_a.status.code(),
        Some(0),
        "Case A stderr:\n{}",
        String::from_utf8_lossy(&res_a.stderr)
    );
    assert_eq!(fs::read(&out_a).unwrap(), payload);

    // Case B (M3): First NeoTape frame has a mutated header (`_archive_reserved0 = 1`)
    // -> salvage skips damaged frame 1 and still recovers frames 2 and 3 cleanly!
    let mut bad_f1 = records[0].clone();
    bad_f1[12] = 0x7F;
    let corrupt_first = tmp.path().join("corrupt_first");
    fs::create_dir_all(&corrupt_first).unwrap();
    fs::write(
        corrupt_first.join("NT000000.NTS"),
        [&bad_f1[..], &records[1][..], &records[2][..], &records[3][..]].concat(),
    )
    .unwrap();
    let out_b = tmp.path().join("out_b.bin");
    let res_b = run_salvage_over_spools(&[&corrupt_first], &out_b, false);
    assert_eq!(
        res_b.status.code(),
        Some(0),
        "Case B stderr:\n{}",
        String::from_utf8_lossy(&res_b.stderr)
    );
    assert_eq!(fs::read(&out_b).unwrap(), payload[chunk_cap..]);

    // Case C (B4): Corrupt `archive_end` hash -> neotape-read finishes cleanly without
    // hanging, and SIGTERM cleanly exits neotape-extractor --salvage with flushed bytes!
    let mut bad_end = records[3].clone();
    bad_end[480] ^= 0xFF;
    let corrupt_end = tmp.path().join("corrupt_end");
    fs::create_dir_all(&corrupt_end).unwrap();
    fs::write(
        corrupt_end.join("NT000000.NTS"),
        [&records[0][..], &records[1][..], &records[2][..], &bad_end[..]].concat(),
    )
    .unwrap();
    let out_c = tmp.path().join("out_c.bin");
    let res_c = run_salvage_over_spools(&[&corrupt_end], &out_c, true);
    assert_eq!(
        res_c.status.code(),
        Some(0),
        "Case C SIGTERM exit failed:\n{}",
        String::from_utf8_lossy(&res_c.stderr)
    );
    assert_eq!(fs::read(&out_c).unwrap(), payload);
}

#[test]
fn extractor_recovers_from_wrong_volume_loaded_mid_restore() {
    // M5 (A4): after volume 1 is accepted, feeding a wrong archive volume rejects ONLY that
    // neotape-read connection while keeping neotape-extractor alive for the correct volume 2.
    let tmp = TempDir::new().unwrap();
    let (records, payload) = build_four_frame_archive([0xC1u8; 32], "right-archive");
    let (wrong_records, _) = build_four_frame_archive([0xD2u8; 32], "wrong-archive");

    let vol1 = tmp.path().join("vol1");
    let wrong_vol = tmp.path().join("wrong_vol");
    let vol2 = tmp.path().join("vol2");
    fs::create_dir_all(&vol1).unwrap();
    fs::create_dir_all(&wrong_vol).unwrap();
    fs::create_dir_all(&vol2).unwrap();
    fs::write(vol1.join("NT000000.NTS"), [&records[0][..], &records[1][..]].concat()).unwrap();
    fs::write(wrong_vol.join("NT000000.NTS"), &wrong_records[0]).unwrap();
    fs::write(vol2.join("NT000000.NTS"), [&records[2][..], &records[3][..]].concat()).unwrap();

    let sock = tmp.path().join("ext.sock");
    let uri = format!("unix://{}", sock.display());
    let out_file = tmp.path().join("restored.bin");

    let mut ext = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-extractor"))
            .args(["--listen", &uri, "-o"])
            .arg(&out_file)
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&sock, &mut ext);

    let r1 = Command::new(env!("CARGO_BIN_EXE_neotape-read"))
        .args(["--spool"])
        .arg(&vol1)
        .args(["--connect", &uri])
        .output()
        .unwrap();
    assert_eq!(r1.status.code(), Some(0));

    let r_wrong = Command::new(env!("CARGO_BIN_EXE_neotape-read"))
        .args(["--spool"])
        .arg(&wrong_vol)
        .args(["--connect", &uri])
        .output()
        .unwrap();
    assert_eq!(r_wrong.status.code(), Some(1), "wrong volume must be rejected");

    let r2 = Command::new(env!("CARGO_BIN_EXE_neotape-read"))
        .args(["--spool"])
        .arg(&vol2)
        .args(["--connect", &uri])
        .output()
        .unwrap();
    assert_eq!(
        r2.status.code(),
        Some(0),
        "correct vol2 failed after wrong vol rejection:\n{}",
        String::from_utf8_lossy(&r2.stderr)
    );

    let ext_out = ext.wait_with_timeout(Duration::from_secs(15));
    assert_eq!(
        ext_out.status.code(),
        Some(0),
        "extractor failed:\n{}",
        String::from_utf8_lossy(&ext_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&ext_out.stderr).contains("waiting for correct volume"),
        "expected wrong-volume warning in stderr:\n{}",
        String::from_utf8_lossy(&ext_out.stderr)
    );
    assert_eq!(fs::read(&out_file).unwrap(), payload);
}

#[test]
fn c99_rescue_default_advisory_catalog_exception_and_strict_mode() {
    // A3: default neotape_rescue downgrades damaged ch_catalog + cascading archive_digest
    // and suppresses a clean replay of that catalog frame; --strict rejects it with exit 1.
    let tmp = TempDir::new().unwrap();
    let bot_tar = tmp.path().join("bot.tar");
    let build = Command::new(repo_root().join("rescue/build_bundle.sh"))
        .arg(&bot_tar)
        .output()
        .unwrap();
    assert_eq!(build.status.code(), Some(0));
    let extract_dir = tmp.path().join("bundle");
    fs::create_dir(&extract_dir).unwrap();
    let unpack = Command::new("tar")
        .args(["-xf"])
        .arg(&bot_tar)
        .args(["-C"])
        .arg(&extract_dir)
        .output()
        .unwrap();
    assert_eq!(unpack.status.code(), Some(0));
    let bundle_dir = extract_dir.join("neotape-rescue");
    let compile = Command::new("cc")
        .current_dir(&bundle_dir)
        .args([
            "-O2",
            "-std=c99",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-Iblake3",
            "-DBLAKE3_NO_SSE2",
            "-DBLAKE3_NO_SSE41",
            "-DBLAKE3_NO_AVX2",
            "-DBLAKE3_NO_AVX512",
            "-DBLAKE3_USE_NEON=0",
            "neotape_rescue.c",
            "blake3/blake3.c",
            "blake3/blake3_dispatch.c",
            "blake3/blake3_portable.c",
            "-o",
            "neotape_rescue",
        ])
        .output()
        .unwrap();
    assert_eq!(
        compile.status.code(),
        Some(0),
        "cc failed:\n{}",
        String::from_utf8_lossy(&compile.stderr)
    );
    let rescue_bin = bundle_dir.join("neotape_rescue");

    let f1_clean = fs::read(golden_dir().join("unsigned_f1_catalog.bin")).unwrap();
    let mut f1_damaged = f1_clean.clone();
    f1_damaged[512] ^= 0xFF;
    let f2 = fs::read(golden_dir().join("unsigned_f2_content.bin")).unwrap();
    let f3 = fs::read(golden_dir().join("unsigned_f3_end.bin")).unwrap();

    let spool = tmp.path().join("spool");
    fs::create_dir(&spool).unwrap();
    fs::write(spool.join("NT000000.NTS"), [&f1_damaged[..], &f1_clean[..]].concat()).unwrap();
    fs::write(spool.join("NT000001.NTS"), &f2).unwrap();
    fs::write(spool.join("NT000002.NTS"), &f3).unwrap();

    let lenient = Command::new(&rescue_bin)
        .args(["--spool"])
        .arg(&spool)
        .output()
        .unwrap();
    assert_eq!(
        lenient.status.code(),
        Some(0),
        "default lenient mode failed:\n{}",
        String::from_utf8_lossy(&lenient.stderr)
    );
    let lenient_err = String::from_utf8_lossy(&lenient.stderr);
    assert!(lenient_err.contains("downgraded advisory ch_catalog"));
    assert!(lenient_err.contains("archive_digest mismatch downgraded"));
    let f2_len = u32::from_le_bytes(f2[180..184].try_into().unwrap()) as usize;
    assert_eq!(lenient.stdout, f2[512..512 + f2_len]);

    let strict = Command::new(&rescue_bin)
        .args(["--strict", "--spool"])
        .arg(&spool)
        .output()
        .unwrap();
    assert_eq!(strict.status.code(), Some(1), "--strict must reject damaged catalog");
    assert!(String::from_utf8_lossy(&strict.stderr).contains("frame_hash mismatch"));
}

#[test]
fn inspect_empty_spool_and_unsigned_key_warnings() {
    let tmp = TempDir::new().unwrap();

    // Minor: neotape-inspect on empty spool fails compliance (exit 1).
    let empty_spool = tmp.path().join("empty");
    fs::create_dir(&empty_spool).unwrap();
    let empty_inspect = Command::new(env!("CARGO_BIN_EXE_neotape-inspect"))
        .args(["--spool"])
        .arg(&empty_spool)
        .output()
        .unwrap();
    assert_eq!(empty_inspect.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&empty_inspect.stdout).contains("no NeoTape frames found on medium")
    );

    // M8: -k without --require-signed warns on unsigned frames in both inspect & extractor.
    let unsigned_spool = tmp.path().join("unsigned");
    fs::create_dir(&unsigned_spool).unwrap();
    fs::copy(
        golden_dir().join("unsigned_f1_catalog.bin"),
        unsigned_spool.join("NT000000.NTS"),
    )
    .unwrap();
    fs::copy(
        golden_dir().join("unsigned_f2_content.bin"),
        unsigned_spool.join("NT000001.NTS"),
    )
    .unwrap();
    fs::copy(
        golden_dir().join("unsigned_f3_end.bin"),
        unsigned_spool.join("NT000002.NTS"),
    )
    .unwrap();

    let inspect_warn = Command::new(env!("CARGO_BIN_EXE_neotape-inspect"))
        .args(["--spool"])
        .arg(&unsigned_spool)
        .args(["-k"])
        .arg(keys_dir().join("test_nopass.pub"))
        .output()
        .unwrap();
    assert_eq!(inspect_warn.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&inspect_warn.stderr).contains("unsigned"),
        "expected unsigned warning from inspect -k:\n{}",
        String::from_utf8_lossy(&inspect_warn.stderr)
    );

    let ext_sock = tmp.path().join("m8.sock");
    let ext_uri = format!("unix://{}", ext_sock.display());
    let mut ext = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-extractor"))
            .args(["--listen", &ext_uri, "-o"])
            .arg(tmp.path().join("m8.out"))
            .args(["-k"])
            .arg(keys_dir().join("test_nopass.pub"))
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&ext_sock, &mut ext);
    let r = Command::new(env!("CARGO_BIN_EXE_neotape-read"))
        .args(["--spool"])
        .arg(&unsigned_spool)
        .args(["--connect", &ext_uri])
        .output()
        .unwrap();
    assert_eq!(r.status.code(), Some(0));
    let ext_out = ext.wait_with_timeout(Duration::from_secs(15));
    assert_eq!(ext_out.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&ext_out.stderr).contains("unsigned"),
        "expected unsigned warning from extractor -k:\n{}",
        String::from_utf8_lossy(&ext_out.stderr)
    );
}

#[test]
fn atomic_catalog_output_mt_pax_warning_summary_and_archiver_prevalidation() {
    let tmp = TempDir::new().unwrap();

    // Minor: neotape-catalog -p X -o X writes atomically without self-truncating X!
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("keep.txt"), b"keep").unwrap();
    fs::write(src.join("gone.txt"), b"gone").unwrap();
    let plan = tmp.path().join("atomic.plan");
    let mk_plan = Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
        .args(["-C"])
        .arg(&src)
        .args(["-o"])
        .arg(&plan)
        .arg(".")
        .output()
        .unwrap();
    assert_eq!(mk_plan.status.code(), Some(0));
    let orig_plan_bytes = fs::read(&plan).unwrap();

    let in_place = Command::new(env!("CARGO_BIN_EXE_neotape-catalog"))
        .args(["-p"])
        .arg(&plan)
        .args(["-o"])
        .arg(&plan)
        .output()
        .unwrap();
    assert_eq!(in_place.status.code(), Some(0));
    assert_eq!(fs::read(&plan).unwrap(), orig_plan_bytes);

    // M4 (A2): mt-pax -p with a missing planned file exits 0 and reports warnings=1 skipped=1.
    fs::remove_file(src.join("gone.txt")).unwrap();
    let pax_out = Command::new(env!("CARGO_BIN_EXE_mt-pax"))
        .args(["-p"])
        .arg(&plan)
        .args(["-f"])
        .arg(tmp.path().join("out.pax"))
        .output()
        .unwrap();
    assert_eq!(pax_out.status.code(), Some(0));
    let pax_err = String::from_utf8_lossy(&pax_out.stderr);
    assert!(
        pax_err.contains("warnings=1 skipped=1"),
        "expected warnings=1 skipped=1 in mt-pax stderr:\n{pax_err}"
    );

    // Minor: neotape-archiver pre-validates trailing garbage in plan BEFORE binding socket.
    let bad_plan = tmp.path().join("bad.plan");
    let mut corrupted = orig_plan_bytes;
    corrupted.extend_from_slice(b"/99/1/z//bad\0\n");
    fs::write(&bad_plan, &corrupted).unwrap();
    let bad_sock = tmp.path().join("never-bound.sock");
    let bad_arch = Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
        .args(["--listen", &format!("unix://{}", bad_sock.display()), "-p"])
        .arg(&bad_plan)
        .output()
        .unwrap();
    assert_eq!(bad_arch.status.code(), Some(1));
    assert!(!bad_sock.exists(), "invalid plan must fail before binding socket");
}
