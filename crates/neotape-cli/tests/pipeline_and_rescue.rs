//! End-to-end integration tests for Phase 3 socket pipelines (`neotape-raw-store`,
//! `neotape-write`, `neotape-read`, `neotape-extractor`) and cross-implementation
//! verification against the standalone C99 `rescue/neotape_rescue.c` extractor
//! compiled from a BOT recovery bundle.

use std::fs;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use neotape_core::common::{hex_encode, parse_created_utc_arg};
use neotape_core::format::{PayloadKind, derive_archive_uid, verify_record_integrity};
use neotape_core::protocol::{MessageType, decode_ack_frame, read_message, write_message};
use neotape_media::socket::parse_endpoint;
use neotape_session::frame_builder::{FrameBuilder, FrameBuilderConfig};
use neotape_session::volume_server::{VolumeServerOptions, run_volume_server};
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
            panic!("server exited prematurely with {status} before binding {}", path.display());
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for socket {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(15));
    }
}

fn deterministic_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed ^ 0x9E37_79B9_7F4A_7C15;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.push((state & 0xFF) as u8);
    }
    out
}

/// Build `bot.tar` via `rescue/build_bundle.sh` and extract it into `extract_dir`.
fn build_and_extract_rescue_bundle(tar_path: &Path, extract_dir: &Path) -> PathBuf {
    let script = repo_root().join("rescue/build_bundle.sh");
    let build = Command::new(&script)
        .arg(tar_path)
        .output()
        .expect("run build_bundle.sh");
    assert_eq!(
        build.status.code(),
        Some(0),
        "build_bundle.sh failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    fs::create_dir_all(extract_dir).unwrap();
    let unpack = Command::new("tar")
        .args(["-xf"])
        .arg(tar_path)
        .args(["-C"])
        .arg(extract_dir)
        .output()
        .expect("tar -xf bot.tar");
    assert_eq!(
        unpack.status.code(),
        Some(0),
        "tar -xf failed: {}",
        String::from_utf8_lossy(&unpack.stderr)
    );
    extract_dir.join("neotape-rescue")
}

/// Build `bot.tar`, extract it, and compile the default SIMD + 3-stage pthread
/// `neotape_rescue` binary via `make`.
fn build_and_make_rescue_from_bundle(tar_path: &Path, extract_dir: &Path) -> PathBuf {
    let bundle_dir = build_and_extract_rescue_bundle(tar_path, extract_dir);
    let make = Command::new("make")
        .current_dir(&bundle_dir)
        .arg("CFLAGS=-O2 -Werror")
        .output()
        .expect("make neotape_rescue");
    assert_eq!(
        make.status.code(),
        Some(0),
        "make failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&make.stdout),
        String::from_utf8_lossy(&make.stderr)
    );
    bundle_dir.join("neotape_rescue")
}

/// Build `bot.tar`, extract it, and compile `neotape_rescue` using the exact
/// documented zero-SIMD, zero-pthread single-line offline C99 command.
fn build_and_compile_portable_rescue_from_bundle(tar_path: &Path, extract_dir: &Path) -> PathBuf {
    let bundle_dir = build_and_extract_rescue_bundle(tar_path, extract_dir);
    let bin_path = bundle_dir.join("neotape_rescue");
    let compile = Command::new("cc")
        .current_dir(&bundle_dir)
        .args([
            "-O2",
            "-std=c99",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-Iblake3",
            "-DNEOTAPE_RESCUE_NO_THREADS",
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
        .expect("compile neotape_rescue");
    assert_eq!(
        compile.status.code(),
        Some(0),
        "cc failed: {}",
        String::from_utf8_lossy(&compile.stderr)
    );
    bin_path
}

/// Spawn a one-shot Unix-domain proxy that forwards NeoTape wire messages in both
/// directions while dropping `ack_frame` for `drop_ack_seq` to trigger cross-volume replay.
fn spawn_drop_ack_proxy(
    listen_path: &Path,
    upstream_path: PathBuf,
    drop_ack_seq: u64,
    dropped_flag: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    let listener = UnixListener::bind(listen_path).expect("bind proxy socket");
    thread::spawn(move || {
        let Ok((client, _)) = listener.accept() else {
            return;
        };
        let Ok(upstream) = UnixStream::connect(&upstream_path) else {
            return;
        };
        let mut c_read = client.try_clone().unwrap();
        let mut c_write = client;
        let mut u_read = upstream.try_clone().unwrap();
        let mut u_write = upstream;

        let t_down = thread::spawn(move || {
            while let Ok(Some(msg)) = read_message(&mut u_read) {
                if write_message(&mut c_write, &msg).is_err() {
                    break;
                }
            }
            let _ = c_write.shutdown(std::net::Shutdown::Write);
        });

        while let Ok(Some(msg)) = read_message(&mut c_read) {
            if msg.msg_type == MessageType::AckFrame
                && let Ok(seq) = decode_ack_frame(&msg.payload)
                && seq == drop_ack_seq
            {
                dropped_flag.store(true, Ordering::SeqCst);
                continue;
            }
            if write_message(&mut u_write, &msg).is_err() {
                break;
            }
        }
        let _ = u_write.shutdown(std::net::Shutdown::Write);
        let _ = t_down.join();
    })
}

fn restore_via_rust_pipeline(
    spools: &[&Path],
    out_path: &Path,
    verify_key: Option<&Path>,
    require_signed: bool,
    catalog_output: Option<&Path>,
) -> Output {
    let tmp = TempDir::new().unwrap();
    let sock = tmp.path().join("extractor.sock");
    let sock_uri = format!("unix://{}", sock.display());

    let mut ext_cmd = Command::new(env!("CARGO_BIN_EXE_neotape-extractor"));
    ext_cmd
        .args(["--listen", &sock_uri, "-o"])
        .arg(out_path)
        .stderr(Stdio::piped())
        .stdout(Stdio::piped());
    if let Some(key) = verify_key {
        ext_cmd.args(["--verify-key"]).arg(key);
    }
    if require_signed {
        ext_cmd.arg("--require-signed");
    }
    if let Some(cat) = catalog_output {
        ext_cmd.args(["--catalog-output"]).arg(cat);
    }
    let mut ext = ChildGuard::new(ext_cmd.spawn().expect("spawn neotape-extractor"));
    wait_for_socket(&sock, &mut ext);

    for spool in spools {
        let out = Command::new(env!("CARGO_BIN_EXE_neotape-read"))
            .args(["--spool"])
            .arg(spool)
            .args(["--connect", &sock_uri])
            .output()
            .expect("run neotape-read");
        assert_eq!(
            out.status.code(),
            Some(0),
            "neotape-read failed on {}: {}",
            spool.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    ext.wait_with_timeout(Duration::from_secs(20))
}

fn spawn_signed_raw_store(
    store_sock: &Path,
    source_file: &Path,
    base_uid_hex: &str,
) -> (String, ChildGuard) {
    let store_uri = format!("unix://{}", store_sock.display());
    let mut store = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-raw-store"))
            .args([
                "--listen",
                &store_uri,
                "-i",
                source_file.to_str().unwrap(),
                "-b",
                "16K",
                "-n",
                "phase3-e2e",
                "--created-utc",
                "2026-12-27T00:00:00Z",
                "--uid-salt",
                "hex:01020304",
                "--base-archive-uid",
                base_uid_hex,
                "--replay-window",
                "32",
                "--sign-key",
            ])
            .arg(keys_dir().join("test_nopass.sec"))
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn neotape-raw-store"),
    );
    wait_for_socket(store_sock, &mut store);
    (store_uri, store)
}

#[test]
fn raw_store_multi_volume_signed_lost_ack_replay_and_bot_bundle_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let source_bytes = deterministic_bytes(150 * 1024, 0xA1B2_C3D4);
    let source_file = tmp.path().join("source.bin");
    fs::write(&source_file, &source_bytes).unwrap();

    let bot_tar = tmp.path().join("bot.tar");
    let rescue_bin = build_and_make_rescue_from_bundle(&bot_tar, &tmp.path().join("rescue-build"));
    let bot_size = fs::metadata(&bot_tar).unwrap().len();

    let base_uid_hex = "11223344556677889900aabbccddeeff11223344556677889900aabbccddeeff";
    let store_sock = tmp.path().join("store.sock");
    let proxy_sock = tmp.path().join("proxy.sock");
    let proxy_uri = format!("unix://{}", proxy_sock.display());
    let (store_uri, store) = spawn_signed_raw_store(&store_sock, &source_file, base_uid_hex);

    // 1. Wrong verify key must fail auth BEFORE creating or touching the spool directory.
    let untouched_spool = tmp.path().join("untouched-spool");
    let bad_auth = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["--connect", &store_uri, "--spool"])
        .arg(&untouched_spool)
        .args(["--verify-key"])
        .arg(keys_dir().join("test_second.pub"))
        .output()
        .expect("run bad auth write");
    assert_eq!(bad_auth.status.code(), Some(1));
    assert!(
        !untouched_spool.exists(),
        "failed auth must not create media directory"
    );

    // 2. Volume 1 through proxy dropping ACK for global_seq=4, with BOT recovery bundle
    //    and capacity limit holding bundle + 4 x 16 KiB frames (exits 3).
    let ack_dropped = Arc::new(AtomicBool::new(false));
    let proxy_thread = spawn_drop_ack_proxy(
        &proxy_sock,
        store_sock.clone(),
        4,
        Arc::clone(&ack_dropped),
    );

    let vol1 = tmp.path().join("vol1");
    let vol1_limit = bot_size + 4 * 16 * 1024;
    let w1 = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["--connect", &proxy_uri, "--spool"])
        .arg(&vol1)
        .args(["--verify-key"])
        .arg(keys_dir().join("test_nopass.pub"))
        .args(["--recovery-bundle"])
        .arg(&bot_tar)
        .args(["--max-volume-bytes", &vol1_limit.to_string()])
        .output()
        .expect("run vol1 write");
    assert_eq!(
        w1.status.code(),
        Some(3),
        "vol1 expected exit 3; stderr:\n{}",
        String::from_utf8_lossy(&w1.stderr)
    );
    proxy_thread.join().unwrap();
    assert!(ack_dropped.load(Ordering::SeqCst), "proxy must drop ACK 4");
    assert_eq!(
        fs::read(vol1.join("RECOVERY.TAR")).unwrap(),
        fs::read(&bot_tar).unwrap(),
        "spool RECOVERY.TAR must match source bot.tar"
    );

    // 3. Volume 2 connects directly, receives replay of global_seq=4, finishes archive_end.
    let vol2 = tmp.path().join("vol2");
    let w2 = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["--connect", &store_uri, "--spool"])
        .arg(&vol2)
        .args(["--verify-key"])
        .arg(keys_dir().join("test_nopass.pub"))
        .output()
        .expect("run vol2 write");
    assert_eq!(
        w2.status.code(),
        Some(0),
        "vol2 failed: {}",
        String::from_utf8_lossy(&w2.stderr)
    );

    let store_out = store.wait_with_timeout(Duration::from_secs(20));
    assert_eq!(
        store_out.status.code(),
        Some(0),
        "neotape-raw-store failed: {}",
        String::from_utf8_lossy(&store_out.stderr)
    );

    verify_multi_volume_restores(
        tmp.path(),
        &vol1,
        &vol2,
        &bot_tar,
        &rescue_bin,
        &source_bytes,
        base_uid_hex,
    );
}

