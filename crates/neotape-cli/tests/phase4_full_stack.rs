//! End-to-end integration tests for Phase 4 (`neotape-plan`, `mt-pax`, `neotape-archiver`)
//! exercising the full 11-binary Rust workspace, external `bsdtar` and GNU `tar` extraction,
//! standalone C99 `neotape_rescue`, and 1-based slice-1 / slice-2 resume recovery.

use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use neotape_core::resume::{encode_resume_header, encode_resume_point, read_resume_file};
use tempfile::TempDir;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("repo root")
        .to_path_buf()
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

    fn kill_and_wait(mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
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

fn wait_for_socket(path: &Path, child: &mut ChildGuard) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !path.exists() {
        if let Some(ref mut c) = child.0
            && let Ok(Some(status)) = c.try_wait()
        {
            panic!("server exited early ({status}) before binding {}", path.display());
        }
        assert!(Instant::now() < deadline, "socket timeout: {}", path.display());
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

fn build_c99_rescue(work: &Path) -> PathBuf {
    let bot_tar = work.join("bot.tar");
    let build = Command::new(repo_root().join("rescue/build_bundle.sh"))
        .arg(&bot_tar)
        .output()
        .expect("build_bundle.sh");
    assert_eq!(build.status.code(), Some(0));

    let extract_dir = work.join("rescue-src");
    fs::create_dir_all(&extract_dir).unwrap();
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
        .arg("-C")
        .arg(&bundle_dir)
        .output()
        .unwrap();
    assert_eq!(
        compile.status.code(),
        Some(0),
        "make rescue failed: {}",
        String::from_utf8_lossy(&compile.stderr)
    );
    bundle_dir.join("neotape_rescue")
}

fn restore_spools_via_rust(
    spools: &[&Path],
    out_pax: &Path,
    verify_key: Option<&Path>,
    require_signed: bool,
    catalog_out: Option<&Path>,
) -> Output {
    let tmp = TempDir::new().unwrap();
    let sock = tmp.path().join("ext.sock");
    let uri = format!("unix://{}", sock.display());

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_neotape-extractor"));
    cmd.args(["--listen", &uri, "-o"])
        .arg(out_pax)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(k) = verify_key {
        cmd.args(["--verify-key"]).arg(k);
    }
    if require_signed {
        cmd.arg("--require-signed");
    }
    if let Some(cat) = catalog_out {
        cmd.args(["--catalog-output"]).arg(cat);
    }
    let mut ext = ChildGuard::new(cmd.spawn().unwrap());
    wait_for_socket(&sock, &mut ext);

    for spool in spools {
        let r = Command::new(env!("CARGO_BIN_EXE_neotape-read"))
            .args(["--spool"])
            .arg(spool)
            .args(["--connect", &uri])
            .output()
            .unwrap();
        assert_eq!(
            r.status.code(),
            Some(0),
            "neotape-read failed on {}: {}",
            spool.display(),
            String::from_utf8_lossy(&r.stderr)
        );
    }
    ext.wait_with_timeout(Duration::from_secs(20))
}

struct RichTree {
    hard_bytes: Vec<u8>,
    big_bytes: Vec<u8>,
    utf8_name: &'static str,
    raw_name: OsString,
    newline_name: &'static str,
    _sock_guard: UnixListener,
}

fn create_rich_source_tree(root: &Path) -> RichTree {
    let src = root.join("src");
    let deep = src.join("sub/deep");
    fs::create_dir_all(&deep).unwrap();

    let hard_bytes = deterministic_bytes(6000, 0x1111);
    let hard_a = src.join("hard_a.bin");
    let hard_b = src.join("hard_b.bin");
    fs::write(&hard_a, &hard_bytes).unwrap();
    fs::set_permissions(&hard_a, fs::Permissions::from_mode(0o755)).unwrap();
    fs::hard_link(&hard_a, &hard_b).unwrap();

    let big_bytes = deterministic_bytes(22 * 1024, 0x2222);
    let big = deep.join("big.dat");
    fs::write(&big, &big_bytes).unwrap();
    fs::set_permissions(&big, fs::Permissions::from_mode(0o640)).unwrap();

    fs::write(src.join("empty.txt"), b"").unwrap();
    std::os::unix::fs::symlink("hard_a.bin", src.join("sym_rel")).unwrap();

    let utf8_name = "測試_檔案_日本語.txt";
    fs::write(src.join(utf8_name), b"utf8-ok").unwrap();

    let raw_name = OsString::from_vec(b"raw_\x82\xa0.bin".to_vec());
    fs::write(src.join(&raw_name), b"non-utf8-ok").unwrap();

    let newline_name = "line1\nline2.txt";
    fs::write(src.join(newline_name), b"newline-ok").unwrap();

    let sock_guard = UnixListener::bind(src.join("ignored.sock")).unwrap();

    RichTree {
        hard_bytes,
        big_bytes,
        utf8_name,
        raw_name,
        newline_name,
        _sock_guard: sock_guard,
    }
}

fn verify_extracted_rich_tree(dest: &Path, tree: &RichTree) {
    let base = dest.join("src");
    assert_eq!(fs::read(base.join("hard_a.bin")).unwrap(), tree.hard_bytes);
    assert_eq!(fs::read(base.join("hard_b.bin")).unwrap(), tree.hard_bytes);
    let ma = fs::symlink_metadata(base.join("hard_a.bin")).unwrap();
    let mb = fs::symlink_metadata(base.join("hard_b.bin")).unwrap();
    assert_eq!(ma.ino(), mb.ino(), "hardlinks must share an inode");
    assert_eq!(ma.mode() & 0o7777, 0o755);

    let big_path = base.join("sub/deep/big.dat");
    assert_eq!(fs::read(&big_path).unwrap(), tree.big_bytes);
    assert_eq!(fs::symlink_metadata(&big_path).unwrap().mode() & 0o7777, 0o640);

    assert_eq!(fs::read(base.join("empty.txt")).unwrap(), b"");
    assert_eq!(
        fs::read_link(base.join("sym_rel")).unwrap(),
        Path::new("hard_a.bin")
    );
    assert_eq!(fs::read(base.join(tree.utf8_name)).unwrap(), b"utf8-ok");
    assert_eq!(fs::read(base.join(&tree.raw_name)).unwrap(), b"non-utf8-ok");
    assert_eq!(
        fs::read(base.join(tree.newline_name)).unwrap(),
        b"newline-ok"
    );
    assert!(!base.join("ignored.sock").exists(), "Unix socket must be skipped");
}

fn verify_archived_restores_against_external_tars_and_c99(
    work: &Path,
    vol1: &Path,
    vol2: &Path,
    plan_path: &Path,
    combined_pax: &Path,
    tree: &RichTree,
) {
    // 1. neotape-catalog extracts exact Plan v1 bytes from signed multi-volume media.
    let cat_raw = Command::new(env!("CARGO_BIN_EXE_neotape-catalog"))
        .args(["--spool"])
        .arg(vol1)
        .args(["--spool"])
        .arg(vol2)
        .args(["--verify-key"])
        .arg(keys_dir().join("test_nopass.pub"))
        .args(["--require-signed", "--format", "raw"])
        .output()
        .unwrap();
    assert_eq!(
        cat_raw.status.code(),
        Some(0),
        "neotape-catalog failed: {}",
        String::from_utf8_lossy(&cat_raw.stderr)
    );
    assert_eq!(cat_raw.stdout, fs::read(plan_path).unwrap());

    // 2. Rust neotape-read + neotape-extractor reproduces BOTH plan catalog AND mt-pax bytes!
    let restored_pax = work.join("restored.pax");
    let restored_plan = work.join("restored.plan");
    let ext = restore_spools_via_rust(
        &[vol1, vol2],
        &restored_pax,
        Some(&keys_dir().join("test_nopass.pub")),
        true,
        Some(&restored_plan),
    );
    assert_eq!(
        ext.status.code(),
        Some(0),
        "extractor failed: {}",
        String::from_utf8_lossy(&ext.stderr)
    );
    assert_eq!(fs::read(&restored_plan).unwrap(), fs::read(plan_path).unwrap());
    assert_eq!(
        fs::read(&restored_pax).unwrap(),
        fs::read(combined_pax).unwrap(),
        "neotape-archiver ch_content must match mt-pax output bit-for-bit"
    );

    // 3. C99 neotape_rescue reproduces exact mt-pax bytes too!
    let rescue_bin = build_c99_rescue(work);
    let c99_pax = work.join("c99.pax");
    let c99 = Command::new(&rescue_bin)
        .args(["--spool"])
        .arg(vol1)
        .args(["--spool"])
        .arg(vol2)
        .args(["-o"])
        .arg(&c99_pax)
        .output()
        .unwrap();
    assert_eq!(
        c99.status.code(),
        Some(0),
        "c99 rescue failed: {}",
        String::from_utf8_lossy(&c99.stderr)
    );
    assert_eq!(fs::read(&c99_pax).unwrap(), fs::read(combined_pax).unwrap());

    // 4. Both bsdtar (under LC_ALL=C.UTF-8) and GNU tar extract the tree faithfully!
    let bsd_dir = work.join("unpack-bsdtar");
    fs::create_dir_all(&bsd_dir).unwrap();
    let bsd = Command::new("bsdtar")
        .env("LC_ALL", "C.UTF-8")
        .args(["-xpf"])
        .arg(&restored_pax)
        .args(["-C"])
        .arg(&bsd_dir)
        .output()
        .unwrap();
    assert!(
        bsd.status.success(),
        "bsdtar failed: {}",
        String::from_utf8_lossy(&bsd.stderr)
    );
    verify_extracted_rich_tree(&bsd_dir, tree);

    let gnu_dir = work.join("unpack-gnutar");
    fs::create_dir_all(&gnu_dir).unwrap();
    let gnu = Command::new("tar")
        .env("LC_ALL", "C.UTF-8")
        .args(["-xpf"])
        .arg(&c99_pax)
        .args(["-C"])
        .arg(&gnu_dir)
        .output()
        .unwrap();
    assert!(
        gnu.status.success(),
        "GNU tar failed: {}",
        String::from_utf8_lossy(&gnu.stderr)
    );
    verify_extracted_rich_tree(&gnu_dir, tree);
}

fn run_signed_two_volume_archive(
    work: &Path,
    plan_path: &Path,
    vol1: &Path,
    vol2: &Path,
) {
    let sock = work.join("archiver.sock");
    let uri = format!("unix://{}", sock.display());
    let mut archiver = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
            .args([
                "--listen",
                &uri,
                "--plan",
                plan_path.to_str().unwrap(),
                "-b",
                "16K",
                "-j",
                "4",
                "--buffer-waterline",
                "50",
                "--catalog",
                "leading",
                "--sign-key",
            ])
            .arg(keys_dir().join("test_nopass.sec"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&sock, &mut archiver);

    let w1 = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["--connect", &uri, "--spool"])
        .arg(vol1)
        .args(["--verify-key"])
        .arg(keys_dir().join("test_nopass.pub"))
        .args(["--max-volume-bytes", "32K"])
        .output()
        .unwrap();
    assert_eq!(w1.status.code(), Some(3));

    let w2 = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["--connect", &uri, "--spool"])
        .arg(vol2)
        .args(["--verify-key"])
        .arg(keys_dir().join("test_nopass.pub"))
        .output()
        .unwrap();
    assert_eq!(w2.status.code(), Some(0));

    let arch_out = archiver.wait_with_timeout(Duration::from_secs(20));
    assert_eq!(arch_out.status.code(), Some(0));
}

#[test]
fn plan_archiver_multi_volume_signed_catalog_restore_bsdtar_gnutar_and_c99_rescue() {
    let tmp = TempDir::new().unwrap();
    let tree = create_rich_source_tree(tmp.path());

    // 1. neotape-plan with 1-based multi-slice packing + --hash + -j 4.
    let plan_path = tmp.path().join("rich.plan");
    let plan_out = Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
        .args([
            "-C",
            tmp.path().to_str().unwrap(),
            "-n",
            "phase4-e2e",
            "--created-utc",
            "2026-12-27T08:00:00Z",
            "--slice-size",
            "10K",
            "--hash",
            "-j",
            "4",
            "-o",
            plan_path.to_str().unwrap(),
            "src",
        ])
        .output()
        .unwrap();
    assert_eq!(
        plan_out.status.code(),
        Some(0),
        "neotape-plan failed: {}",
        String::from_utf8_lossy(&plan_out.stderr)
    );
    assert!(String::from_utf8_lossy(&plan_out.stderr).contains("Unix socket"));

    // 2. mt-pax per-slice output vs combined single-file output must concatenate identically!
    let slice_prefix = tmp.path().join("slice_out");
    let mt_slices = Command::new(env!("CARGO_BIN_EXE_mt-pax"))
        .args(["--plan"])
        .arg(&plan_path)
        .args(["-j", "4", "--slice-output-prefix"])
        .arg(&slice_prefix)
        .output()
        .unwrap();
    assert_eq!(
        mt_slices.status.code(),
        Some(0),
        "mt-pax slices failed: {}",
        String::from_utf8_lossy(&mt_slices.stderr)
    );

    let combined_pax = tmp.path().join("combined.pax");
    let mt_single = Command::new(env!("CARGO_BIN_EXE_mt-pax"))
        .args(["--plan"])
        .arg(&plan_path)
        .args(["-j", "4", "--buffer-waterline", "50", "-f"])
        .arg(&combined_pax)
        .output()
        .unwrap();
    assert_eq!(mt_single.status.code(), Some(0));

    let s1 = fs::read(format!("{}.1.pax", slice_prefix.display())).unwrap();
    let s2 = fs::read(format!("{}.2.pax", slice_prefix.display())).unwrap();
    assert_eq!([s1, s2].concat(), fs::read(&combined_pax).unwrap());

    // 3. Conflicting CLI identity overrides against Plan v1 header must be rejected (exit 2).
    let conflict = Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
        .args([
            "--listen",
            "unix:///tmp/unused-conflict.sock",
            "--plan",
            plan_path.to_str().unwrap(),
            "--archive-name",
            "wrong-name",
        ])
        .output()
        .unwrap();
    assert_eq!(conflict.status.code(), Some(2));

    let vol1 = tmp.path().join("vol1");
    let vol2 = tmp.path().join("vol2");
    run_signed_two_volume_archive(tmp.path(), &plan_path, &vol1, &vol2);
    verify_archived_restores_against_external_tars_and_c99(
        tmp.path(),
        &vol1,
        &vol2,
        &plan_path,
        &combined_pax,
        &tree,
    );
}

fn create_three_slice_plan(work: &Path) -> (PathBuf, Vec<u8>) {
    let src = work.join("tree");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("s1.bin"), deterministic_bytes(10 * 1024, 0x301)).unwrap();
    fs::write(src.join("s2.bin"), deterministic_bytes(10 * 1024, 0x302)).unwrap();
    fs::write(src.join("s3.bin"), deterministic_bytes(10 * 1024, 0x303)).unwrap();

    let plan_path = work.join("three.plan");
    let p = Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
        .args([
            "-C",
            work.to_str().unwrap(),
            "-n",
            "resume-e2e",
            "--created-utc",
            "none",
            "--slice-size",
            "8K",
            "--hash",
            "-o",
            plan_path.to_str().unwrap(),
            "tree",
        ])
        .output()
        .unwrap();
    assert_eq!(p.status.code(), Some(0));

    let ref_pax = work.join("ref.pax");
    let m = Command::new(env!("CARGO_BIN_EXE_mt-pax"))
        .args(["--plan"])
        .arg(&plan_path)
        .args(["-f"])
        .arg(&ref_pax)
        .output()
        .unwrap();
    assert_eq!(m.status.code(), Some(0));
    (plan_path, fs::read(&ref_pax).unwrap())
}

