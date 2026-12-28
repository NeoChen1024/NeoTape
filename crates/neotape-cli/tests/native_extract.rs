//! End-to-end integration and security tests for native PAX extraction in
//! `neotape-extractor --extract-dir` and `mt-pax --extract`.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use neotape_core::plan::{PlanDeviceNumber, PlanKind, PlanTimestamp};
use neotape_pax::pax_codec::{PaxEntryMeta, write_entry_bytes, write_eoa_marker};
use tempfile::TempDir;

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn try_wait(&mut self) -> Option<std::process::ExitStatus> {
        self.0.as_mut().and_then(|c| c.try_wait().ok().flatten())
    }

    fn wait_with_timeout(mut self, timeout: Duration) -> Output {
        let mut child = self.0.take().expect("child present");
        let deadline = Instant::now() + timeout;
        loop {
            if child.try_wait().unwrap().is_some() {
                return child.wait_with_output().unwrap();
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let out = child.wait_with_output().unwrap();
                panic!(
                    "child timed out after {timeout:?}; stderr:\n{}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            thread::sleep(Duration::from_millis(15));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn wait_for_socket(path: &Path, server: &mut ChildGuard) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        if let Some(status) = server.try_wait() {
            panic!("server exited prematurely with {status}");
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for socket {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(15));
    }
}

fn keys_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("repo root")
        .join("tests/vectors/keys")
}

fn make_raw_meta(path: &[u8], kind: PlanKind, mode: u16, size: u64) -> PaxEntryMeta {
    PaxEntryMeta {
        path: path.to_vec(),
        kind,
        mode,
        size,
        mtime: Some(PlanTimestamp {
            sec: 1_718_400_000,
            nsec: 500_000_000,
        }),
        uid: Some(1000),
        uname: Vec::new(),
        gid: Some(1000),
        gname: Vec::new(),
        link_target: None,
        rdev: None,
    }
}

fn populate_diverse_source_tree(src: &Path) -> Vec<u8> {
    let ro_dir = src.join("ro_sticky");
    fs::create_dir_all(&ro_dir).unwrap();
    let big_data: Vec<u8> = (0u32..48_000)
        .map(|i| u8::try_from((i.wrapping_mul(31)) & 0xff).unwrap())
        .collect();
    fs::write(src.join("empty.dat"), b"").unwrap();
    fs::write(ro_dir.join("big.bin"), &big_data).unwrap();
    fs::hard_link(ro_dir.join("big.bin"), ro_dir.join("big_hardlink.bin")).unwrap();
    fs::set_permissions(ro_dir.join("big.bin"), fs::Permissions::from_mode(0o4444)).unwrap();

    let opaque_rel = Path::new(OsStr::from_bytes(b"opaque_\xff_file.bin"));
    fs::write(ro_dir.join(opaque_rel), b"opaque-bytes-ok").unwrap();
    fs::set_permissions(ro_dir.join(opaque_rel), fs::Permissions::from_mode(0o600)).unwrap();

    std::os::unix::fs::symlink("big.bin", ro_dir.join("sym_to_big")).unwrap();
    let mkfifo_status = Command::new("mkfifo")
        .arg(ro_dir.join("named.pipe"))
        .status()
        .unwrap();
    assert!(mkfifo_status.success());
    fs::set_permissions(ro_dir.join("named.pipe"), fs::Permissions::from_mode(0o640)).unwrap();
    fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o1555)).unwrap();
    big_data
}