fn verify_multi_volume_restores(
    work: &Path,
    vol1: &Path,
    vol2: &Path,
    bot_tar: &Path,
    rescue_bin: &Path,
    source_bytes: &[u8],
    base_uid_hex: &str,
) {
    // 4. Rust restore (`neotape-read` x2 -> `neotape-extractor --require-signed`).
    let restored_rust = work.join("restored_rust.bin");
    let ext_out = restore_via_rust_pipeline(
        &[vol1, vol2],
        &restored_rust,
        Some(&keys_dir().join("test_nopass.pub")),
        true,
        None,
    );
    assert_eq!(
        ext_out.status.code(),
        Some(0),
        "extractor failed: {}",
        String::from_utf8_lossy(&ext_out.stderr)
    );
    let ext_stderr = String::from_utf8_lossy(&ext_out.stderr);
    assert!(
        ext_stderr.contains("suppressed replay global_seq=4"),
        "missing replay diagnostic:\n{ext_stderr}"
    );
    assert!(
        ext_stderr.contains(base_uid_hex),
        "missing base_archive_uid warning:\n{ext_stderr}"
    );
    assert_eq!(fs::read(&restored_rust).unwrap(), source_bytes);

    // 5. Cross-implementation restore via C99 `neotape_rescue` compiled from RECOVERY.TAR!
    let restored_c99 = work.join("restored_c99.bin");
    let c99_out = Command::new(rescue_bin)
        .args(["--spool"])
        .arg(vol1)
        .args(["--spool"])
        .arg(vol2)
        .args(["-o"])
        .arg(&restored_c99)
        .output()
        .expect("run neotape_rescue");
    assert_eq!(
        c99_out.status.code(),
        Some(0),
        "neotape_rescue failed: {}",
        String::from_utf8_lossy(&c99_out.stderr)
    );
    let c99_stderr = String::from_utf8_lossy(&c99_out.stderr);
    assert!(
        c99_stderr.contains("suppressed replay global_seq=4"),
        "c99 missing replay diagnostic:\n{c99_stderr}"
    );
    assert!(
        c99_stderr.contains(base_uid_hex),
        "c99 missing base_archive_uid warning:\n{c99_stderr}"
    );
    assert_eq!(fs::read(&restored_c99).unwrap(), source_bytes);

    // 6. BOT tar placed as NT000000.NTS (simulating tape dump with non-NeoTape BOT prefix).
    let bot_vol1 = work.join("bot-vol1");
    fs::create_dir_all(&bot_vol1).unwrap();
    fs::copy(bot_tar, bot_vol1.join("NT000000.NTS")).unwrap();
    fs::copy(vol1.join("NT000000.NTS"), bot_vol1.join("NT000001.NTS")).unwrap();

    let restored_c99_bot = work.join("restored_c99_bot.bin");
    let c99_bot = Command::new(rescue_bin)
        .args(["--spool"])
        .arg(&bot_vol1)
        .args(["--spool"])
        .arg(vol2)
        .args(["-o"])
        .arg(&restored_c99_bot)
        .output()
        .expect("run neotape_rescue on BOT-prefixed spool");
    assert_eq!(
        c99_bot.status.code(),
        Some(0),
        "c99 BOT-prefixed failed: {}",
        String::from_utf8_lossy(&c99_bot.stderr)
    );
    assert!(
        String::from_utf8_lossy(&c99_bot.stderr).contains("skipped 1 non-NeoTape BOT"),
        "expected BOT prefix skip log"
    );
    assert_eq!(fs::read(&restored_c99_bot).unwrap(), source_bytes);

    let restored_rust_bot = work.join("restored_rust_bot.bin");
    let rust_bot = restore_via_rust_pipeline(
        &[&bot_vol1, vol2],
        &restored_rust_bot,
        Some(&keys_dir().join("test_nopass.pub")),
        true,
        None,
    );
    assert_eq!(rust_bot.status.code(), Some(0));
    assert_eq!(fs::read(&restored_rust_bot).unwrap(), source_bytes);
}

