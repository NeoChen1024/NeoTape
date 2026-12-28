//! End-to-end CLI regression tests covering all Phase 0-4 code-review findings:
//! - B3/B4/M3: `--salvage` replay dedup, foreign-UID skip, corrupt first frame, corrupt
//!   `archive_end` + `SIGTERM` clean flush.
//! - M5 (A4): `neotape-extractor` stays alive on wrong volume loaded mid-restore.
//! - A3: C99 `neotape_rescue` default Advisory Catalog Exception vs `--strict`.
//! - M4 (A2), M8, and minor CLI safety regressions (empty-spool inspect compliance,
//!   in-place atomic `neotape-catalog -p X -o X`, pre-validated plan on `neotape-archiver`).

use std::fs;
use std::io::Read;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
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
    let compile = Command::new("make")
        .current_dir(&bundle_dir)
        .arg("CFLAGS=-O2 -Werror")
        .output()
        .unwrap();
    assert_eq!(
        compile.status.code(),
        Some(0),
        "make failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&compile.stdout),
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

    for extra in [&[][..], &["-B", "0"][..]] {
        let lenient = Command::new(&rescue_bin)
            .args(extra)
            .args(["--spool"])
            .arg(&spool)
            .output()
            .unwrap();
        assert_eq!(
            lenient.status.code(),
            Some(0),
            "default lenient mode ({extra:?}) failed:\n{}",
            String::from_utf8_lossy(&lenient.stderr)
        );
        let lenient_err = String::from_utf8_lossy(&lenient.stderr);
        assert!(lenient_err.contains("downgraded advisory ch_catalog"));
        assert!(lenient_err.contains("archive_digest mismatch downgraded"));
        let f2_len = u32::from_le_bytes(f2[180..184].try_into().unwrap()) as usize;
        assert_eq!(lenient.stdout, f2[512..512 + f2_len]);

        let strict = Command::new(&rescue_bin)
            .args(extra)
            .args(["--strict", "--spool"])
            .arg(&spool)
            .output()
            .unwrap();
        assert_eq!(
            strict.status.code(),
            Some(1),
            "--strict ({extra:?}) must reject damaged catalog"
        );
        assert!(String::from_utf8_lossy(&strict.stderr).contains("frame_hash mismatch"));
    }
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

#[test]
fn atomic_output_writer_follows_symlinks_without_stale_tail_bytes() {
    // J1: -o pointing to a symlink (existing or dangling) must preserve the symlink,
    // replace the target atomically, and leave zero stale tail bytes from a longer prior file.
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("a.txt"), b"hello").unwrap();

    let real_plan = tmp.path().join("real.plan");
    fs::write(&real_plan, vec![b'X'; 4096]).unwrap();
    let link_plan = tmp.path().join("latest.plan");
    symlink(&real_plan, &link_plan).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
        .args(["-C"])
        .arg(&src)
        .args(["-o"])
        .arg(&link_plan)
        .arg(".")
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "neotape-plan symlink write failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        fs::symlink_metadata(&link_plan)
            .unwrap()
            .file_type()
            .is_symlink(),
        "symlink must be preserved"
    );
    let updated = fs::read(&real_plan).unwrap();
    assert!(updated.len() < 1024, "stale tail bytes remained: len={}", updated.len());
    assert!(
        !updated.windows(16).any(|w| w == [b'X'; 16]),
        "stale 'X' run remained in target"
    );

    // Dangling symlink must create the resolved target atomically while keeping the symlink.
    let dangling_target = tmp.path().join("new-target.plan");
    let dangling_link = tmp.path().join("dangling.plan");
    symlink(&dangling_target, &dangling_link).unwrap();
    let out2 = Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
        .args(["-C"])
        .arg(&src)
        .args(["-o"])
        .arg(&dangling_link)
        .arg(".")
        .output()
        .unwrap();
    assert_eq!(
        out2.status.code(),
        Some(0),
        "neotape-plan dangling symlink failed:\n{}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert!(
        fs::symlink_metadata(&dangling_link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(&dangling_target).unwrap().len(), updated.len());
}

fn proc_cpu_ticks(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    // Fields after ')': index 0 is state (field 3), so utime (14) = 11, stime (15) = 12.
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some(utime + stime)
}

#[test]
fn volume_server_does_not_busy_spin_waiting_for_writer_after_producer_finishes() {
    // J2: after the producer finishes queuing a small archive, the server waiting for a
    // writer connection must block cleanly rather than spinning on a permanently-HUP wake pipe.
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("small.bin");
    fs::write(&src, vec![0x33u8; 8 * 1024]).unwrap();
    let sock = tmp.path().join("raw.sock");
    let uri = format!("unix://{}", sock.display());

    let mut srv = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-raw-store"))
            .args(["--listen", &uri, "-i"])
            .arg(&src)
            .args(["-b", "8K", "-n", "j2-idle"])
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&sock, &mut srv);
    // Give the producer thread time to enqueue the 2 frames and exit.
    thread::sleep(Duration::from_millis(150));

    let pid = srv.id();
    let ticks_before = proc_cpu_ticks(pid).expect("read /proc/<pid>/stat");
    thread::sleep(Duration::from_millis(400));
    let ticks_after = proc_cpu_ticks(pid).expect("read /proc/<pid>/stat");
    let delta = ticks_after.saturating_sub(ticks_before);
    assert!(
        delta < 10,
        "volume_server busy-spun while waiting for writer: {delta} CPU ticks in 400 ms"
    );

    let w = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["--connect", &uri, "--null"])
        .output()
        .unwrap();
    assert_eq!(w.status.code(), Some(0));
    let srv_out = srv.wait_with_timeout(Duration::from_secs(10));
    assert_eq!(srv_out.status.code(), Some(0));
}

fn build_rescue_from_bundle(tmp: &Path) -> (PathBuf, PathBuf) {
    let bot_tar = tmp.join("bot.tar");
    let build = Command::new(repo_root().join("rescue/build_bundle.sh"))
        .arg(&bot_tar)
        .output()
        .unwrap();
    assert_eq!(build.status.code(), Some(0));
    let extract_dir = tmp.join("bundle");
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
    let compile = Command::new("make")
        .current_dir(&bundle_dir)
        .arg("CFLAGS=-O2 -Werror")
        .output()
        .unwrap();
    assert_eq!(
        compile.status.code(),
        Some(0),
        "make failed:\n{}",
        String::from_utf8_lossy(&compile.stderr)
    );
    let bin = bundle_dir.join("neotape_rescue");
    (bundle_dir, bin)
}