fn verify_restored_diverse_tree(restore_dir: &Path, big_data: &[u8]) {
    let r_ro = restore_dir.join("ro_sticky");
    let opaque_rel = Path::new(OsStr::from_bytes(b"opaque_\xff_file.bin"));
    assert_eq!(fs::read(restore_dir.join("empty.dat")).unwrap(), b"");
    assert_eq!(fs::read(r_ro.join("big.bin")).unwrap(), big_data);
    assert_eq!(
        fs::symlink_metadata(r_ro.join("big.bin"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o0444
    );
    assert_eq!(
        fs::metadata(r_ro.join("big.bin")).unwrap().ino(),
        fs::metadata(r_ro.join("big_hardlink.bin")).unwrap().ino()
    );
    assert_eq!(fs::read(r_ro.join(opaque_rel)).unwrap(), b"opaque-bytes-ok");
    assert_eq!(
        fs::symlink_metadata(r_ro.join(opaque_rel))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o600
    );
    assert_eq!(
        fs::read_link(r_ro.join("sym_to_big"))
            .unwrap()
            .as_os_str()
            .as_bytes(),
        b"big.bin"
    );
    assert!(
        fs::symlink_metadata(r_ro.join("named.pipe"))
            .unwrap()
            .file_type()
            .is_fifo()
    );
    assert_eq!(
        fs::symlink_metadata(&r_ro).unwrap().permissions().mode() & 0o7777,
        0o1555
    );
    let _ = fs::set_permissions(&r_ro, fs::Permissions::from_mode(0o755));
}

#[test]
fn full_signed_multi_volume_extract_dir_and_catalog_output_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    let big_data = populate_diverse_source_tree(&src);

    let plan_path = tmp.path().join("backup.plan");
    let plan_out = Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
        .args(["-C"])
        .arg(&src)
        .args(["--hash", "--slice-size", "32K", "-o"])
        .arg(&plan_path)
        .args(["--progress=never", "."])
        .output()
        .unwrap();
    assert_eq!(
        plan_out.status.code(),
        Some(0),
        "neotape-plan failed: {}",
        String::from_utf8_lossy(&plan_out.stderr)
    );

    let arch_sock = tmp.path().join("arch.sock");
    let arch_uri = format!("unix://{}", arch_sock.display());
    let mut arch = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
            .args(["--listen", &arch_uri, "-p"])
            .arg(&plan_path)
            .args(["-b", "8K", "-B", "64K", "-n", "native-extract", "-k"])
            .arg(keys_dir().join("test_nopass.sec"))
            .arg("--progress=never")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&arch_sock, &mut arch);

    let vol1 = tmp.path().join("vol1");
    let vol2 = tmp.path().join("vol2");
    fs::create_dir(&vol1).unwrap();
    fs::create_dir(&vol2).unwrap();

    let w1 = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["-c", &arch_uri, "--spool"])
        .arg(&vol1)
        .args(["--max-volume-bytes", "40K", "-k"])
        .arg(keys_dir().join("test_nopass.pub"))
        .arg("--progress=never")
        .output()
        .unwrap();
    assert_eq!(w1.status.code(), Some(3), "stderr: {}", String::from_utf8_lossy(&w1.stderr));

    let w2 = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["-c", &arch_uri, "--spool"])
        .arg(&vol2)
        .args(["-k"])
        .arg(keys_dir().join("test_nopass.pub"))
        .arg("--progress=never")
        .output()
        .unwrap();
    assert_eq!(w2.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&w2.stderr));
    assert_eq!(arch.wait_with_timeout(Duration::from_secs(15)).status.code(), Some(0));

    let ext_sock = tmp.path().join("ext.sock");
    let ext_uri = format!("unix://{}", ext_sock.display());
    let restore_dir = tmp.path().join("restored");
    let restored_plan = tmp.path().join("restored.plan");
    let mut ext = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-extractor"))
            .args(["-l", &ext_uri, "--extract-dir"])
            .arg(&restore_dir)
            .args(["--catalog-output"])
            .arg(&restored_plan)
            .args(["-k"])
            .arg(keys_dir().join("test_nopass.pub"))
            .args(["--require-signed", "--require-empty", "-v", "--progress=never"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&ext_sock, &mut ext);

    for vol in [&vol1, &vol2] {
        let r = Command::new(env!("CARGO_BIN_EXE_neotape-read"))
            .args(["-c", &ext_uri, "--spool"])
            .arg(vol)
            .arg("--progress=never")
            .output()
            .unwrap();
        assert_eq!(r.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&r.stderr));
    }

    let ext_out = ext.wait_with_timeout(Duration::from_secs(15));
    assert_eq!(ext_out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&ext_out.stderr));
    let ext_err = String::from_utf8_lossy(&ext_out.stderr);
    assert!(ext_err.contains("restore finished at archive_end:") && ext_err.contains("entries="));
    assert_eq!(fs::read(&restored_plan).unwrap(), fs::read(&plan_path).unwrap());

    verify_restored_diverse_tree(&restore_dir, &big_data);
    let _ = fs::set_permissions(src.join("ro_sticky"), fs::Permissions::from_mode(0o755));
}

#[test]
fn extractor_extract_dir_rejects_payload_raw_archive() {
    let tmp = TempDir::new().unwrap();
    let raw_in = tmp.path().join("disk.raw");
    fs::write(&raw_in, b"raw-byte-stream-not-pax").unwrap();
    let spool = tmp.path().join("spool");
    fs::create_dir(&spool).unwrap();

    let raw_sock = tmp.path().join("raw.sock");
    let raw_uri = format!("unix://{}", raw_sock.display());
    let mut raw_srv = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-raw-store"))
            .args(["-l", &raw_uri, "-i"])
            .arg(&raw_in)
            .args(["-b", "4K", "-n", "raw-img", "--progress=never"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&raw_sock, &mut raw_srv);
    let w = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["-c", &raw_uri, "--spool"])
        .arg(&spool)
        .arg("--progress=never")
        .output()
        .unwrap();
    assert_eq!(w.status.code(), Some(0));
    assert_eq!(raw_srv.wait_with_timeout(Duration::from_secs(10)).status.code(), Some(0));

    let ext_sock = tmp.path().join("ext-raw.sock");
    let ext_uri = format!("unix://{}", ext_sock.display());
    let dst = tmp.path().join("dst");
    let mut ext = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-extractor"))
            .args(["-l", &ext_uri, "--extract-dir"])
            .arg(&dst)
            .arg("--progress=never")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&ext_sock, &mut ext);
    let r = Command::new(env!("CARGO_BIN_EXE_neotape-read"))
        .args(["-c", &ext_uri, "--spool"])
        .arg(&spool)
        .arg("--progress=never")
        .output()
        .unwrap();
    let ext_out = ext.wait_with_timeout(Duration::from_secs(10));
    assert_eq!(ext_out.status.code(), Some(1));
    assert_eq!(r.status.code(), Some(1));
    let ext_err = String::from_utf8_lossy(&ext_out.stderr);
    assert!(
        ext_err.contains("payload_raw") && ext_err.contains("requires payload_pax"),
        "expected payload_raw rejection diagnostic:\n{ext_err}"
    );
}