#[test]
fn raw_store_null_sink_and_deterministic_uid_salt() {
    let tmp = TempDir::new().unwrap();
    let payload = deterministic_bytes(40 * 1024, 0x55AA_1234);
    let src_file = tmp.path().join("in.bin");
    fs::write(&src_file, &payload).unwrap();

    let created = parse_created_utc_arg("2026-12-27T12:34:56Z").unwrap();
    let expected_uid = derive_archive_uid(
        PayloadKind::Raw,
        8,
        "salt-check",
        &[0u8; 32],
        created,
        b"my-utf8-salt",
    )
    .unwrap();
    let expected_uid_hex = hex_encode(&expected_uid);

    let sock = tmp.path().join("null.sock");
    let uri = format!("unix://{}", sock.display());
    let mut store = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-raw-store"))
            .args([
                "--listen",
                &uri,
                "-i",
                src_file.to_str().unwrap(),
                "-b",
                "8K",
                "-n",
                "salt-check",
                "--created-utc",
                "2026-12-27T12:34:56Z",
                "--uid-salt",
                "my-utf8-salt",
            ])
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&sock, &mut store);

    // Split across two --null volumes using --max-volume-bytes 24K (3 x 8K frames).
    let w1 = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["--connect", &uri, "--null", "--max-volume-bytes", "24K"])
        .output()
        .unwrap();
    assert_eq!(
        w1.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&w1.stderr)
    );

    let w2 = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["--connect", &uri, "--null"])
        .output()
        .unwrap();
    assert_eq!(
        w2.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&w2.stderr)
    );

    let out = store.wait_with_timeout(Duration::from_secs(15));
    assert_eq!(out.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(&expected_uid_hex),
        "expected derived archive_uid {expected_uid_hex} in stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn spawn_resumed_slice_server(
    sock_path: &Path,
    archive_uid: [u8; 32],
    initial_digest: [u8; 32],
    content_bytes: &[u8],
) -> (String, thread::JoinHandle<()>) {
    let mut fb2 = FrameBuilder::new(FrameBuilderConfig {
        payload_kind: PayloadKind::Pax,
        volume_block_size_kib: 8,
        archive_name: "resume-test".to_owned(),
        archive_uid,
        base_archive_uid: [0u8; 32],
        created_utc: 1_700_000_000,
        signed: false,
        first_global_seq: 2,
        initial_content_bytes: 0,
        initial_archive_digest: initial_digest,
    })
    .unwrap();
    fb2.begin_content_slice(1).unwrap();
    let mut resumed_frames = fb2.feed(content_bytes).unwrap();
    resumed_frames.push(fb2.finish_stream().unwrap());
    let end_frame = fb2.build_archive_end().unwrap();

    let sock_uri = format!("unix://{}", sock_path.display());
    let listen_addr = parse_endpoint(&sock_uri).unwrap();
    let server_uri = sock_uri.clone();
    let handle = thread::spawn(move || {
        run_volume_server(
            VolumeServerOptions {
                listen_address: listen_addr,
                listen_display: server_uri,
                log_label: "test-resume-srv".to_owned(),
                archive_uid,
                volume_block_size_kib: 8,
                replay_window: 32,
                queue_capacity: 16,
                first_global_seq: 2,
                initial_volume_seq_num: 1,
                frame_signer: None,
                on_ack: None,
                progress_counters: None,
                debug: false,
            },
            move |q| {
                // Lead with tape_eof just like a resumed archiver; --resume discards it.
                q.send_tape_eof()?;
                for f in resumed_frames {
                    q.send_frame(f)?;
                }
                q.send_tape_eof()?;
                q.send_frame(end_frame)?;
                Ok(())
            },
        )
        .unwrap();
    });

    let deadline = Instant::now() + Duration::from_secs(10);
    while !sock_path.exists() {
        assert!(Instant::now() < deadline, "resume server socket timeout");
        thread::sleep(Duration::from_millis(10));
    }
    (sock_uri, handle)
}