#[test]
fn c99_rescue_flushes_verified_data_before_verifier_or_reader_error() {
    // J3: slow downstream consumer + verifier error or missing second volume must still
    // emit 100% of verified bytes preceding the failure (matching -B 0), then exit 1.
    let tmp = TempDir::new().unwrap();
    let (_, rescue_bin) = build_rescue_from_bundle(tmp.path());

    let block_kib = 64u16;
    let payload_cap = usize::from(block_kib) * 1024 - 512;
    let total_frames = 100usize;
    let mut fb = FrameBuilder::new(FrameBuilderConfig {
        payload_kind: PayloadKind::Raw,
        volume_block_size_kib: block_kib,
        archive_name: "j3-flush".to_owned(),
        archive_uid: [0x51u8; 32],
        base_archive_uid: [0u8; 32],
        created_utc: 1_718_400_000,
        signed: false,
        first_global_seq: 1,
        initial_content_bytes: 0,
        initial_archive_digest: [0u8; 32],
    })
    .unwrap();
    fb.begin_content_slice(1).unwrap();
    let raw_payload = vec![0xA5u8; payload_cap * total_frames];
    let mut frames = fb.feed(&raw_payload).unwrap();
    frames.push(fb.finish_stream().unwrap());
    assert_eq!(frames.len(), total_frames);

    // Case A: frame 80 corrupted -> all 79 preceding verified frames must still reach stdout.
    let spool_corrupt = tmp.path().join("spool-corrupt");
    fs::create_dir(&spool_corrupt).unwrap();
    let mut corrupt_bytes = Vec::new();
    for (idx, f) in frames.iter().enumerate() {
        let mut rec = f.record.clone();
        if idx == 79 {
            rec[512] ^= 0xFF;
        }
        corrupt_bytes.extend_from_slice(&rec);
    }
    fs::write(spool_corrupt.join("NT000000.NTS"), &corrupt_bytes).unwrap();

    let mut child_a = Command::new(&rescue_bin)
        .args(["-B", "4M", "--spool"])
        .arg(&spool_corrupt)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Pause before draining stdout so out_q fills and verifier hits corruption while writer waits.
    thread::sleep(Duration::from_millis(250));
    let mut out_a = Vec::new();
    child_a
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut out_a)
        .unwrap();
    let res_a = ChildGuard::new(child_a).wait_with_timeout(Duration::from_secs(10));
    assert_eq!(res_a.status.code(), Some(1));
    assert_eq!(
        out_a.len(),
        79 * payload_cap,
        "J3 verifier error dropped verified bytes"
    );

    // Case B: clean vol1 followed by nonexistent vol2 -> all 100 vol1 frames must flush.
    let spool_clean = tmp.path().join("spool-clean");
    fs::create_dir(&spool_clean).unwrap();
    let clean_bytes: Vec<u8> = frames.iter().flat_map(|f| f.record.iter().copied()).collect();
    fs::write(spool_clean.join("NT000000.NTS"), &clean_bytes).unwrap();

    let mut child_b = Command::new(&rescue_bin)
        .args(["-B", "4M", "--spool"])
        .arg(&spool_clean)
        .args(["--spool"])
        .arg(tmp.path().join("missing-vol2"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(250));
    let mut out_b = Vec::new();
    child_b
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut out_b)
        .unwrap();
    let res_b = ChildGuard::new(child_b).wait_with_timeout(Duration::from_secs(10));
    assert_eq!(res_b.status.code(), Some(1));
    assert_eq!(
        out_b.len(),
        total_frames * payload_cap,
        "J3 reader error dropped verified bytes"
    );
}

fn proc_vm_rss_kib(pid: u32) -> Option<u64> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

#[test]
fn c99_rescue_buffer_size_bounds_rss_for_short_frames_in_large_blocks() {
    // J4: 32 short slices inside 8 MiB records (256 MiB physical, 3.2 KiB payload) under -B 2M
    // with a paused downstream must bound RSS by alloc_size, not queue all 256 MiB.
    let tmp = TempDir::new().unwrap();
    let (_, rescue_bin) = build_rescue_from_bundle(tmp.path());

    let mut fb = FrameBuilder::new(FrameBuilderConfig {
        payload_kind: PayloadKind::Raw,
        volume_block_size_kib: 8192,
        archive_name: "j4-rss".to_owned(),
        archive_uid: [0x62u8; 32],
        base_archive_uid: [0u8; 32],
        created_utc: 1_718_400_000,
        signed: false,
        first_global_seq: 1,
        initial_content_bytes: 0,
        initial_archive_digest: [0u8; 32],
    })
    .unwrap();
    let spool = tmp.path().join("spool-8m");
    fs::create_dir(&spool).unwrap();
    let mut all_recs = Vec::new();
    for s in 1..=32u64 {
        fb.begin_content_slice(s).unwrap();
        // Slice 1 emits 1 MiB so the 64 KiB stdout pipe fills and blocks the writer thread;
        // slices 2..=32 emit 100 bytes each inside 8 MiB records to exercise alloc_size capping.
        let slice_len = if s == 1 { 1024 * 1024 } else { 100 };
        assert!(fb.feed(&vec![0x42u8; slice_len]).unwrap().is_empty());
        all_recs.extend_from_slice(&fb.finish_stream().unwrap().record);
    }
    all_recs.extend_from_slice(&fb.build_archive_end().unwrap().record);
    fs::write(spool.join("NT000000.NTS"), &all_recs).unwrap();

    let mut child = Command::new(&rescue_bin)
        .args(["-B", "2M", "--spool"])
        .arg(&spool)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    thread::sleep(Duration::from_millis(350));
    let rss_kib = proc_vm_rss_kib(pid).expect("rescue exited before the RSS sample");
    let mut drained = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut drained)
        .unwrap();
    let res = ChildGuard::new(child).wait_with_timeout(Duration::from_secs(15));
    assert_eq!(
        res.status.code(),
        Some(0),
        "J4 run failed:\n{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert_eq!(drained.len(), 1024 * 1024 + 3100);
    assert!(
        rss_kib < 96 * 1024,
        "J4 RSS exceeded bound under -B 2M: {rss_kib} KiB (256 MiB archive queued?)"
    );
}