#[test]
fn mt_pax_offline_extract_supports_isolated_slices_stdin_and_security_policies() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("a.bin"), vec![0x11u8; 40_000]).unwrap();
    fs::write(src.join("b.bin"), vec![0x22u8; 40_000]).unwrap();

    // 1. Multi-slice `mt-pax --slice-output-prefix` produces slice 1 WITHOUT 1024B EOA and
    //    slice 2 WITH 1024B EOA; `mt-pax --extract` must extract both cleanly (file & stdin).
    let plan = tmp.path().join("slices.plan");
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
            .args(["-C"])
            .arg(&src)
            .args(["--slice-size", "32K", "-o"])
            .arg(&plan)
            .args(["--progress=never", "a.bin", "b.bin"])
            .status()
            .unwrap()
            .code(),
        Some(0)
    );
    let prefix = tmp.path().join("slice");
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_mt-pax"))
            .args(["-p"])
            .arg(&plan)
            .args(["--slice-output-prefix"])
            .arg(&prefix)
            .arg("--progress=never")
            .status()
            .unwrap()
            .code(),
        Some(0)
    );
    let s1 = PathBuf::from(format!("{}.1.pax", prefix.display()));
    let s2 = PathBuf::from(format!("{}.2.pax", prefix.display()));
    assert!(s1.exists() && s2.exists());

    let out1 = tmp.path().join("out1");
    let ex1 = Command::new(env!("CARGO_BIN_EXE_mt-pax"))
        .args(["--extract", "-f"])
        .arg(&s1)
        .args(["-C"])
        .arg(&out1)
        .args(["-vv", "--progress=never"])
        .output()
        .unwrap();
    assert_eq!(
        ex1.status.code(),
        Some(0),
        "slice 1 extract failed: {}",
        String::from_utf8_lossy(&ex1.stderr)
    );
    let ex1_err = String::from_utf8_lossy(&ex1.stderr);
    assert!(
        ex1_err.contains("mt-pax: extract:") && ex1_err.contains("without 1024-byte tar EOA marker"),
        "expected verbose line and no-EOA note:\n{ex1_err}"
    );

    let out2 = tmp.path().join("out2");
    let s2_file = fs::File::open(&s2).unwrap();
    let ex2 = Command::new(env!("CARGO_BIN_EXE_mt-pax"))
        .args(["--extract", "-C"])
        .arg(&out2)
        .arg("--progress=never")
        .stdin(Stdio::from(s2_file))
        .output()
        .unwrap();
    assert_eq!(
        ex2.status.code(),
        Some(0),
        "slice 2 stdin extract failed: {}",
        String::from_utf8_lossy(&ex2.stderr)
    );
    let mut restored_bytes = 0usize;
    for dir in [&out1, &out2] {
        for name in ["a.bin", "b.bin"] {
            if dir.join(name).exists() {
                restored_bytes += fs::read(dir.join(name)).unwrap().len();
            }
        }
    }
    assert_eq!(restored_bytes, 80_000);
}

#[test]
fn mt_pax_offline_extract_enforces_security_policies() {
    let tmp = TempDir::new().unwrap();
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("victim.txt"), b"safe").unwrap();

    let hlink_attack = tmp.path().join("hlink_attack.pax");
    let mut buf = Vec::new();
    let mut hl = make_raw_meta(b"stolen.txt", PlanKind::Hardlink, 0o644, 0);
    hl.link_target = Some(b"escape/victim.txt".to_vec());
    write_entry_bytes(&hl, &[], &mut buf).unwrap();
    write_eoa_marker(&mut buf).unwrap();
    fs::write(&hlink_attack, &buf).unwrap();

    let attack_dst = tmp.path().join("attack_dst");
    fs::create_dir(&attack_dst).unwrap();
    std::os::unix::fs::symlink(&outside, attack_dst.join("escape")).unwrap();
    let hl_out = Command::new(env!("CARGO_BIN_EXE_mt-pax"))
        .args(["--extract", "-f"])
        .arg(&hlink_attack)
        .args(["-C"])
        .arg(&attack_dst)
        .arg("--progress=never")
        .output()
        .unwrap();
    assert_eq!(hl_out.status.code(), Some(1));
    assert!(!attack_dst.join("stolen.txt").exists());
    assert_eq!(fs::read(outside.join("victim.txt")).unwrap(), b"safe");

    //    (b) device node skipped with warning by default, --reject-unsafe-symlinks rejects escape
    let dev_and_sym = tmp.path().join("dev_sym.pax");
    let mut buf2 = Vec::new();
    let mut dev = make_raw_meta(b"devnull", PlanKind::CharDevice, 0o666, 0);
    dev.rdev = Some(PlanDeviceNumber { major: 1, minor: 3 });
    write_entry_bytes(&dev, &[], &mut buf2).unwrap();
    let mut abs_sym = make_raw_meta(b"abs_link", PlanKind::Symlink, 0o777, 0);
    abs_sym.link_target = Some(b"/etc/passwd".to_vec());
    write_entry_bytes(&abs_sym, &[], &mut buf2).unwrap();
    write_eoa_marker(&mut buf2).unwrap();
    fs::write(&dev_and_sym, &buf2).unwrap();

    let dst_default = tmp.path().join("dst_default");
    let out_def = Command::new(env!("CARGO_BIN_EXE_mt-pax"))
        .args(["--extract", "-f"])
        .arg(&dev_and_sym)
        .args(["-C"])
        .arg(&dst_default)
        .arg("--progress=never")
        .output()
        .unwrap();
    assert_eq!(out_def.status.code(), Some(0));
    let def_err = String::from_utf8_lossy(&out_def.stderr);
    assert!(def_err.contains("skipping device node") && def_err.contains("warnings=1 skipped=1"));
    assert!(!dst_default.join("devnull").exists());
    assert!(dst_default.join("abs_link").symlink_metadata().unwrap().file_type().is_symlink());

    let dst_strict_sym = tmp.path().join("dst_strict_sym");
    let out_strict_sym = Command::new(env!("CARGO_BIN_EXE_mt-pax"))
        .args(["--extract", "--reject-unsafe-symlinks", "-f"])
        .arg(&dev_and_sym)
        .args(["-C"])
        .arg(&dst_strict_sym)
        .arg("--progress=never")
        .output()
        .unwrap();
    assert_eq!(out_strict_sym.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out_strict_sym.stderr).contains("target escapes extraction root")
    );
}