#[test]
fn write_resume_position_check_and_extractor_catalog_output() {
    let tmp = TempDir::new().unwrap();
    let archive_uid = [0x42u8; 32];
    let catalog_bytes = b"/neotape-plan/1\0\n/archive_name/resume-test\0\n".to_vec();
    let content_bytes = deterministic_bytes(20 * 1024, 0xCAFE_BABE);

    // Step 1: Build leading ch_catalog frame (global_seq=1) and write to spool as NT000000.NTS.
    let mut fb = FrameBuilder::new(FrameBuilderConfig {
        payload_kind: PayloadKind::Pax,
        volume_block_size_kib: 8,
        archive_name: "resume-test".to_owned(),
        archive_uid,
        base_archive_uid: [0u8; 32],
        created_utc: 1_700_000_000,
        signed: false,
        first_global_seq: 1,
        initial_content_bytes: 0,
        initial_archive_digest: [0u8; 32],
    })
    .unwrap();
    fb.begin_catalog().unwrap();
    assert!(fb.feed(&catalog_bytes).unwrap().is_empty());
    let cat_frame = fb.finish_stream().unwrap();
    let (cat_hdr, _) = verify_record_integrity(&cat_frame.record).unwrap();
    assert_eq!(cat_hdr.global_frame_seq_num, 1);

    let spool = tmp.path().join("resumed-spool");
    fs::create_dir_all(&spool).unwrap();
    fs::write(spool.join("NT000000.NTS"), &cat_frame.record).unwrap();

    let wrong_spool = tmp.path().join("wrong-spool");
    fs::create_dir_all(&wrong_spool).unwrap();
    fs::copy(
        golden_dir().join("unsigned_f1_catalog.bin"),
        wrong_spool.join("NT000000.NTS"),
    )
    .unwrap();

    let sock_path = tmp.path().join("resume.sock");
    let (sock_uri, srv_handle) =
        spawn_resumed_slice_server(&sock_path, archive_uid, fb.archive_digest(), &content_bytes);

    // Wrong spool must be rejected by resume position guard.
    let bad = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["--connect", &sock_uri, "--spool"])
        .arg(&wrong_spool)
        .arg("--resume")
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("resume position mismatch"),
        "stderr: {}",
        String::from_utf8_lossy(&bad.stderr)
    );
    assert!(
        !wrong_spool.join("NT000001.NTS").exists(),
        "rejected resume must not write new files"
    );

    // Matching spool (ending at ch_catalog END, global_seq=1) succeeds!
    let good = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["--connect", &sock_uri, "--spool"])
        .arg(&spool)
        .arg("--resume")
        .output()
        .unwrap();
    assert_eq!(
        good.status.code(),
        Some(0),
        "valid resume failed: {}",
        String::from_utf8_lossy(&good.stderr)
    );
    srv_handle.join().unwrap();

    verify_resumed_outputs(tmp.path(), &spool, &catalog_bytes, &content_bytes);
}