fn verify_complete_spool_and_scan(
    work: &Path,
    spool: &Path,
    expected_pax: &[u8],
    rescue_bin: &Path,
) {
    let insp = Command::new(env!("CARGO_BIN_EXE_neotape-inspect"))
        .args(["--spool"])
        .arg(spool)
        .output()
        .unwrap();
    assert_eq!(
        insp.status.code(),
        Some(0),
        "inspect failed:\n{}\n{}",
        String::from_utf8_lossy(&insp.stdout),
        String::from_utf8_lossy(&insp.stderr)
    );
    assert!(String::from_utf8_lossy(&insp.stdout).contains("Compliance: PASS"));

    let out_pax = work.join("verified.pax");
    let ext = restore_spools_via_rust(&[spool], &out_pax, None, false, None);
    assert_eq!(ext.status.code(), Some(0));
    assert_eq!(fs::read(&out_pax).unwrap(), expected_pax);

    let c99_out = Command::new(rescue_bin)
        .args(["--spool"])
        .arg(spool)
        .output()
        .unwrap();
    assert_eq!(c99_out.status.code(), Some(0));
    assert_eq!(c99_out.stdout, expected_pax);
}

fn resume_archiver_into_spool(sock: &Path, plan_path: &Path, resume_path: &Path, spool: &Path) {
    let uri = format!("unix://{}", sock.display());
    let mut arch = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
            .args([
                "--listen",
                &uri,
                "--plan",
                plan_path.to_str().unwrap(),
                "--resume-file",
                resume_path.to_str().unwrap(),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(sock, &mut arch);

    let w = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["--connect", &uri, "--spool"])
        .arg(spool)
        .arg("--resume")
        .output()
        .unwrap();
    assert_eq!(
        w.status.code(),
        Some(0),
        "resume write failed: {}",
        String::from_utf8_lossy(&w.stderr)
    );
    assert_eq!(arch.wait_with_timeout(Duration::from_secs(15)).status.code(), Some(0));
}

#[test]
fn archiver_plan_resume_from_slice1_and_slice2_and_scan_rebuild() {
    let tmp = TempDir::new().unwrap();
    let (plan_path, expected_pax) = create_three_slice_plan(tmp.path());
    let rescue_bin = build_c99_rescue(tmp.path());

    // First run: stop cleanly after catalog (NT000000) + slice 1 (NT000001) + partial slice 2 (NT000002).
    let sock1 = tmp.path().join("arch1.sock");
    let uri1 = format!("unix://{}", sock1.display());
    let resume_path = tmp.path().join("arch.resume");
    let mut a1 = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
            .args([
                "--listen",
                &uri1,
                "--plan",
                plan_path.to_str().unwrap(),
                "-b",
                "8K",
                "--resume-file",
                resume_path.to_str().unwrap(),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&sock1, &mut a1);

    let spool = tmp.path().join("spool-main");
    let w1 = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["--connect", &uri1, "--spool"])
        .arg(&spool)
        .args(["--max-volume-bytes", "32K"])
        .output()
        .unwrap();
    assert_eq!(w1.status.code(), Some(3));
    a1.kill_and_wait();

    let mid_state = read_resume_file(&resume_path).unwrap();
    assert_eq!(mid_state.points.len(), 2);
    assert_eq!(mid_state.points[0].slice, 1);
    assert_eq!(mid_state.points[1].slice, 2);
    assert!(mid_state.archive_end.is_none());

    // Save a slice-1-only resume snapshot (catalog NT000000.NTS + /slice/1 checkpoint) for Test 2!
    let spool_s1 = tmp.path().join("spool-s1");
    fs::create_dir_all(&spool_s1).unwrap();
    fs::copy(spool.join("NT000000.NTS"), spool_s1.join("NT000000.NTS")).unwrap();
    let resume_s1 = tmp.path().join("s1.resume");
    let mut s1_bytes = encode_resume_header(&mid_state.header).unwrap();
    s1_bytes.extend_from_slice(&encode_resume_point(&mid_state.points[0]));
    fs::write(&resume_s1, s1_bytes).unwrap();

    // Remove partial interrupted Slice 2 file (NT000002.NTS) and verify bad --block-size rejected.
    fs::remove_file(spool.join("NT000002.NTS")).unwrap();
    let bad_bs = Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
        .args([
            "--listen",
            "unix:///tmp/unused-bs.sock",
            "--plan",
            plan_path.to_str().unwrap(),
            "-b",
            "16K",
            "--resume-file",
            resume_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(bad_bs.status.code(), Some(1));

    // Test 1: Resume from Slice 2 to completion.
    resume_archiver_into_spool(&tmp.path().join("arch2.sock"), &plan_path, &resume_path, &spool);
    let done_state = read_resume_file(&resume_path).unwrap();
    assert!(done_state.archive_end.is_some());
    assert_eq!(done_state.points.len(), 3);

    // Completed resume file cannot be reused.
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
            .args([
                "--listen",
                "unix:///tmp/unused-reuse.sock",
                "--plan",
                plan_path.to_str().unwrap(),
                "--resume-file",
                resume_path.to_str().unwrap(),
            ])
            .output()
            .unwrap()
            .status
            .code(),
        Some(1)
    );
    verify_complete_spool_and_scan(tmp.path(), &spool, &expected_pax, &rescue_bin);

    // neotape-scan --resume-output rebuilds matching 1-based resume checkpoints from media!
    let rebuilt = tmp.path().join("rebuilt.resume");
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_neotape-scan"))
            .args(["--spool"])
            .arg(&spool)
            .args(["--resume-output"])
            .arg(&rebuilt)
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );
    let rebuilt_state = read_resume_file(&rebuilt).unwrap();
    assert_eq!(rebuilt_state.points, done_state.points);
    assert_eq!(rebuilt_state.archive_end, done_state.archive_end);

    // Test 2: Resume directly from Slice 1 (without rewriting leading ch_catalog)!
    resume_archiver_into_spool(&tmp.path().join("arch3.sock"), &plan_path, &resume_s1, &spool_s1);
    verify_complete_spool_and_scan(tmp.path(), &spool_s1, &expected_pax, &rescue_bin);
}

#[test]
fn archiver_unplanned_catalog_none_and_discrepancy_modes() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("files");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("one.txt"), b"0123456789abcdef").unwrap();

    // 1. Unplanned archiver -> write -> inspect -> restore -> bsdtar.
    let sock_u = tmp.path().join("unplanned.sock");
    let uri_u = format!("unix://{}", sock_u.display());
    let mut au = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
            .args([
                "--listen",
                &uri_u,
                "-C",
                tmp.path().to_str().unwrap(),
                "-b",
                "8K",
                "-n",
                "unplanned",
                "files",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&sock_u, &mut au);

    let spool_u = tmp.path().join("spool-unplanned");
    let wu = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["--connect", &uri_u, "--spool"])
        .arg(&spool_u)
        .output()
        .unwrap();
    assert_eq!(wu.status.code(), Some(0));
    assert_eq!(au.wait_with_timeout(Duration::from_secs(15)).status.code(), Some(0));

    // Unplanned archive has no catalog.
    let no_cat = Command::new(env!("CARGO_BIN_EXE_neotape-catalog"))
        .args(["--spool"])
        .arg(&spool_u)
        .output()
        .unwrap();
    assert_eq!(no_cat.status.code(), Some(1));

    // 2. Planned with --catalog none also omits leading ch_catalog while restoring cleanly.
    let plan_path = tmp.path().join("disc.plan");
    let p = Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
        .args([
            "-C",
            tmp.path().to_str().unwrap(),
            "--hash",
            "-o",
            plan_path.to_str().unwrap(),
            "files",
        ])
        .output()
        .unwrap();
    assert_eq!(p.status.code(), Some(0));

    let sock_nc = tmp.path().join("nocat.sock");
    let uri_nc = format!("unix://{}", sock_nc.display());
    let mut anc = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
            .args([
                "--listen",
                &uri_nc,
                "--plan",
                plan_path.to_str().unwrap(),
                "-b",
                "8K",
                "--catalog",
                "none",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&sock_nc, &mut anc);
    let spool_nc = tmp.path().join("spool-nocat");
    let wnc = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["--connect", &uri_nc, "--spool"])
        .arg(&spool_nc)
        .output()
        .unwrap();
    assert_eq!(wnc.status.code(), Some(0));
    assert_eq!(anc.wait_with_timeout(Duration::from_secs(15)).status.code(), Some(0));
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_neotape-catalog"))
            .args(["--spool"])
            .arg(&spool_nc)
            .output()
            .unwrap()
            .status
            .code(),
        Some(1)
    );

    verify_discrepancy_modes(tmp.path(), &src, &plan_path);
}