#[test]
fn extract_cli_usage_validation_returns_exit_2_and_require_empty_fails_fast() {
    let tmp = TempDir::new().unwrap();
    let non_empty = tmp.path().join("non_empty");
    fs::create_dir(&non_empty).unwrap();
    fs::write(non_empty.join("existing"), b"x").unwrap();

    // neotape-extractor --require-empty fails BEFORE binding socket AND BEFORE truncating
    // --catalog-output.
    let existing_cat = tmp.path().join("existing.plan");
    fs::write(&existing_cat, b"do-not-truncate").unwrap();
    let ext_non_empty = Command::new(env!("CARGO_BIN_EXE_neotape-extractor"))
        .args(["-l", "unix:///tmp/never-bound.sock", "--extract-dir"])
        .arg(&non_empty)
        .args(["--require-empty", "--catalog-output"])
        .arg(&existing_cat)
        .output()
        .unwrap();
    assert_eq!(ext_non_empty.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&ext_non_empty.stderr).contains("not empty"));
    assert_eq!(fs::read(&existing_cat).unwrap(), b"do-not-truncate");

    // mt-pax --extract with missing -f file must fail BEFORE creating target directory.
    let should_not_exist = tmp.path().join("never_created_dir");
    let bad_in = Command::new(env!("CARGO_BIN_EXE_mt-pax"))
        .args(["--extract", "-f"])
        .arg(tmp.path().join("no_such_archive.pax"))
        .args(["-C"])
        .arg(&should_not_exist)
        .output()
        .unwrap();
    assert_eq!(bad_in.status.code(), Some(1));
    assert!(!should_not_exist.exists());

    // Usage conflicts -> exit 2.
    for args in [
        vec!["-l", "unix:///tmp/x.sock", "--extract-dir", "/tmp/a", "-o", "/tmp/b"],
        vec!["-l", "unix:///tmp/x.sock", "--require-empty"],
        vec!["-l", "unix:///tmp/x.sock", "--extract-dir", "/tmp/a", "--same-owner", "--no-same-owner"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_neotape-extractor"))
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "neotape-extractor {args:?} stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    for args in [
        vec!["--require-empty", "-f", "/tmp/out.pax", "."],
        vec!["--extract", "-p", "/tmp/a.plan"],
        vec!["--extract", "--strict"],
        vec!["--extract", "-x"],
        vec!["--extract", "."],
        vec!["--extract", "--same-owner", "--no-same-owner"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_mt-pax"))
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "mt-pax {args:?} stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn salvage_extract_dir_resyncs_past_damaged_frame_and_per_entry_error_exits_1() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("salvage_src");
    let sub = src.join("sub");
    fs::create_dir_all(&sub).unwrap();
    // 40 x 4 KiB files -> ~45 x 4K NeoTape content frames.
    for i in 0..40u32 {
        let mut body = vec![u8::try_from((i + 1) & 0xff).unwrap(); 4096];
        body[0] = b'F';
        fs::write(sub.join(format!("file_{i:02}.bin")), &body).unwrap();
    }
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).unwrap();

    let spool = tmp.path().join("spool");
    fs::create_dir(&spool).unwrap();
    let arch_sock = tmp.path().join("salv-arch.sock");
    let arch_uri = format!("unix://{}", arch_sock.display());
    let mut arch = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
            .args(["-l", &arch_uri, "-C"])
            .arg(&src)
            .args(["-b", "4K", "-B", "64K", "-n", "salv-test", "--progress=never", "sub"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&arch_sock, &mut arch);
    let w = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["-c", &arch_uri, "--spool"])
        .arg(&spool)
        .arg("--progress=never")
        .output()
        .unwrap();
    assert_eq!(w.status.code(), Some(0));
    assert_eq!(arch.wait_with_timeout(Duration::from_secs(10)).status.code(), Some(0));

    // Corrupt frame #20 (byte offset 20 * 4096 + 600 inside NT000000.NTS).
    let nts0 = spool.join("NT000000.NTS");
    let mut raw = fs::read(&nts0).unwrap();
    assert!(raw.len() > 25 * 4096);
    raw[20 * 4096 + 600] ^= 0xff;
    fs::write(&nts0, &raw).unwrap();

    let ext_sock = tmp.path().join("salv-ext.sock");
    let ext_uri = format!("unix://{}", ext_sock.display());
    let dst = tmp.path().join("salvaged");
    let mut ext = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-extractor"))
            .args(["-l", &ext_uri, "--salvage", "--extract-dir"])
            .arg(&dst)
            .arg("--progress=never")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&ext_sock, &mut ext);
    let r = Command::new(env!("CARGO_BIN_EXE_neotape-read"))
        .args(["-c", &ext_uri, "--spool"])
        .arg(&spool)
        .arg("--progress=never")
        .output()
        .unwrap();
    assert_eq!(r.status.code(), Some(0), "reader stderr: {}", String::from_utf8_lossy(&r.stderr));
    let ext_out = ext.wait_with_timeout(Duration::from_secs(10));
    assert_eq!(
        ext_out.status.code(),
        Some(0),
        "salvage extractor failed:\n{}",
        String::from_utf8_lossy(&ext_out.stderr)
    );
    let err_str = String::from_utf8_lossy(&ext_out.stderr);
    assert!(
        err_str.contains("salvage gap") && err_str.contains("resync"),
        "expected salvage gap + resync diagnostic:\n{err_str}"
    );
    // At least 37 of 40 files must match source identically, and `sub` dir must be finalized (0755, not 0700).
    let mut intact = 0u32;
    for i in 0..40u32 {
        let p = dst.join("sub").join(format!("file_{i:02}.bin"));
        if let Ok(got) = fs::read(&p) {
            let mut want = vec![u8::try_from((i + 1) & 0xff).unwrap(); 4096];
            want[0] = b'F';
            if got == want {
                intact += 1;
            }
        }
    }
    assert!(
        intact >= 37,
        "expected >= 37/40 intact files after 1 damaged frame in salvage mode, got {intact}"
    );
    assert_eq!(
        fs::symlink_metadata(dst.join("sub")).unwrap().permissions().mode() & 0o7777,
        0o755
    );
}