#[test]
fn rescue_makefile_switches_portable_and_threads_cleanly_without_stale_objects() {
    // J5: switching from default SIMD+pthread (or from a failed SIMD compile) to
    // PORTABLE=1 THREADS=0 without `make clean` must rebuild cleanly and drop pthread_create.
    let tmp = TempDir::new().unwrap();
    let (bundle_dir, bin) = build_rescue_from_bundle(tmp.path());

    // 0. Dry-run (`make -n`) with changed flags must NOT delete existing binary or objects (N4).
    let dry = Command::new("make")
        .current_dir(&bundle_dir)
        .args(["-n", "PORTABLE=1", "THREADS=0", "CFLAGS=-O2 -Werror"])
        .output()
        .unwrap();
    assert_eq!(dry.status.code(), Some(0));
    assert!(bin.exists(), "make -n deleted neotape_rescue");
    assert!(
        bundle_dir.join("blake3_dispatch.o").exists(),
        "make -n deleted object files"
    );

    // 1. Immediate switch from successful default build to PORTABLE=1 THREADS=0.
    let sw = Command::new("make")
        .current_dir(&bundle_dir)
        .args(["PORTABLE=1", "THREADS=0", "CFLAGS=-O2 -Werror"])
        .output()
        .unwrap();
    assert_eq!(
        sw.status.code(),
        Some(0),
        "make PORTABLE=1 THREADS=0 failed:\n{}",
        String::from_utf8_lossy(&sw.stderr)
    );
    let nm = Command::new("nm").args(["-u"]).arg(&bin).output().unwrap();
    assert!(
        !String::from_utf8_lossy(&nm.stdout).contains("pthread_create"),
        "THREADS=0 binary still references pthread_create"
    );

    // 2. On x86_64, simulate a compiler lacking -mavx512f failing mid-build, then fallback
    //    without `make clean`.
    #[cfg(target_arch = "x86_64")]
    {
        let fake_cc = tmp.path().join("no-avx512-cc.sh");
        fs::write(
            &fake_cc,
            "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = \"-mavx512f\" ] && exit 1; done\nexec cc \"$@\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_cc, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let failed = Command::new("make")
            .current_dir(&bundle_dir)
            .arg(format!("CC={}", fake_cc.display()))
            .arg("CFLAGS=-O2 -Werror")
            .output()
            .unwrap();
        assert_ne!(failed.status.code(), Some(0), "expected fake_cc AVX-512 failure");

        let fallback = Command::new("make")
            .current_dir(&bundle_dir)
            .arg(format!("CC={}", fake_cc.display()))
            .args(["PORTABLE=1", "THREADS=0", "CFLAGS=-O2 -Werror"])
            .output()
            .unwrap();
        assert_eq!(
            fallback.status.code(),
            Some(0),
            "fallback after failed SIMD build failed:\n{}",
            String::from_utf8_lossy(&fallback.stderr)
        );
    }
}

#[test]
fn salvage_interrupts_idle_reader_and_rejects_zero_recovered_frames() {
    let tmp = TempDir::new().unwrap();

    // Case A: SIGINT while an idle reader holds a connection open must interrupt promptly
    // and exit 1 because zero valid NeoTape frames were recovered without archive_end.
    let sock = tmp.path().join("salvage-idle.sock");
    let uri = format!("unix://{}", sock.display());
    let mut ext = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-extractor"))
            .args(["--listen", &uri, "-o"])
            .arg(tmp.path().join("idle.out"))
            .arg("--salvage")
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&sock, &mut ext);
    let _idle_client = UnixStream::connect(&sock).unwrap();
    thread::sleep(Duration::from_millis(80));
    let pid = ext.id().to_string();
    assert!(Command::new("kill").args(["-INT", &pid]).status().unwrap().success());
    let out_a = ext.wait_with_timeout(Duration::from_secs(3));
    assert_eq!(
        out_a.status.code(),
        Some(1),
        "expected exit 1 on 0 recovered frames; stderr:\n{}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out_a.stderr).contains("recovered no valid NeoTape frames"),
        "stderr:\n{}",
        String::from_utf8_lossy(&out_a.stderr)
    );

    // Case B: valid 0-byte archive (archive_end with 0 slices / 0 content bytes) exits 0.
    let mut fb = FrameBuilder::new(FrameBuilderConfig {
        payload_kind: PayloadKind::Raw,
        volume_block_size_kib: 4,
        archive_name: "empty-valid".to_owned(),
        archive_uid: [0x73u8; 32],
        base_archive_uid: [0u8; 32],
        created_utc: 1_718_400_000,
        signed: false,
        first_global_seq: 1,
        initial_content_bytes: 0,
        initial_archive_digest: [0u8; 32],
    })
    .unwrap();
    let end_rec = fb.build_archive_end().unwrap().record;
    let empty_spool = tmp.path().join("empty-valid-spool");
    fs::create_dir(&empty_spool).unwrap();
    fs::write(empty_spool.join("NT000000.NTS"), &end_rec).unwrap();
    let out_b = tmp.path().join("empty.out");
    let res_b = run_salvage_over_spools(&[&empty_spool], &out_b, false);
    assert_eq!(
        res_b.status.code(),
        Some(0),
        "valid 0-byte archive must exit 0:\n{}",
        String::from_utf8_lossy(&res_b.stderr)
    );
    assert_eq!(fs::read(&out_b).unwrap(), b"");

    // Case C: spool with offset-0 corrupted first content frame followed by archive_end in
    // next file recovers frames 2..3 (losing only frame 1) and warns with content byte mismatch;
    // when all content frames are missing, salvage warns with emitted=0 declared=<payload.len()>.
    let (records, payload) = build_four_frame_archive([0x74u8; 32], "n2-offset0");
    let mut bad_magic_f1 = records[0].clone();
    bad_magic_f1[0] ^= 0xFF;
    let n2_spool = tmp.path().join("n2-spool");
    fs::create_dir(&n2_spool).unwrap();
    fs::write(
        n2_spool.join("NT000000.NTS"),
        [&bad_magic_f1[..], &records[1][..], &records[2][..]].concat(),
    )
    .unwrap();
    fs::write(n2_spool.join("NT000001.NTS"), &records[3]).unwrap();
    let out_c = tmp.path().join("n2.out");
    let res_c = run_salvage_over_spools(&[&n2_spool], &out_c, false);
    assert_eq!(res_c.status.code(), Some(0));
    let err_c = String::from_utf8_lossy(&res_c.stderr);
    let recovered_c = payload.len() - 3584;
    let expected_partial = format!(
        "content byte mismatch: emitted={recovered_c} declared={}",
        payload.len()
    );
    assert!(
        err_c.contains(&expected_partial),
        "expected mismatch warning ({expected_partial}) in stderr:\n{err_c}"
    );
    assert_eq!(fs::read(&out_c).unwrap(), &payload[3584..]);

    let end_only_spool = tmp.path().join("n2-end-only");
    fs::create_dir(&end_only_spool).unwrap();
    fs::write(end_only_spool.join("NT000000.NTS"), &records[3]).unwrap();
    let out_d = tmp.path().join("n2-empty.out");
    let res_d = run_salvage_over_spools(&[&end_only_spool], &out_d, false);
    assert_eq!(res_d.status.code(), Some(0));
    let err_d = String::from_utf8_lossy(&res_d.stderr);
    let expected_zero = format!(
        "content byte mismatch: emitted=0 declared={}",
        payload.len()
    );
    assert!(
        err_d.contains(&expected_zero),
        "expected zero-emitted mismatch warning ({expected_zero}) in stderr:\n{err_d}"
    );
}