fn verify_discrepancy_modes(work: &Path, src: &Path, plan_path: &Path) {
    // Shrink file (16B -> 6B): warning mode zero-pads to 16B, --strict aborts.
    fs::write(src.join("one.txt"), b"shrunk").unwrap();
    let warn_pax = work.join("warn.pax");
    let mw = Command::new(env!("CARGO_BIN_EXE_mt-pax"))
        .args(["--plan"])
        .arg(plan_path)
        .args(["-f"])
        .arg(&warn_pax)
        .output()
        .unwrap();
    assert_eq!(mw.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&mw.stderr).contains("shrank"));

    let unpack_warn = work.join("unpack-warn");
    fs::create_dir_all(&unpack_warn).unwrap();
    let u = Command::new("bsdtar")
        .env("LC_ALL", "C.UTF-8")
        .args(["-xpf"])
        .arg(&warn_pax)
        .args(["-C"])
        .arg(&unpack_warn)
        .output()
        .unwrap();
    assert!(u.status.success());
    assert_eq!(
        fs::read(unpack_warn.join("files/one.txt")).unwrap(),
        b"shrunk\0\0\0\0\0\0\0\0\0\0"
    );
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_mt-pax"))
            .args(["--plan"])
            .arg(plan_path)
            .args(["--strict", "-f"])
            .arg(work.join("strict.pax"))
            .output()
            .unwrap()
            .status
            .code(),
        Some(1)
    );

    // Grow file (16B -> 24B): warning mode truncates to 16B; --strict aborts.
    fs::write(src.join("one.txt"), b"0123456789abcdefEXTRA123").unwrap();
    let mg = Command::new(env!("CARGO_BIN_EXE_mt-pax"))
        .args(["--plan"])
        .arg(plan_path)
        .args(["-f"])
        .arg(work.join("grow.pax"))
        .output()
        .unwrap();
    assert_eq!(mg.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&mg.stderr).contains("grew"));
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_mt-pax"))
            .args(["--plan"])
            .arg(plan_path)
            .args(["--strict", "-f"])
            .arg(work.join("strict2.pax"))
            .output()
            .unwrap()
            .status
            .code(),
        Some(1)
    );

    // Same size (16B) with altered content triggers BLAKE3 mismatch: warning vs --strict.
    fs::write(src.join("one.txt"), b"fedcba9876543210").unwrap();
    let hash_warn = Command::new(env!("CARGO_BIN_EXE_mt-pax"))
        .args(["--plan"])
        .arg(plan_path)
        .args(["-f"])
        .arg(work.join("hash_warn.pax"))
        .output()
        .unwrap();
    assert_eq!(hash_warn.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&hash_warn.stderr).contains("BLAKE3 mismatch"));
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_mt-pax"))
            .args(["--plan"])
            .arg(plan_path)
            .args(["--strict", "-f"])
            .arg(work.join("hash_strict.pax"))
            .output()
            .unwrap()
            .status
            .code(),
        Some(1)
    );
}