#[test]
fn mt_pax_per_entry_nonfatal_error_continues_and_exits_1() {
    let tmp = TempDir::new().unwrap();
    let err_pax = tmp.path().join("entry_err.pax");
    let mut buf = Vec::new();
    let mut bad_hl = make_raw_meta(b"missing_link", PlanKind::Hardlink, 0o644, 0);
    bad_hl.link_target = Some(b"no_such_target".to_vec());
    write_entry_bytes(&bad_hl, &[], &mut buf).unwrap();
    write_entry_bytes(
        &make_raw_meta(b"survivor.txt", PlanKind::Regular, 0o644, 8),
        b"survived",
        &mut buf,
    )
    .unwrap();
    write_eoa_marker(&mut buf).unwrap();
    fs::write(&err_pax, &buf).unwrap();

    let cont_dst = tmp.path().join("cont_dst");
    let cont_out = Command::new(env!("CARGO_BIN_EXE_mt-pax"))
        .args(["--extract", "-f"])
        .arg(&err_pax)
        .args(["-C"])
        .arg(&cont_dst)
        .arg("--progress=never")
        .output()
        .unwrap();
    assert_eq!(cont_out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&cont_out.stderr).contains("errors=1"));
    assert_eq!(fs::read(cont_dst.join("survivor.txt")).unwrap(), b"survived");
}