#[test]
fn rust_clis_expose_progress_flag_and_raw_store_tracks_sent_progress() {
    // 1. Every one of the 11 Rust CLI binaries must expose --progress in --help.
    let bins = [
        env!("CARGO_BIN_EXE_mt-pax"),
        env!("CARGO_BIN_EXE_neotape-plan"),
        env!("CARGO_BIN_EXE_neotape-archiver"),
        env!("CARGO_BIN_EXE_neotape-raw-store"),
        env!("CARGO_BIN_EXE_neotape-write"),
        env!("CARGO_BIN_EXE_neotape-read"),
        env!("CARGO_BIN_EXE_neotape-extractor"),
        env!("CARGO_BIN_EXE_neotape-inspect"),
        env!("CARGO_BIN_EXE_neotape-scan"),
        env!("CARGO_BIN_EXE_neotape-catalog"),
        env!("CARGO_BIN_EXE_neotape-dump"),
    ];
    for bin in bins {
        let out = Command::new(bin).arg("--help").output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{bin} --help failed");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("--progress"),
            "{bin} --help missing --progress"
        );
    }

    let bad = Command::new(env!("CARGO_BIN_EXE_neotape-raw-store"))
        .args(["--progress=bogus"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));

    let tmp = TempDir::new().unwrap();

    // 2. Rust `neotape-raw-store --progress=always` with a known-size input file paused >1.1s
    //    before any writer connects must emit 0.0% / eta --:-- (not 100% from queued reads: K7).
    let src = tmp.path().join("raw.bin");
    fs::write(&src, vec![0x55u8; 64 * 1024]).unwrap();
    let sock = tmp.path().join("prog.sock");
    let uri = format!("unix://{}", sock.display());
    let mut store = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-raw-store"))
            .args(["--listen", &uri, "-i"])
            .arg(&src)
            .args(["-b", "8K", "-n", "prog-test", "--progress=always"])
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&sock, &mut store);
    thread::sleep(Duration::from_millis(1250));
    let w = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["--connect", &uri, "--null", "--progress=never"])
        .output()
        .unwrap();
    assert_eq!(w.status.code(), Some(0));
    let store_out = store.wait_with_timeout(Duration::from_secs(10));
    assert_eq!(store_out.status.code(), Some(0));
    let store_err = String::from_utf8_lossy(&store_out.stderr);
    assert!(
        store_err.contains("in ") && store_err.contains("0B/64.0K ( 0.0%)") && store_err.contains("eta --:--"),
        "expected 0B/64.0K ( 0.0%) eta --:-- while writer has not connected:\n{store_err}"
    );

    // 3. `--progress=never` on non-TTY stays silent during the same >1.1s wait.
    let sock_never = tmp.path().join("prog-never.sock");
    let uri_never = format!("unix://{}", sock_never.display());
    let mut store_never = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-raw-store"))
            .args(["--listen", &uri_never, "-i"])
            .arg(&src)
            .args(["-b", "8K", "-n", "prog-never", "--progress=never"])
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&sock_never, &mut store_never);
    thread::sleep(Duration::from_millis(1200));
    let w2 = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["--connect", &uri_never, "--null", "--progress=never"])
        .output()
        .unwrap();
    assert_eq!(w2.status.code(), Some(0));
    let never_out = store_never.wait_with_timeout(Duration::from_secs(10));
    assert_eq!(never_out.status.code(), Some(0));
    let never_err = String::from_utf8_lossy(&never_out.stderr);
    assert!(
        !never_err.contains("eta "),
        "unexpected progress line under --progress=never:\n{never_err}"
    );
}

#[test]
fn c99_rescue_progress_modes_sync_fallback_and_invalid_flag() {
    let tmp = TempDir::new().unwrap();
    let (_, rescue_bin) = build_rescue_from_bundle(tmp.path());
    let mut fb = FrameBuilder::new(FrameBuilderConfig {
        payload_kind: PayloadKind::Raw,
        volume_block_size_kib: 64,
        archive_name: "c99-prog".to_owned(),
        archive_uid: [0x88u8; 32],
        base_archive_uid: [0u8; 32],
        created_utc: 1_718_400_000,
        signed: false,
        first_global_seq: 1,
        initial_content_bytes: 0,
        initial_archive_digest: [0u8; 32],
    })
    .unwrap();
    fb.begin_content_slice(1).unwrap();
    let mut frames_blob = Vec::new();
    let payload = vec![0x7Au8; 512 * 1024];
    for f in fb.feed(&payload).unwrap() {
        frames_blob.extend_from_slice(&f.record);
    }
    frames_blob.extend_from_slice(&fb.finish_stream().unwrap().record);
    frames_blob.extend_from_slice(&fb.build_archive_end().unwrap().record);
    let spool = tmp.path().join("c99-spool");
    fs::create_dir(&spool).unwrap();
    fs::write(spool.join("NT000000.NTS"), &frames_blob).unwrap();

    let bad = Command::new(&rescue_bin)
        .args(["--progress=bogus", "--spool"])
        .arg(&spool)
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));

    // Threaded (-B 2M) with --progress=always emits rates, ETA, and buf %.
    let mut child = Command::new(&rescue_bin)
        .args(["-B", "2M", "--progress=always", "--spool"])
        .arg(&spool)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(1250));
    let mut got = Vec::new();
    child.stdout.take().unwrap().read_to_end(&mut got).unwrap();
    let c99_out = ChildGuard::new(child).wait_with_timeout(Duration::from_secs(10));
    assert_eq!(c99_out.status.code(), Some(0));
    assert_eq!(got, payload);
    let c99_err = String::from_utf8_lossy(&c99_out.stderr);
    assert!(
        c99_err.contains("in ") && c99_err.contains("eta ") && c99_err.contains("buf "),
        "expected C99 1-second progress with ETA and buf on stderr:\n{c99_err}"
    );

    // Single-threaded (-B 0) synchronous tick fallback emits progress without `buf`.
    let mut sync_child = Command::new(&rescue_bin)
        .args(["-B", "0", "--progress=always", "--spool"])
        .arg(&spool)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(1250));
    let mut sync_got = Vec::new();
    sync_child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut sync_got)
        .unwrap();
    let sync_out = ChildGuard::new(sync_child).wait_with_timeout(Duration::from_secs(10));
    assert_eq!(sync_out.status.code(), Some(0));
    assert_eq!(sync_got, payload);
    let sync_err = String::from_utf8_lossy(&sync_out.stderr);
    assert!(
        sync_err.contains("in ") && sync_err.contains("eta ") && !sync_err.contains("buf "),
        "expected -B 0 sync progress with ETA and without buf:\n{sync_err}"
    );

    // --progress=never stays silent even when output stalls >1.1s.
    let mut never_child = Command::new(&rescue_bin)
        .args(["-B", "2M", "--progress=never", "--spool"])
        .arg(&spool)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(1200));
    let mut never_got = Vec::new();
    never_child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut never_got)
        .unwrap();
    let never_out = ChildGuard::new(never_child).wait_with_timeout(Duration::from_secs(10));
    assert_eq!(never_out.status.code(), Some(0));
    assert_eq!(never_got, payload);
    let never_err = String::from_utf8_lossy(&never_out.stderr);
    assert!(
        !never_err.contains("eta "),
        "unexpected progress output under C99 --progress=never:\n{never_err}"
    );
}