fn verify_resumed_outputs(
    work: &Path,
    spool: &Path,
    catalog_bytes: &[u8],
    content_bytes: &[u8],
) {
    // Restore via neotape-extractor --catalog-output and verify BOTH catalog & content!
    let out_content = work.join("out_content.bin");
    let out_catalog = work.join("out_catalog.plan");
    let ext = restore_via_rust_pipeline(
        &[spool],
        &out_content,
        None,
        false,
        Some(&out_catalog),
    );
    assert_eq!(
        ext.status.code(),
        Some(0),
        "extractor failed: {}",
        String::from_utf8_lossy(&ext.stderr)
    );
    assert_eq!(fs::read(&out_content).unwrap(), content_bytes);
    assert_eq!(fs::read(&out_catalog).unwrap(), catalog_bytes);

    // Also restore via portable single-line C99 neotape_rescue (zero SIMD, zero pthread):
    // must skip ch_catalog, verify chain, emit only content!
    let bot_tar = work.join("bot.tar");
    let rescue_bin =
        build_and_compile_portable_rescue_from_bundle(&bot_tar, &work.join("c99-portable"));
    let c99_out_file = work.join("c99_content.bin");
    let c99 = Command::new(&rescue_bin)
        .args(["--spool"])
        .arg(spool)
        .args(["-o"])
        .arg(&c99_out_file)
        .output()
        .unwrap();
    assert_eq!(
        c99.status.code(),
        Some(0),
        "c99 failed: {}",
        String::from_utf8_lossy(&c99.stderr)
    );
    assert_eq!(fs::read(&c99_out_file).unwrap(), content_bytes);

    // CLI usage guard: --skip-position-check without --resume must exit 2.
    let bad_flag = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args([
            "--connect",
            "unix:///tmp/unused.sock",
            "--spool",
            spool.to_str().unwrap(),
            "--skip-position-check",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_flag.status.code(), Some(2));
}

#[test]
fn c99_rescue_verifies_golden_archives_and_rejects_truncated_and_negative_frames() {
    let tmp = TempDir::new().unwrap();
    let bot_tar = tmp.path().join("bot.tar");
    let rescue_bin = build_and_make_rescue_from_bundle(&bot_tar, &tmp.path().join("c99"));

    // 1. Independent Python golden archive: catalog + content + vol-2 replay + archive_end.
    let golden_spool = tmp.path().join("golden-unsigned");
    fs::create_dir_all(&golden_spool).unwrap();
    fs::write(
        golden_spool.join("NT000000.NTS"),
        fs::read(golden_dir().join("unsigned_f1_catalog.bin")).unwrap(),
    )
    .unwrap();
    fs::write(
        golden_spool.join("NT000001.NTS"),
        [
            fs::read(golden_dir().join("unsigned_f2_content.bin")).unwrap(),
            fs::read(golden_dir().join("unsigned_f2_replay_vol2.bin")).unwrap(),
        ]
        .concat(),
    )
    .unwrap();
    fs::write(
        golden_spool.join("NT000002.NTS"),
        fs::read(golden_dir().join("unsigned_f3_end.bin")).unwrap(),
    )
    .unwrap();

    let out_u = Command::new(&rescue_bin)
        .args(["--spool"])
        .arg(&golden_spool)
        .output()
        .unwrap();
    assert_eq!(
        out_u.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out_u.stderr)
    );
    // Golden unsigned_f2_content carries 256 bytes of payload (starting at byte 512).
    let f2_raw = fs::read(golden_dir().join("unsigned_f2_content.bin")).unwrap();
    let f2_len = u32::from_le_bytes(f2_raw[180..184].try_into().unwrap()) as usize;
    assert_eq!(out_u.stdout, f2_raw[512..512 + f2_len]);
    assert!(String::from_utf8_lossy(&out_u.stderr).contains("suppressed replay global_seq=2"));

    // 2. Truncated archive missing archive_end MUST exit non-zero.
    let trunc_spool = tmp.path().join("truncated");
    fs::create_dir_all(&trunc_spool).unwrap();
    fs::write(
        trunc_spool.join("NT000000.NTS"),
        fs::read(golden_dir().join("dep_raw_f1_content.bin")).unwrap(),
    )
    .unwrap();
    let out_trunc = Command::new(&rescue_bin)
        .args(["--spool"])
        .arg(&trunc_spool)
        .output()
        .unwrap();
    assert_eq!(out_trunc.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out_trunc.stderr).contains("archive_end"),
        "stderr: {}",
        String::from_utf8_lossy(&out_trunc.stderr)
    );

    // 3. Every single one of the 36 independent negative golden vectors MUST be rejected.
    let mut neg_count = 0usize;
    for entry in fs::read_dir(golden_dir()).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if !name.starts_with("neg_")
            || !path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("bin"))
        {
            continue;
        }
        neg_count += 1;
        let case_dir = tmp.path().join(&name);
        fs::create_dir_all(&case_dir).unwrap();
        if name == "neg_bad_magic.bin" || name == "neg_bad_record_size_mismatch.bin" {
            // Place a valid 4 KiB frame first so bad magic isn't skipped as a BOT prefix
            // and bad_record_size_mismatch (declaring 8 KiB inside a 4 KiB record) is read
            // as a 4 KiB record and hits record_size mismatch directly.
            fs::copy(
                golden_dir().join("unsigned_f1_catalog.bin"),
                case_dir.join("NT000000.NTS"),
            )
            .unwrap();
            fs::copy(&path, case_dir.join("NT000001.NTS")).unwrap();
        } else {
            fs::copy(&path, case_dir.join("NT000000.NTS")).unwrap();
        }
        let out = Command::new(&rescue_bin)
            .args(["--spool"])
            .arg(&case_dir)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(1),
            "neotape_rescue unexpectedly accepted {name}"
        );
        let err_text = String::from_utf8_lossy(&out.stderr);
        assert!(
            !err_text.contains("input ended before archive_end"),
            "neotape_rescue did not reject {name} at frame validation; stderr:\n{err_text}"
        );
    }
    assert_eq!(neg_count, 36, "expected all 36 negative golden vectors");
}