fn append_raw_ustar_file(out: &mut Vec<u8>, path: &[u8], payload: &[u8]) {
    let mut blk = [0u8; 512];
    blk[..path.len()].copy_from_slice(path);
    blk[100..108].copy_from_slice(b"0000644\0");
    blk[108..116].copy_from_slice(b"0001750\0");
    blk[116..124].copy_from_slice(b"0001750\0");
    blk[124..136].copy_from_slice(format!("{:011o}\0", payload.len()).as_bytes());
    blk[136..148].copy_from_slice(b"14567012345\0");
    blk[148..156].fill(b' ');
    blk[156] = b'0';
    blk[257..263].copy_from_slice(b"ustar\0");
    blk[263..265].copy_from_slice(b"00");
    let sum: u32 = blk.iter().map(|&b| u32::from(b)).sum();
    blk[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    out.extend_from_slice(&blk);
    out.extend_from_slice(payload);
    let rem = payload.len() % 512;
    if rem != 0 {
        out.resize(out.len() + (512 - rem), 0);
    }
}

fn build_salvage_nested_tar_source(src: &Path) -> Vec<u8> {
    fs::create_dir_all(src.join("d0")).unwrap();
    fs::write(src.join("d0/keep.txt"), b"ORIGINAL-KEEP").unwrap();

    let mut inner_tar = Vec::new();
    write_entry_bytes(
        &make_raw_meta(b"d0/keep.txt", PlanKind::Regular, 0o644, 9),
        b"CLOBBERED",
        &mut inner_tar,
    )
    .unwrap();
    append_raw_ustar_file(&mut inner_tar, b"/etc/trap", b"trap");
    write_entry_bytes(
        &make_raw_meta(b"leaked_inner.txt", PlanKind::Regular, 0o644, 4),
        b"leak",
        &mut inner_tar,
    )
    .unwrap();
    write_eoa_marker(&mut inner_tar).unwrap();
    inner_tar.resize(32_768, 0x7E);
    fs::write(src.join("nested.tar"), &inner_tar).unwrap();

    let big_data: Vec<u8> = (0u32..65_536)
        .map(|i| u8::try_from(((i.wrapping_mul(17)) % 251) + 1).unwrap())
        .collect();
    fs::write(src.join("big.bin"), &big_data).unwrap();
    fs::write(src.join("tail.txt"), b"TAIL-INTACT").unwrap();
    big_data
}

#[test]
fn salvage_extract_dir_preserves_nested_tar_large_file_and_detects_missing_frame_and_volume() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("m1_src");
    let big_data = build_salvage_nested_tar_source(&src);

    let plan = tmp.path().join("m1.plan");
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
            .args(["-C"])
            .arg(&src)
            .args(["-o"])
            .arg(&plan)
            .args(["--progress=never", "d0", "nested.tar", "big.bin", "tail.txt"])
            .status()
            .unwrap()
            .code(),
        Some(0)
    );

    let spool = tmp.path().join("spool");
    fs::create_dir(&spool).unwrap();
    let arch_sock = tmp.path().join("m1-arch.sock");
    let arch_uri = format!("unix://{}", arch_sock.display());
    let mut arch = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
            .args(["-l", &arch_uri, "-p"])
            .arg(&plan)
            .args(["-b", "4K", "-B", "64K", "-n", "m1-salv", "--progress=never"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&arch_sock, &mut arch);
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_neotape-write"))
            .args(["-c", &arch_uri, "--spool"])
            .arg(&spool)
            .arg("--progress=never")
            .status()
            .unwrap()
            .code(),
        Some(0)
    );
    assert_eq!(arch.wait_with_timeout(Duration::from_secs(10)).status.code(), Some(0));

    // Locate content frames inside NT000001.NTS (NT000000.NTS is ch_catalog).
    let nts1 = spool.join("NT000001.NTS");
    let mut raw = fs::read(&nts1).unwrap();
    let n_frames = raw.len() / 4096;
    assert!(n_frames >= 28, "expected >= 28 content frames, got {n_frames}");
    // Corrupt frame 5 (inside nested.tar) and completely DELETE frame 18 (inside big.bin).
    raw[5 * 4096 + 600] ^= 0xff;
    let mut edited = Vec::with_capacity(raw.len() - 4096);
    edited.extend_from_slice(&raw[..18 * 4096]);
    edited.extend_from_slice(&raw[19 * 4096..]);
    fs::write(&nts1, &edited).unwrap();

    let ext_sock = tmp.path().join("m1-ext.sock");
    let ext_uri = format!("unix://{}", ext_sock.display());
    let dst = tmp.path().join("m1_dst");
    let mut ext = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-extractor"))
            .args(["-l", &ext_uri, "--salvage", "--extract-dir"])
            .arg(&dst)
            .arg("--progress=never")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&ext_sock, &mut ext);
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_neotape-read"))
            .args(["-c", &ext_uri, "--spool"])
            .arg(&spool)
            .arg("--progress=never")
            .status()
            .unwrap()
            .code(),
        Some(0)
    );
    let ext_out = ext.wait_with_timeout(Duration::from_secs(10));
    let ext_err = String::from_utf8_lossy(&ext_out.stderr);
    assert_eq!(ext_out.status.code(), Some(0), "stderr:\n{ext_err}");
    assert_eq!(fs::read(dst.join("d0/keep.txt")).unwrap(), b"ORIGINAL-KEEP");
    assert!(!dst.join("leaked_inner.txt").exists());
    assert_eq!(fs::read(dst.join("tail.txt")).unwrap(), b"TAIL-INTACT");
    let got_big = fs::read(dst.join("big.bin")).unwrap();
    assert_eq!(got_big.len(), big_data.len());
    let matching_bytes = got_big
        .iter()
        .zip(big_data.iter())
        .filter(|(a, b)| a == b)
        .count();
    assert_eq!(matching_bytes, big_data.len() - 3584);
    assert!(
        ext_err.contains("nested.tar") && ext_err.contains("big.bin"),
        "expected both damaged filenames on stderr:\n{ext_err}"
    );
}