#[test]
fn mt_pax_plan_fifo_and_verbose_slice_diagnostics_k1_k6() {
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("src");
    fs::create_dir(&src_dir).unwrap();
    fs::write(src_dir.join("hello.txt"), b"fifo-plan-k1-payload").unwrap();

    let plan_path = tmp.path().join("plan.txt");
    let plan_out = Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
        .args(["-C"])
        .arg(&src_dir)
        .args(["-o"])
        .arg(&plan_path)
        .args(["--progress=never", "hello.txt"])
        .output()
        .unwrap();
    assert_eq!(plan_out.status.code(), Some(0));

    // K1 + L3 regression: `mt-pax -p <FIFO> --progress=always` must not consume the FIFO during
    // pre-scan, and both sides use bounded ChildGuard timeouts so any regression fails fast.
    let fifo_path = tmp.path().join("plan.fifo");
    let mkfifo = Command::new("mkfifo").arg(&fifo_path).status().unwrap();
    assert!(mkfifo.success());

    let feeder = ChildGuard::new(
        Command::new("sh")
            .args(["-c", "cat \"$1\" > \"$2\"", "sh"])
            .arg(&plan_path)
            .arg(&fifo_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );

    let pax_out_file = tmp.path().join("out.pax");
    let pax_child = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_mt-pax"))
            .args(["-p"])
            .arg(&fifo_path)
            .args(["-f"])
            .arg(&pax_out_file)
            .args(["-v", "--progress=always"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let pax_res = pax_child.wait_with_timeout(Duration::from_secs(15));
    let feeder_res = feeder.wait_with_timeout(Duration::from_secs(5));
    assert_eq!(feeder_res.status.code(), Some(0));
    assert_eq!(
        pax_res.status.code(),
        Some(0),
        "mt-pax failed reading plan from FIFO:\n{}",
        String::from_utf8_lossy(&pax_res.stderr)
    );
    assert!(fs::metadata(&pax_out_file).unwrap().len() >= 1024);
    let pax_err = String::from_utf8_lossy(&pax_res.stderr);
    assert!(
        pax_err.contains("mt-pax: slice 1 complete: pax_bytes="),
        "expected K6 verbose per-slice diagnostic from mt-pax -v:\n{pax_err}"
    );

    // K6 regression: `neotape-archiver -v` emits catalog and per-slice diagnostics.
    let sock = tmp.path().join("arch-v.sock");
    let uri = format!("unix://{}", sock.display());
    let mut arch = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
            .args(["--listen", &uri, "-p"])
            .arg(&plan_path)
            .args(["-b", "8K", "-n", "verb-test", "-v", "--progress=never"])
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&sock, &mut arch);
    let w = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["--connect", &uri, "--null", "--progress=never"])
        .output()
        .unwrap();
    assert_eq!(w.status.code(), Some(0));
    let arch_out = arch.wait_with_timeout(Duration::from_secs(10));
    assert_eq!(arch_out.status.code(), Some(0));
    let arch_err = String::from_utf8_lossy(&arch_out.stderr);
    assert!(
        arch_err.contains("neotape-archiver: catalog queued: frames=")
            && arch_err.contains("neotape-archiver: slice 1 queued: pax_bytes="),
        "expected K6 verbose catalog & slice diagnostics from neotape-archiver -v:\n{arch_err}"
    );
}

const PTY_PROGRESS_SCRIPT: &str = r#"
import fcntl, os, pty, re, select, struct, subprocess, sys, termios, time

raw_store_bin, write_bin, rescue_bin, raw_src, damaged_spool, tmp_dir = sys.argv[1:7]

def make_pty(cols=60, rows=24):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    attrs = termios.tcgetattr(slave)
    attrs[1] &= ~termios.ONLCR  # raw \n so we verify exact bytes emitted by the tool
    termios.tcsetattr(slave, termios.TCSANOW, attrs)
    return master, slave

def drain_pty(master, proc, timeout=10.0):
    buf = bytearray()
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        r, _, _ = select.select([master], [], [], 0.05)
        if r:
            try:
                chunk = os.read(master, 4096)
                if not chunk:
                    break
                buf.extend(chunk)
            except OSError:
                break
        elif proc.poll() is not None:
            while True:
                r2, _, _ = select.select([master], [], [], 0.02)
                if not r2:
                    break
                try:
                    chunk = os.read(master, 4096)
                    if not chunk:
                        break
                    buf.extend(chunk)
                except OSError:
                    break
            break
    os.close(master)
    return bytes(buf)

def check_inline_frames(raw_bytes, max_len, label):
    frames = re.findall(rb"\r([^\r\n\x1b]*)\x1b\[K", raw_bytes)
    assert frames, f"{label}: expected at least one inline \\r...\\x1b[K frame, got {raw_bytes!r}"
    for f in frames:
        assert len(f) <= max_len, f"{label}: inline frame len {len(f)} > {max_len}: {f!r}"
    return frames

# Case A: Rust neotape-raw-store default `auto` on 60-col PTY truncates to <=59 and separates final diag.
sock_a = os.path.join(tmp_dir, "pty-a.sock")
uri_a = f"unix://{sock_a}"
m, s = make_pty(60)
p = subprocess.Popen(
    [raw_store_bin, "--listen", uri_a, "-i", raw_src, "-b", "8K", "-n", "pty-a"],
    stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=s, close_fds=True
)
os.close(s)
for _ in range(100):
    if os.path.exists(sock_a):
        break
    time.sleep(0.02)
time.sleep(1.3)
w = subprocess.run([write_bin, "--connect", uri_a, "--null", "--progress=never"], check=False)
assert w.returncode == 0, f"writer A failed: {w.returncode}"
raw_a = drain_pty(m, p)
assert p.wait(timeout=5) == 0
check_inline_frames(raw_a, 59, "rust-auto-60col")
assert b"\x1b[K\nneotape-raw-store: archive complete:" in raw_a, f"K4 newline missing in Rust PTY: {raw_a!r}"

# Case B: Rust --progress=never on 60-col PTY emits zero inline progress frames.
sock_b = os.path.join(tmp_dir, "pty-b.sock")
uri_b = f"unix://{sock_b}"
m, s = make_pty(60)
p = subprocess.Popen(
    [raw_store_bin, "--listen", uri_b, "-i", raw_src, "-b", "8K", "-n", "pty-b", "--progress=never"],
    stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=s, close_fds=True
)
os.close(s)
for _ in range(100):
    if os.path.exists(sock_b):
        break
    time.sleep(0.02)
time.sleep(1.25)
w = subprocess.run([write_bin, "--connect", uri_b, "--null", "--progress=never"], check=False)
assert w.returncode == 0
raw_b = drain_pty(m, p)
assert p.wait(timeout=5) == 0
assert b"\x1b[K" not in raw_b, f"unexpected inline progress under --progress=never: {raw_b!r}"

# Case C: C99 neotape_rescue default `auto` on 60-col PTY truncates to <=59 and puts \n before error diag.
m, s = make_pty(60)
p = subprocess.Popen(
    [rescue_bin, "-B", "2M", "--spool", damaged_spool],
    stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=s, close_fds=True
)
os.close(s)
time.sleep(1.3)
out_fd = p.stdout.fileno()
out_deadline = time.monotonic() + 10.0
while time.monotonic() < out_deadline:
    r, _, _ = select.select([out_fd], [], [], 0.1)
    if r:
        chunk = os.read(out_fd, 65536)
        if not chunk:
            break
    elif p.poll() is not None:
        break
p.stdout.close()
raw_c = drain_pty(m, p)
assert p.wait(timeout=5) == 1, f"expected damaged spool exit 1, got {p.returncode}"
check_inline_frames(raw_c, 59, "c99-auto-60col")
assert b"\x1b[K\nneotape_rescue:" in raw_c, f"K4 newline missing before C99 diagnostic: {raw_c!r}"

# Case D: C99 --prompt-next on 60-col controlling PTY suppresses progress ticks while waiting on prompt.
m, s = make_pty(60)
def attach_ctty():
    os.setsid()
    fcntl.ioctl(s, termios.TIOCSCTTY, 0)
p = subprocess.Popen(
    [rescue_bin, "-B", "2M", "--tape", "/dev/null", "--prompt-next"],
    stdin=s, stdout=subprocess.PIPE, stderr=s, preexec_fn=attach_ctty, close_fds=True
)
os.close(s)
prompt_buf = bytearray()
deadline = time.monotonic() + 5.0
while time.monotonic() < deadline and b"press Enter" not in prompt_buf:
    r, _, _ = select.select([m], [], [], 0.05)
    if r:
        prompt_buf.extend(os.read(m, 4096))
assert b"press Enter" in prompt_buf, f"missing prompt text: {prompt_buf!r}"
during_prompt = bytearray()
hold_end = time.monotonic() + 1.3
while time.monotonic() < hold_end:
    r, _, _ = select.select([m], [], [], 0.05)
    if r:
        during_prompt.extend(os.read(m, 4096))
assert b"\x1b[K" not in during_prompt, f"progress overwrote --prompt-next prompt: {during_prompt!r}"
os.write(m, b"q\n")
tail = drain_pty(m, p)
assert p.wait(timeout=5) == 1
assert b"aborted before archive_end" in (bytes(prompt_buf) + bytes(during_prompt) + tail)
print("PTY_ALL_PASS")
"#;

#[test]
fn pty_inline_progress_truncates_width_separates_diagnostics_and_pauses_prompt_k3_k4_k9() {
    let tmp = TempDir::new().unwrap();
    let (_, rescue_bin) = build_rescue_from_bundle(tmp.path());

    let raw_src = tmp.path().join("pty-raw.bin");
    fs::write(&raw_src, vec![0x33u8; 64 * 1024]).unwrap();

    // >2 MiB spool with a corrupted byte in the final content frame so with `-B 2M` the
    // verifier stalls behind `out_q` until after the 1s inline progress tick, then emits a
    // verification diagnostic while progress is visible (proving K4 newline separation).
    let mut fb = FrameBuilder::new(FrameBuilderConfig {
        payload_kind: PayloadKind::Raw,
        volume_block_size_kib: 64,
        archive_name: "pty-err".to_owned(),
        archive_uid: [0x99u8; 32],
        base_archive_uid: [0u8; 32],
        created_utc: 1_718_400_000,
        signed: false,
        first_global_seq: 1,
        initial_content_bytes: 0,
        initial_archive_digest: [0u8; 32],
    })
    .unwrap();
    fb.begin_content_slice(1).unwrap();
    let mut records = Vec::new();
    let big_payload = vec![0x42u8; 3 * 1024 * 1024];
    for f in fb.feed(&big_payload).unwrap() {
        records.push(f.record);
    }
    records.push(fb.finish_stream().unwrap().record);
    records.push(fb.build_archive_end().unwrap().record);
    let last_content_idx = records.len() - 2;
    records[last_content_idx][520] ^= 0x01;
    let damaged_spool = tmp.path().join("pty-damaged");
    fs::create_dir(&damaged_spool).unwrap();
    let mut blob = Vec::new();
    for rec in records {
        blob.extend_from_slice(&rec);
    }
    fs::write(damaged_spool.join("NT000000.NTS"), &blob).unwrap();

    let py_child = ChildGuard::new(
        Command::new("python3")
            .args(["-c", PTY_PROGRESS_SCRIPT])
            .arg(env!("CARGO_BIN_EXE_neotape-raw-store"))
            .arg(env!("CARGO_BIN_EXE_neotape-write"))
            .arg(&rescue_bin)
            .arg(&raw_src)
            .arg(&damaged_spool)
            .arg(tmp.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let out = py_child.wait_with_timeout(Duration::from_secs(30));
    assert_eq!(
        out.status.code(),
        Some(0),
        "PTY test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("PTY_ALL_PASS"));
}

#[test]
fn many_tiny_files_progress_uses_source_apparent_bytes_not_pax_overhead_l2() {
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("tiny");
    fs::create_dir(&src_dir).unwrap();
    // 2000 x 200-byte files = 400,000 apparent bytes (~391 KiB), but ~4 MiB of PAX stream
    // (~10x header + 512-byte padding overhead). Progress % must track apparent source bytes,
    // not PAX stream bytes.
    let body = vec![b'x'; 200];
    for i in 0..2000u32 {
        fs::write(src_dir.join(format!("f{i:04}.dat")), &body).unwrap();
    }

    let plan_path = tmp.path().join("tiny.plan");
    let plan_child = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
            .args(["-C"])
            .arg(&src_dir)
            .args(["-o"])
            .arg(&plan_path)
            .args(["--progress=never", "."])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let plan_out = plan_child.wait_with_timeout(Duration::from_secs(20));
    assert_eq!(plan_out.status.code(), Some(0));

    let mut child = Command::new(env!("CARGO_BIN_EXE_mt-pax"))
        .args(["-p"])
        .arg(&plan_path)
        .args(["-f", "-", "-B", "64K", "-j", "1", "--progress=always"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let guard = ChildGuard::new(child);

    // Drain ~512 KiB of PAX output (~12% of the ~4 MiB stream) and pause >1.2s so mt-pax
    // emits its 1s progress line while blocked on stdout.
    let mut first_part = vec![0u8; 512 * 1024];
    stdout.read_exact(&mut first_part).unwrap();
    thread::sleep(Duration::from_millis(1250));

    let mut rest = Vec::new();
    stdout.read_to_end(&mut rest).unwrap();
    let total_pax_bytes = first_part.len() + rest.len();
    assert!(
        total_pax_bytes > 2 * 1024 * 1024,
        "expected >2 MiB PAX stream for 2000 tiny files, got {total_pax_bytes}"
    );

    let out = guard.wait_with_timeout(Duration::from_secs(20));
    assert_eq!(out.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&out.stderr);
    let first_tick = stderr
        .lines()
        .find(|l| l.contains("eta "))
        .unwrap_or_else(|| panic!("expected at least one 1s progress line on stderr:\n{stderr}"));
    let pct_start = first_tick.find('(').expect("percent open paren") + 1;
    let pct_end = first_tick[pct_start..].find('%').expect("percent sign") + pct_start;
    let pct: f64 = first_tick[pct_start..pct_end].trim().parse().unwrap();
    assert!(
        pct > 0.0 && pct < 40.0,
        "expected small-file progress well below 40% after 512 KiB of ~{total_pax_bytes}B PAX, got {pct}% in line:\n{first_tick}"
    );
}

#[test]
fn cli_ux_eject_validation_completions_and_help_defaults() {
    // 1. --eject is rejected with usage exit 2 on non-tape targets (neotape-write & neotape-read).
    for args in [
        vec!["-c", "unix:///tmp/unused.sock", "--null", "--eject"],
        vec!["-c", "unix:///tmp/unused.sock", "--spool", "/tmp", "--eject"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains("--eject is only valid with --tape"));
    }
    let read_eject = Command::new(env!("CARGO_BIN_EXE_neotape-read"))
        .args(["-c", "unix:///tmp/unused.sock", "--spool", "/tmp", "--eject"])
        .output()
        .unwrap();
    assert_eq!(read_eject.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&read_eject.stderr).contains("--eject is only valid with --tape")
    );

    // 2. --help shows human-readable byte defaults (64G / 256M) instead of raw decimal integers,
    //    and every binary generates bash/zsh/fish completions standalone without required args.
    let help_checks = [
        (env!("CARGO_BIN_EXE_neotape-plan"), "[default: 64G]", "68719476736"),
        (env!("CARGO_BIN_EXE_mt-pax"), "[default: 256M]", "268435456"),
        (env!("CARGO_BIN_EXE_neotape-archiver"), "[default: 256M]", "268435456"),
        (env!("CARGO_BIN_EXE_neotape-write"), "[default: 256M]", "268435456"),
        (env!("CARGO_BIN_EXE_neotape-catalog"), "[default: 256M]", "268435456"),
    ];
    for (bin, want, forbid) in help_checks {
        let out = Command::new(bin).arg("--help").output().unwrap();
        assert_eq!(out.status.code(), Some(0));
        let help = String::from_utf8_lossy(&out.stdout);
        assert!(help.contains(want), "{bin} --help missing {want}:\n{help}");
        assert!(!help.contains(forbid), "{bin} --help still shows raw {forbid}:\n{help}");
    }

    let all_bins = [
        env!("CARGO_BIN_EXE_mt-pax"),
        env!("CARGO_BIN_EXE_neotape-plan"),
        env!("CARGO_BIN_EXE_neotape-archiver"),
        env!("CARGO_BIN_EXE_neotape-raw-store"),
        env!("CARGO_BIN_EXE_neotape-write"),
        env!("CARGO_BIN_EXE_neotape-read"),
        env!("CARGO_BIN_EXE_neotape-extractor"),
        env!("CARGO_BIN_EXE_neotape-inspect"),
        env!("CARGO_BIN_EXE_neotape-scan"),
        env!("CARGO_BIN_EXE_neotape-catalog"),
        env!("CARGO_BIN_EXE_neotape-dump"),
    ];
    for bin in all_bins {
        for shell in ["bash", "zsh", "fish"] {
            let out = Command::new(bin)
                .args(["--completions", shell])
                .output()
                .unwrap();
            assert_eq!(
                out.status.code(),
                Some(0),
                "{bin} --completions {shell} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                out.stdout.len() > 100,
                "{bin} --completions {shell} output too short"
            );
        }
    }
    let bad_comp = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["--completions", "tcsh"])
        .output()
        .unwrap();
    assert_eq!(bad_comp.status.code(), Some(2));
}

#[test]
fn cli_ux_consistent_verbosity_levels_across_tools() {
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("verb-src");
    fs::create_dir(&src_dir).unwrap();
    fs::write(src_dir.join("item.txt"), b"verbosity-test").unwrap();

    let p0 = tmp.path().join("p0.plan");
    let out0 = Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
        .args(["-C"])
        .arg(&src_dir)
        .args(["-o"])
        .arg(&p0)
        .args(["--progress=never", "item.txt"])
        .output()
        .unwrap();
    assert_eq!(out0.status.code(), Some(0));
    let err0 = String::from_utf8_lossy(&out0.stderr);
    assert!(!err0.contains("neotape-plan: slice:") && !err0.contains("neotape-plan: entry:"));

    let p1 = tmp.path().join("p1.plan");
    let out1 = Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
        .args(["-C"])
        .arg(&src_dir)
        .args(["-o"])
        .arg(&p1)
        .args(["-v", "--progress=never", "item.txt"])
        .output()
        .unwrap();
    assert_eq!(out1.status.code(), Some(0));
    let err1 = String::from_utf8_lossy(&out1.stderr);
    assert!(err1.contains("neotape-plan: slice:") && !err1.contains("neotape-plan: entry:"));

    let p2 = tmp.path().join("p2.plan");
    let out2 = Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
        .args(["-C"])
        .arg(&src_dir)
        .args(["-o"])
        .arg(&p2)
        .args(["-vv", "--progress=never", "item.txt"])
        .output()
        .unwrap();
    assert_eq!(out2.status.code(), Some(0));
    let err2 = String::from_utf8_lossy(&out2.stderr);
    assert!(err2.contains("neotape-plan: slice:") && err2.contains("neotape-plan: entry:"));

    let pax_out = tmp.path().join("verb.pax");
    let pax_vv = Command::new(env!("CARGO_BIN_EXE_mt-pax"))
        .args(["-p"])
        .arg(&p0)
        .args(["-f"])
        .arg(&pax_out)
        .args(["-vv", "--progress=never"])
        .output()
        .unwrap();
    assert_eq!(pax_vv.status.code(), Some(0));
    let pax_err = String::from_utf8_lossy(&pax_vv.stderr);
    assert!(
        pax_err.contains("mt-pax: slice 1 complete:")
            && pax_err.contains("mt-pax: entry: slice=1")
            && !pax_err.contains("neotape-pax:"),
        "unexpected mt-pax -vv stderr:\n{pax_err}"
    );
}

fn assert_strict_error_propagates_to_writer(
    plan_path: &Path,
    uri: &str,
    wait_sock: Option<&Path>,
    tcp_port: Option<u16>,
    block_size: &str,
) {
    let mut arch = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
            .args(["--listen", uri, "-p"])
            .arg(plan_path)
            .args([
                "--strict",
                "-b",
                block_size,
                "-B",
                "64K",
                "-j",
                "1",
                "-n",
                "strict-err",
                "--progress=never",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    if let Some(sp) = wait_sock {
        wait_for_socket(sp, &mut arch);
    } else if let Some(port) = tcp_port {
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < deadline, "TCP archiver did not start");
            thread::sleep(Duration::from_millis(15));
        }
    }

    let write_child = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-write"))
            .args(["--connect", uri, "--null", "--progress=never"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let w_out = write_child.wait_with_timeout(Duration::from_secs(15));
    let a_out = arch.wait_with_timeout(Duration::from_secs(15));
    assert_eq!(a_out.status.code(), Some(1), "uri={uri}");
    assert_eq!(w_out.status.code(), Some(1), "uri={uri}");
    let w_err = String::from_utf8_lossy(&w_out.stderr);
    assert!(
        w_err.contains("source error:") && w_err.contains("BLAKE3"),
        "uri={uri}: expected neotape-write to surface producer BLAKE3 error rather than Broken pipe:\n{w_err}"
    );
}

#[test]
fn client_error_propagation_and_atomic_output_preserves_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("err-src");
    fs::create_dir(&src_dir).unwrap();
    // Place >1 MiB of valid data before the corrupted file so with `-B 64K` and both `-b 8K`
    // and `-b 64K` the archiver fills its 16-frame queue and waits for `neotape-write` before
    // reading `z_corrupt.bin`.
    fs::write(src_dir.join("a_valid.bin"), vec![0xAAu8; 2 * 1024 * 1024]).unwrap();
    let target_file = src_dir.join("z_corrupt.bin");
    fs::write(&target_file, vec![0xBBu8; 64 * 1024]).unwrap();

    // 1. AtomicOutputWriter must preserve existing 0600 permissions when replacing a regular file.
    let secret_plan = tmp.path().join("secret.plan");
    fs::write(&secret_plan, b"old-secret").unwrap();
    fs::set_permissions(&secret_plan, fs::Permissions::from_mode(0o600)).unwrap();

    let plan_out = Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
        .args(["-C"])
        .arg(&src_dir)
        .args(["--hash", "-o"])
        .arg(&secret_plan)
        .args(["--progress=never", "a_valid.bin", "z_corrupt.bin"])
        .output()
        .unwrap();
    assert_eq!(plan_out.status.code(), Some(0));
    assert_eq!(
        fs::metadata(&secret_plan).unwrap().permissions().mode() & 0o777,
        0o600,
        "neotape-plan widened existing 0600 file permissions"
    );

    let cat_in_place = Command::new(env!("CARGO_BIN_EXE_neotape-catalog"))
        .args(["-p"])
        .arg(&secret_plan)
        .args(["--format", "raw", "-o"])
        .arg(&secret_plan)
        .args(["--progress=never"])
        .output()
        .unwrap();
    assert_eq!(cat_in_place.status.code(), Some(0));
    assert_eq!(
        fs::metadata(&secret_plan).unwrap().permissions().mode() & 0o777,
        0o600,
        "neotape-catalog widened existing 0600 file permissions"
    );

    // 1b. Symlink to a 0600 regular file must preserve both the symlink and 0600 target mode (n4).
    let link_plan = tmp.path().join("secret-link.plan");
    std::os::unix::fs::symlink(&secret_plan, &link_plan).unwrap();
    let plan_via_link = Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
        .args(["-C"])
        .arg(&src_dir)
        .args(["--hash", "-o"])
        .arg(&link_plan)
        .args(["--progress=never", "a_valid.bin", "z_corrupt.bin"])
        .output()
        .unwrap();
    assert_eq!(plan_via_link.status.code(), Some(0));
    assert!(
        fs::symlink_metadata(&link_plan)
            .unwrap()
            .file_type()
            .is_symlink(),
        "AtomicOutputWriter replaced symlink instead of target"
    );
    assert_eq!(
        fs::metadata(&secret_plan).unwrap().permissions().mode() & 0o777,
        0o600,
        "AtomicOutputWriter widened 0600 permissions behind symlink"
    );

    // 2. Mutate `z_corrupt.bin` after hashing so `neotape-archiver --strict` sends a wire
    //    `error` frame mid-session while `neotape-write` is actively writing and ACKing frames;
    //    test both Unix socket (-b 8K) and TCP loopback (-b 64K) for M1.
    fs::write(&target_file, vec![0xCCu8; 64 * 1024]).unwrap();

    let sock = tmp.path().join("err-prop.sock");
    let unix_uri = format!("unix://{}", sock.display());
    assert_strict_error_propagates_to_writer(&secret_plan, &unix_uri, Some(&sock), None, "8K");

    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let tcp_port = probe.local_addr().unwrap().port();
    drop(probe);
    let tcp_uri = format!("tcp://127.0.0.1:{tcp_port}");
    assert_strict_error_propagates_to_writer(&secret_plan, &tcp_uri, None, Some(tcp_port), "64K");
}

#[test]
fn cli_ux_review_m3_n1_n2_regressions() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let spool = tmp.path().join("spool");
    fs::create_dir(&spool).unwrap();

    // m3: neotape-scan --resume-output - must fail with usage exit 2 and never create '-'.
    let scan_dash = Command::new(env!("CARGO_BIN_EXE_neotape-scan"))
        .current_dir(tmp.path())
        .args(["--spool"])
        .arg(&spool)
        .args(["--resume-output", "-"])
        .output()
        .unwrap();
    assert_eq!(scan_dash.status.code(), Some(2));
    assert!(!tmp.path().join("-").exists());
    assert!(
        String::from_utf8_lossy(&scan_dash.stderr).contains("requires a file path, not '-'"),
        "stderr: {}",
        String::from_utf8_lossy(&scan_dash.stderr)
    );

    // n1: --completions redirected to /dev/full must exit 1 cleanly (never panic with 101).
    if let Ok(dev_full) = fs::OpenOptions::new().write(true).open("/dev/full") {
        let comp_full = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
            .args(["--completions", "bash"])
            .stdout(Stdio::from(dev_full))
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert_eq!(
            comp_full.status.code(),
            Some(1),
            "stderr: {}",
            String::from_utf8_lossy(&comp_full.stderr)
        );
        assert!(
            String::from_utf8_lossy(&comp_full.stderr).contains("write completions failed"),
            "stderr: {}",
            String::from_utf8_lossy(&comp_full.stderr)
        );
    }

    // n2: unreadable spool directory EACCES must NOT suggest tape group membership.
    let locked_spool = tmp.path().join("locked-spool");
    fs::create_dir(&locked_spool).unwrap();
    fs::set_permissions(&locked_spool, fs::Permissions::from_mode(0o000)).unwrap();
    let blocked = fs::read_dir(&locked_spool).is_err();
    if blocked {
        let out = Command::new(env!("CARGO_BIN_EXE_neotape-inspect"))
            .args(["--spool"])
            .arg(&locked_spool)
            .output()
            .unwrap();
        let _ = fs::set_permissions(&locked_spool, fs::Permissions::from_mode(0o700));
        assert_eq!(out.status.code(), Some(1));
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !err.contains("tape group") && err.contains("directory and file permissions"),
            "unexpected spool EACCES hint:\n{err}"
        );
    } else {
        let _ = fs::set_permissions(&locked_spool, fs::Permissions::from_mode(0o700));
    }
}