#[test]
fn c99_rescue_pipeline_buffer_modes_trailing_archive_and_epipe() {
    let tmp = TempDir::new().unwrap();
    let bot_tar = tmp.path().join("bot.tar");
    let rescue_bin = build_and_make_rescue_from_bundle(&bot_tar, &tmp.path().join("c99"));

    // 1. Multi-file golden archive followed by a corrupt trailing NT000003.NTS after archive_end:
    //    both default threaded mode, tight -B 2M, and synchronous -B 0 must stop at archive_end.
    let multi_spool = tmp.path().join("multi-archive-spool");
    fs::create_dir_all(&multi_spool).unwrap();
    fs::copy(
        golden_dir().join("unsigned_f1_catalog.bin"),
        multi_spool.join("NT000000.NTS"),
    )
    .unwrap();
    fs::copy(
        golden_dir().join("unsigned_f2_content.bin"),
        multi_spool.join("NT000001.NTS"),
    )
    .unwrap();
    fs::copy(
        golden_dir().join("unsigned_f3_end.bin"),
        multi_spool.join("NT000002.NTS"),
    )
    .unwrap();
    fs::copy(
        golden_dir().join("neg_bad_magic.bin"),
        multi_spool.join("NT000003.NTS"),
    )
    .unwrap();

    let f2_raw = fs::read(golden_dir().join("unsigned_f2_content.bin")).unwrap();
    let f2_len = u32::from_le_bytes(f2_raw[180..184].try_into().unwrap()) as usize;
    let expected = &f2_raw[512..512 + f2_len];

    for extra in [&[][..], &["-B", "2M"][..], &["-B", "0"][..]] {
        let out_multi = Command::new(&rescue_bin)
            .args(extra)
            .args(["--spool"])
            .arg(&multi_spool)
            .output()
            .unwrap();
        assert_eq!(
            out_multi.status.code(),
            Some(0),
            "trailing file after archive_end ({extra:?}) failed:\n{}",
            String::from_utf8_lossy(&out_multi.stderr)
        );
        assert_eq!(out_multi.stdout, expected);
    }

    // 2. Invalid --buffer-size values must exit 2.
    for bad_buf in ["1M", "4G", "abc", "-1"] {
        let res = Command::new(&rescue_bin)
            .args(["-B", bad_buf, "--spool"])
            .arg(&multi_spool)
            .output()
            .unwrap();
        assert_eq!(
            res.status.code(),
            Some(2),
            "expected exit 2 for -B {bad_buf}"
        );
    }

    // 3. Broken stdout pipe (EPIPE) must exit 1 cleanly without hanging or SIGPIPE death.
    let big_spool = tmp.path().join("epipe-spool");
    fs::create_dir_all(&big_spool).unwrap();
    let mut fb = FrameBuilder::new(FrameBuilderConfig {
        payload_kind: PayloadKind::Raw,
        volume_block_size_kib: 64,
        archive_name: "epipe-test".to_owned(),
        archive_uid: [0x77u8; 32],
        base_archive_uid: [0u8; 32],
        created_utc: 1_700_000_000,
        signed: false,
        first_global_seq: 1,
        initial_content_bytes: 0,
        initial_archive_digest: [0u8; 32],
    })
    .unwrap();
    fb.begin_content_slice(1).unwrap();
    let mut big_recs = Vec::new();
    let chunk = vec![0x5Au8; 64 * 1024];
    for _ in 0..32 {
        for f in fb.feed(&chunk).unwrap() {
            big_recs.extend_from_slice(&f.record);
        }
    }
    big_recs.extend_from_slice(&fb.finish_stream().unwrap().record);
    big_recs.extend_from_slice(&fb.build_archive_end().unwrap().record);
    fs::write(big_spool.join("NT000000.NTS"), &big_recs).unwrap();

    let mut child = Command::new(&rescue_bin)
        .args(["-B", "2M", "--spool"])
        .arg(&big_spool)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let epipe_out = ChildGuard::new(child).wait_with_timeout(Duration::from_secs(10));
    assert_eq!(
        epipe_out.status.code(),
        Some(1),
        "expected exit 1 on broken stdout pipe; status={:?} stderr:\n{}",
        epipe_out.status,
        String::from_utf8_lossy(&epipe_out.stderr)
    );
}