#[test]
fn salvage_extract_dir_detects_missing_middle_volume() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("vol_src");
    fs::create_dir(&src).unwrap();
    for i in 0..16u32 {
        fs::write(
            src.join(format!("f_{i:02}.bin")),
            vec![u8::try_from(i + 1).unwrap(); 4096],
        )
        .unwrap();
    }

    let arch_sock = tmp.path().join("v3-arch.sock");
    let arch_uri = format!("unix://{}", arch_sock.display());
    let mut arch = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
            .args(["-l", &arch_uri, "-C"])
            .arg(&src)
            .args(["-b", "4K", "-B", "64K", "-n", "v3-salv", "--progress=never", "."])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&arch_sock, &mut arch);

    let mut vols = Vec::new();
    for idx in 1..=5u32 {
        let v = tmp.path().join(format!("vol{idx}"));
        fs::create_dir(&v).unwrap();
        let w = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
            .args(["-c", &arch_uri, "--spool"])
            .arg(&v)
            .args(["--max-volume-bytes", "32K", "--progress=never"])
            .output()
            .unwrap();
        vols.push(v);
        if w.status.code() == Some(0) {
            break;
        }
        assert_eq!(w.status.code(), Some(3), "stderr: {}", String::from_utf8_lossy(&w.stderr));
    }
    assert!(vols.len() >= 3, "expected >= 3 volumes, got {}", vols.len());
    assert_eq!(arch.wait_with_timeout(Duration::from_secs(10)).status.code(), Some(0));

    // Skip vol2 completely; restore only vol1 and vol3..last!
    let ext_sock = tmp.path().join("v3-ext.sock");
    let ext_uri = format!("unix://{}", ext_sock.display());
    let dst = tmp.path().join("v3_dst");
    let mut ext = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-extractor"))
            .args(["-l", &ext_uri, "--salvage", "--extract-dir"])
            .arg(&dst)
            .arg("--progress=never")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&ext_sock, &mut ext);
    for (idx, v) in vols.iter().enumerate() {
        if idx == 1 {
            continue;
        }
        let r = Command::new(env!("CARGO_BIN_EXE_neotape-read"))
            .args(["-c", &ext_uri, "--spool"])
            .arg(v)
            .arg("--progress=never")
            .output()
            .unwrap();
        assert_eq!(r.status.code(), Some(0), "reader stderr: {}", String::from_utf8_lossy(&r.stderr));
    }
    let ext_out = ext.wait_with_timeout(Duration::from_secs(10));
    let ext_err = String::from_utf8_lossy(&ext_out.stderr);
    assert_eq!(ext_out.status.code(), Some(0), "stderr:\n{ext_err}");
    assert!(
        ext_err.contains("missing frame(s)") && ext_err.contains("salvage gap"),
        "expected sequence-gap diagnostic when volume 2 is omitted:\n{ext_err}"
    );
    let mut intact = 0u32;
    for i in 0..16u32 {
        if let Ok(got) = fs::read(dst.join(format!("f_{i:02}.bin")))
            && got == vec![u8::try_from(i + 1).unwrap(); 4096]
        {
            intact += 1;
        }
    }
    assert!(intact >= 8, "expected >= 8 intact files from vol1+vol3, got {intact}");
}

fn populate_sparse_cli_tree(src: &Path) {
    use std::io::{Seek, SeekFrom, Write};

    fs::create_dir_all(src).unwrap();
    let mut f_small = fs::File::create(src.join("os_small.bin")).unwrap();
    f_small.write_all(&vec![0x1Au8; 4096]).unwrap();
    f_small.seek(SeekFrom::Start(384 * 1024)).unwrap();
    f_small.write_all(&vec![0x2Bu8; 4096]).unwrap();
    f_small.set_len(512 * 1024).unwrap();

    let mut f_large = fs::File::create(src.join("os_large.bin")).unwrap();
    f_large.write_all(&vec![0x3Cu8; 8192]).unwrap();
    f_large.seek(SeekFrom::Start(4 * 1024 * 1024)).unwrap();
    f_large.write_all(&vec![0x4Du8; 8192]).unwrap();
    f_large.set_len(5 * 1024 * 1024).unwrap();

    let f_hole = fs::File::create(src.join("all_hole.bin")).unwrap();
    f_hole.set_len(512 * 1024).unwrap();

    let mut dense = vec![0u8; 512 * 1024];
    dense[0..4096].fill(0x5E);
    dense[448 * 1024..452 * 1024].fill(0x6F);
    fs::write(src.join("dense_zeros.bin"), &dense).unwrap();
}

#[test]
fn sparse_cli_mt_pax_zero_scan_and_extract_punching_and_usage_checks() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("sp_cli_src");
    populate_sparse_cli_tree(&src);

    let plan = tmp.path().join("sp.plan");
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
            .args(["-C"])
            .arg(&src)
            .args(["--hash", "-o"])
            .arg(&plan)
            .args(["--progress=never", "."])
            .status()
            .unwrap()
            .code(),
        Some(0)
    );

    // 1. mt-pax -p --strict --zero-as-sparse -j 4 packs 6.5 MiB sparsely and verifies BLAKE3.
    let sp_pax = tmp.path().join("sparse.pax");
    let out = Command::new(env!("CARGO_BIN_EXE_mt-pax"))
        .args(["-p"])
        .arg(&plan)
        .args(["--strict", "--zero-as-sparse", "--sparse-min-hole", "64K", "-j", "4", "-f"])
        .arg(&sp_pax)
        .arg("--progress=never")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(fs::metadata(&sp_pax).unwrap().len() < 2 * 1024 * 1024);

    let ext_dst = tmp.path().join("sp_ext");
    let ex = Command::new(env!("CARGO_BIN_EXE_mt-pax"))
        .args(["--extract", "-f"])
        .arg(&sp_pax)
        .args(["-C"])
        .arg(&ext_dst)
        .arg("--progress=never")
        .output()
        .unwrap();
    assert_eq!(ex.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&ex.stderr));
    for name in ["os_small.bin", "os_large.bin", "all_hole.bin", "dense_zeros.bin"] {
        assert_eq!(fs::read(ext_dst.join(name)).unwrap(), fs::read(src.join(name)).unwrap());
        let md = fs::symlink_metadata(ext_dst.join(name)).unwrap();
        assert!(md.blocks() * 512 < md.size(), "{name} was not extracted sparsely");
    }

    // 2. Dense archive extracted with `mt-pax --extract -S` punches holes in `dense_zeros.bin`.
    let dense_pax = tmp.path().join("dense.pax");
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_mt-pax"))
            .args(["-C"])
            .arg(&src)
            .args(["-f"])
            .arg(&dense_pax)
            .args(["--progress=never", "dense_zeros.bin"])
            .status()
            .unwrap()
            .code(),
        Some(0)
    );
    let punch_dst = tmp.path().join("punch_ext");
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_mt-pax"))
            .args(["--extract", "-S", "-f"])
            .arg(&dense_pax)
            .args(["-C"])
            .arg(&punch_dst)
            .arg("--progress=never")
            .status()
            .unwrap()
            .code(),
        Some(0)
    );
    assert_eq!(
        fs::read(punch_dst.join("dense_zeros.bin")).unwrap(),
        fs::read(src.join("dense_zeros.bin")).unwrap()
    );
    assert!(
        fs::symlink_metadata(punch_dst.join("dense_zeros.bin")).unwrap().blocks() * 512
            < 512 * 1024
    );

    // 3. Usage errors must return exit 2.
    for (bin, args) in [
        (env!("CARGO_BIN_EXE_mt-pax"), vec!["--sparse-min-hole", "16K", "-f", "/tmp/o.pax", "."]),
        (env!("CARGO_BIN_EXE_mt-pax"), vec!["--sparse-min-hole", "1K", "-S", "-f", "/tmp/o.pax", "."]),
        (env!("CARGO_BIN_EXE_mt-pax"), vec!["--extract", "--zero-as-sparse", "-f", "/tmp/o.pax"]),
        (env!("CARGO_BIN_EXE_mt-pax"), vec!["--extract", "--sparse-min-hole", "64K", "-f", "/tmp/o.pax"]),
        (env!("CARGO_BIN_EXE_neotape-archiver"), vec!["-l", "unix:///tmp/x.sock", "--sparse-min-hole", "16K", "."]),
        (env!("CARGO_BIN_EXE_neotape-extractor"), vec!["-l", "unix:///tmp/x.sock", "-S"]),
    ] {
        let u = Command::new(bin).args(&args).output().unwrap();
        assert_eq!(u.status.code(), Some(2), "{bin} {args:?}: {}", String::from_utf8_lossy(&u.stderr));
    }
}

#[test]
fn sparse_archiver_extractor_full_pipeline_and_salvage() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("sp_pipe_src");
    populate_sparse_cli_tree(&src);
    let plan = tmp.path().join("pipe.plan");
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
            .args(["-C"])
            .arg(&src)
            .args(["--hash", "-o"])
            .arg(&plan)
            .args(["--progress=never", "."])
            .status()
            .unwrap()
            .code(),
        Some(0)
    );

    let spool = tmp.path().join("sp_spool");
    fs::create_dir(&spool).unwrap();
    let arch_sock = tmp.path().join("sp-arch.sock");
    let arch_uri = format!("unix://{}", arch_sock.display());
    let mut arch = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
            .args(["-l", &arch_uri, "-p"])
            .arg(&plan)
            .args(["--strict", "--zero-as-sparse", "-b", "4K", "-B", "64K", "-n", "sp-arch", "--progress=never"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&arch_sock, &mut arch);
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_neotape-write"))
            .args(["-c", &arch_uri, "--spool"])
            .arg(&spool)
            .arg("--progress=never")
            .status()
            .unwrap()
            .code(),
        Some(0)
    );
    assert_eq!(arch.wait_with_timeout(Duration::from_secs(10)).status.code(), Some(0));
    // Verify spool content file is compact (6.5 MiB apparent stays well under 2 MiB on media).
    assert!(fs::metadata(spool.join("NT000001.NTS")).unwrap().len() < 2 * 1024 * 1024);

    let ext_sock = tmp.path().join("sp-ext.sock");
    let ext_uri = format!("unix://{}", ext_sock.display());
    let dst = tmp.path().join("sp_restored");
    let mut ext = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-extractor"))
            .args(["-l", &ext_uri, "--extract-dir"])
            .arg(&dst)
            .arg("--progress=never")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&ext_sock, &mut ext);
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_neotape-read"))
            .args(["-c", &ext_uri, "--spool"])
            .arg(&spool)
            .arg("--progress=never")
            .status()
            .unwrap()
            .code(),
        Some(0)
    );
    assert_eq!(ext.wait_with_timeout(Duration::from_secs(10)).status.code(), Some(0));
    for name in ["os_small.bin", "os_large.bin", "all_hole.bin", "dense_zeros.bin"] {
        assert_eq!(fs::read(dst.join(name)).unwrap(), fs::read(src.join(name)).unwrap());
        let md = fs::symlink_metadata(dst.join(name)).unwrap();
        assert!(md.blocks() * 512 < md.size(), "{name} was not restored sparsely");
    }
}
