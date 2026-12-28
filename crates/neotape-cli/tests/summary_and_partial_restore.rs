//! End-to-end tests for Off-Media Archive Summary Reports (`neotape-summary/1`) and
//! Partial Restore (`--slices`, `--archive-uid`, `select_slices` `0x08`, `MTFSF` fast-skip).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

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
        assert!(Instant::now() < deadline, "timed out waiting for {}", path.display());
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

/// Write a multi-volume signed PAX archive with `n_files` distinct 6 KiB files (1 per slice at
/// `--slice-size 6K`), returning `(plan_path, archive_summary_path, spool_dirs)`.
fn build_multi_slice_signed_archive(
    root: &Path,
    tag: &str,
    n_files: usize,
    block_size: &str,
    max_vol_bytes: Option<&str>,
    bot_bundle: Option<&Path>,
) -> (PathBuf, PathBuf, Vec<PathBuf>) {
    let src = root.join(format!("src_{tag}"));
    fs::create_dir_all(&src).unwrap();
    for i in 1..=n_files {
        let mut data = vec![u8::try_from(0x30 + (i % 50)).unwrap(); 6 * 1024];
        let marker = format!("file-{tag}-{i:02}\n");
        data[..marker.len()].copy_from_slice(marker.as_bytes());
        fs::write(src.join(format!("f{i:02}.bin")), &data).unwrap();
    }

    let plan_path = root.join(format!("{tag}.plan"));
    let plan_out = Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
        .args(["-C"])
        .arg(&src)
        .args(["-n", tag, "--slice-size", "6K", "-o"])
        .arg(&plan_path)
        .arg(".")
        .output()
        .unwrap();
    assert_eq!(plan_out.status.code(), Some(0), "plan stderr: {}", String::from_utf8_lossy(&plan_out.stderr));

    let sock = root.join(format!("arch_{tag}.sock"));
    let summary_path = root.join(format!("{tag}.summary.json"));
    let mut arch = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
            .args(["-l", &format!("unix://{}", sock.display()), "-p"])
            .arg(&plan_path)
            .args(["-b", block_size, "-k"])
            .arg(keys_dir().join("test_nopass.sec"))
            .args(["--summary-output"])
            .arg(&summary_path)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&sock, &mut arch);

    let mut spools = Vec::new();
    for vol in 1..=12usize {
        let sp = root.join(format!("spool_{tag}_v{vol}"));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_neotape-write"));
        cmd.args(["-c", &format!("unix://{}", sock.display()), "--spool"])
            .arg(&sp)
            .args(["-k"])
            .arg(keys_dir().join("test_nopass.pub"));
        if let Some(limit) = max_vol_bytes {
            cmd.args(["--max-volume-bytes", limit]);
        }
        if vol == 1
            && let Some(bundle) = bot_bundle
        {
            cmd.args(["--recovery-bundle"]).arg(bundle);
        }
        let w = cmd.output().unwrap();
        spools.push(sp);
        match w.status.code() {
            Some(0) => break,
            Some(3) => {}
            other => panic!(
                "write vol {vol} failed ({other:?}): {}",
                String::from_utf8_lossy(&w.stderr)
            ),
        }
    }
    let arch_out = arch.wait_with_timeout(Duration::from_secs(15));
    assert_eq!(arch_out.status.code(), Some(0), "arch stderr: {}", String::from_utf8_lossy(&arch_out.stderr));
    (plan_path, summary_path, spools)
}

#[test]
fn summary_reports_from_archiver_raw_store_and_scan_match_across_volumes() {
    let tmp = TempDir::new().unwrap();
    let (plan_path, arch_sum, spools) =
        build_multi_slice_signed_archive(tmp.path(), "sum", 5, "4K", Some("24K"), None);
    assert!(spools.len() >= 2, "expected multi-volume archive, got {} spool(s)", spools.len());

    let scan_sum = tmp.path().join("scan.summary.json");
    let mut scan_cmd = Command::new(env!("CARGO_BIN_EXE_neotape-scan"));
    for sp in &spools {
        scan_cmd.args(["--spool"]).arg(sp);
    }
    let scan_out = scan_cmd
        .args(["--summary-output"])
        .arg(&scan_sum)
        .output()
        .unwrap();
    assert_eq!(scan_out.status.code(), Some(0), "scan stderr: {}", String::from_utf8_lossy(&scan_out.stderr));

    // Independently parse both JSON files with Python and compare every archive & slice commitment.
    let py = Command::new("python3")
        .args([
            "-c",
            r"
import json, sys
a = json.load(open(sys.argv[1]))
s = json.load(open(sys.argv[2]))
assert a['format'] == 'neotape-summary/1' and s['format'] == 'neotape-summary/1'
assert a['source'] == 'archiver' and s['source'] == 'scan'
assert a['partial_history'] is False and s['partial_history'] is False
for k in ['archive_uid','base_archive_uid','archive_name','created_utc','created_utc_epoch',
          'payload_kind','volume_block_bytes','sign_key_id','has_catalog',
          'total_slices','total_content_bytes','total_frames','archive_digest']:
    assert a['archive'][k] == s['archive'][k], (k, a['archive'][k], s['archive'][k])
assert a['archive']['plan_blake3'] is not None and s['archive']['plan_blake3'] is None
assert len(a['slices']) == a['archive']['total_slices'] >= 4
for sa, ss in zip(a['slices'], s['slices']):
    for k in ['slice_seq','start_volume_seq','end_volume_seq','start_archive_file_offset',
              'start_global_seq','end_global_seq','frames','payload_bytes']:
        assert sa[k] == ss[k], (sa['slice_seq'], k, sa[k], ss[k])
    assert sa['start_media_file_num'] is None and ss['start_media_file_num'] is not None
assert a['archive_end']['global_seq'] == s['archive_end']['global_seq']
",
        ])
        .arg(&arch_sum)
        .arg(&scan_sum)
        .status()
        .unwrap();
    assert!(py.success());

    // Also verify neotape-raw-store --summary-output matches neotape-scan --summary-output.
    let raw_in = tmp.path().join("raw.bin");
    fs::write(&raw_in, vec![0x7Cu8; 10_000]).unwrap();
    let raw_sock = tmp.path().join("raw.sock");
    let raw_sum = tmp.path().join("raw.summary.json");
    let mut raw_srv = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-raw-store"))
            .args(["-l", &format!("unix://{}", raw_sock.display()), "-i"])
            .arg(&raw_in)
            .args(["-b", "4K", "-n", "raw-sum", "--summary-output"])
            .arg(&raw_sum)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&raw_sock, &mut raw_srv);
    let raw_spool = tmp.path().join("raw_spool");
    let rw = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["-c", &format!("unix://{}", raw_sock.display()), "--spool"])
        .arg(&raw_spool)
        .output()
        .unwrap();
    assert_eq!(rw.status.code(), Some(0));
    assert_eq!(raw_srv.wait_with_timeout(Duration::from_secs(10)).status.code(), Some(0));

    let raw_scan_sum = tmp.path().join("raw_scan.summary.json");
    let rs = Command::new(env!("CARGO_BIN_EXE_neotape-scan"))
        .args(["--spool"])
        .arg(&raw_spool)
        .args(["--summary-output"])
        .arg(&raw_scan_sum)
        .output()
        .unwrap();
    assert_eq!(rs.status.code(), Some(0));
    let py_raw = Command::new("python3")
        .args([
            "-c",
            "import json,sys; a=json.load(open(sys.argv[1])); s=json.load(open(sys.argv[2])); assert a['source']=='raw-store' and a['archive']['payload_kind']=='payload_raw' and a['archive']['total_content_bytes']==10000 and a['archive']['archive_digest']==s['archive']['archive_digest'] and a['catalog'] is None and len(a['slices'])==1",
        ])
        .arg(&raw_sum)
        .arg(&raw_scan_sum)
        .status()
        .unwrap();
    assert!(py_raw.success());
    let _ = plan_path;
}

fn run_partial_extractor_readers(
    sock: &Path,
    ext_args: &[&str],
    spools: &[PathBuf],
    expect_reader_codes: &[i32],
) -> (Output, Vec<Output>) {
    let mut ext = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-extractor"))
            .args(["-l", &format!("unix://{}", sock.display())])
            .args(ext_args)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(sock, &mut ext);
    let mut read_outs = Vec::new();
    for (sp, &want_code) in spools.iter().zip(expect_reader_codes.iter()) {
        let r = Command::new(env!("CARGO_BIN_EXE_neotape-read"))
            .args(["-c", &format!("unix://{}", sock.display()), "--spool"])
            .arg(sp)
            .output()
            .unwrap();
        assert_eq!(
            r.status.code(),
            Some(want_code),
            "read {} stderr:\n{}",
            sp.display(),
            String::from_utf8_lossy(&r.stderr)
        );
        read_outs.push(r);
    }
    let ext_out = ext.wait_with_timeout(Duration::from_secs(15));
    (ext_out, read_outs)
}

fn list_slice_bin_files(plan_path: &Path, target: u64) -> Vec<String> {
    let plan_list = Command::new(env!("CARGO_BIN_EXE_neotape-catalog"))
        .args(["--plan"])
        .arg(plan_path)
        .args(["--format", "list"])
        .output()
        .unwrap();
    assert_eq!(plan_list.status.code(), Some(0));
    String::from_utf8_lossy(&plan_list.stdout)
        .lines()
        .filter_map(|line| {
            let cols: Vec<&str> = line.split_whitespace().collect();
            let sl: u64 = cols.first()?.parse().ok()?;
            let name = (*cols.last()?).to_owned();
            let is_bin = Path::new(&name)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("bin"));
            (sl == target && is_bin).then_some(name)
        })
        .collect()
}

fn verify_tar_unpack(pax_out: &Path, src_dir: &Path, expected: &[String], excluded: &[String]) {
    let work = TempDir::new().unwrap();
    for tool in ["tar", "bsdtar"] {
        let out_dir = work.path().join(tool);
        fs::create_dir(&out_dir).unwrap();
        let st = Command::new(tool)
            .args(["-xf"])
            .arg(pax_out)
            .args(["-C"])
            .arg(&out_dir)
            .status()
            .unwrap();
        assert!(st.success(), "{tool} failed to unpack isolated partial slice PAX");
        for f in expected {
            assert_eq!(fs::read(out_dir.join(f)).unwrap(), fs::read(src_dir.join(f)).unwrap());
        }
        for f in excluded {
            assert!(!out_dir.join(f).exists());
        }
    }
}

#[test]
fn partial_restore_multi_volume_fast_skip_native_tar_wrong_volume_and_missing_slice() {
    let tmp = TempDir::new().unwrap();
    let bot_file = tmp.path().join("bot.tar");
    fs::write(&bot_file, vec![0x42u8; 4096]).unwrap();
    let (plan_path, sum_path, spools) =
        build_multi_slice_signed_archive(tmp.path(), "part", 6, "4K", Some("24K"), Some(&bot_file));
    assert!(spools.len() >= 3, "expected >=3 volumes, got {}", spools.len());

    let s2_files = list_slice_bin_files(&plan_path, 2);
    let s3_files = list_slice_bin_files(&plan_path, 3);
    let s5_files = list_slice_bin_files(&plan_path, 5);
    assert!(!s2_files.is_empty() && !s3_files.is_empty() && !s5_files.is_empty());

    // Look up exact end volume for slice 3 and slice 5 from neotape-summary/1 report.
    let vol_lookup = Command::new("python3")
        .args([
            "-c",
            "import json,sys; d=json.load(open(sys.argv[1])); m={s['slice_seq']:s['end_volume_seq'] for s in d['slices']}; print(m[3], m[5])",
        ])
        .arg(&sum_path)
        .output()
        .unwrap();
    assert!(vol_lookup.status.success());
    let vols: Vec<usize> = String::from_utf8_lossy(&vol_lookup.stdout)
        .split_whitespace()
        .map(|s| s.parse().unwrap())
        .collect();
    let (s3_end_vol, s5_end_vol) = (vols[0], vols[1]);
    assert!(s3_end_vol < spools.len(), "slice 3 must finish before the final volume");

    // 1. --slices 2,5 --extract-dir with wrong last volume loaded FIRST, then needed volumes in order.
    let dst_2_5 = tmp.path().join("dst_2_5");
    let pub_key = keys_dir().join("test_nopass.pub");
    let mut seq = vec![spools.last().unwrap().clone()];
    seq.extend(spools[..s5_end_vol].iter().cloned());
    let mut expected_codes = vec![1i32];
    expected_codes.extend(std::iter::repeat_n(0i32, s5_end_vol));
    let (ext1, reads1) = run_partial_extractor_readers(
        &tmp.path().join("ext1.sock"),
        &[
            "--extract-dir",
            dst_2_5.to_str().unwrap(),
            "--slices",
            "2,5",
            "-k",
            pub_key.to_str().unwrap(),
            "--require-signed",
        ],
        &seq,
        &expected_codes,
    );
    assert_eq!(ext1.status.code(), Some(0), "ext1 stderr:\n{}", String::from_utf8_lossy(&ext1.stderr));
    assert!(String::from_utf8_lossy(&reads1[0].stderr).contains("expected slice 2"));
    assert!(reads1[1..].iter().any(|r| String::from_utf8_lossy(&r.stderr).contains("fast-skipped")));
    for f in s2_files.iter().chain(s5_files.iter()) {
        assert_eq!(
            fs::read(dst_2_5.join(f)).unwrap(),
            fs::read(tmp.path().join("src_part").join(f)).unwrap()
        );
    }
    for f in &s3_files {
        assert!(!dst_2_5.join(f).exists(), "unselected slice 3 file {f} must not be extracted");
    }

    // 2. Isolated non-final slice 3 via `-o partial.pax` finishes early without trailing volumes,
    //    and unpacks cleanly in both GNU tar and bsdtar.
    let pax_out = tmp.path().join("slice3.pax");
    let (ext2, _) = run_partial_extractor_readers(
        &tmp.path().join("ext2.sock"),
        &[
            "-o",
            pax_out.to_str().unwrap(),
            "--slices",
            "3",
            "-k",
            pub_key.to_str().unwrap(),
            "--require-signed",
        ],
        &spools[..s3_end_vol],
        &vec![0i32; s3_end_vol],
    );
    assert_eq!(ext2.status.code(), Some(0), "ext2 stderr:\n{}", String::from_utf8_lossy(&ext2.stderr));
    let raw_pax = fs::read(&pax_out).unwrap();
    assert!(
        raw_pax.len() >= 1024 && raw_pax[raw_pax.len() - 1024..].iter().all(|&b| b == 0),
        "partial payload_pax stream must end with synthetic 1024-byte zero EOA marker"
    );
    verify_tar_unpack(&pax_out, &tmp.path().join("src_part"), &s3_files, &s2_files);

    // 3. Requesting far-out-of-range slice 99 on a 6-slice archive recovers overshot archive_end and fails.
    let sock3 = tmp.path().join("ext3.sock");
    let mut ext3 = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-extractor"))
            .args(["-l", &format!("unix://{}", sock3.display()), "-o"])
            .arg(tmp.path().join("missing.pax"))
            .args(["--slices", "99"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&sock3, &mut ext3);
    for sp in &spools {
        let _ = Command::new(env!("CARGO_BIN_EXE_neotape-read"))
            .args(["-c", &format!("unix://{}", sock3.display()), "--spool"])
            .arg(sp)
            .output()
            .unwrap();
    }
    let ext3_out = ext3.wait_with_timeout(Duration::from_secs(10));
    assert_eq!(ext3_out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&ext3_out.stderr).contains("before requested slice(s) 99 were found"));
}

#[test]
fn partial_restore_appended_archive_uid_across_different_block_sizes() {
    let tmp = TempDir::new().unwrap();
    let shared_spool = tmp.path().join("appended_spool");

    // Append Archive A (4K blocks, 3 slices) and Archive B (8K blocks, 3 slices) into ONE spool.
    let write_appended = |tag: &str, block: &str, append: bool| -> (String, PathBuf) {
        let src = tmp.path().join(format!("src_{tag}"));
        fs::create_dir(&src).unwrap();
        for i in 1..=3usize {
            fs::write(src.join(format!("{tag}_{i}.bin")), vec![u8::try_from(0x40 + i).unwrap(); 6 * 1024]).unwrap();
        }
        let plan = tmp.path().join(format!("{tag}.plan"));
        assert_eq!(
            Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
                .args(["-C"]).arg(&src).args(["-n", tag, "--slice-size", "6K", "-o"]).arg(&plan).arg(".")
                .status().unwrap().code(),
            Some(0)
        );
        let sock = tmp.path().join(format!("{tag}.sock"));
        let sum = tmp.path().join(format!("{tag}.summary.json"));
        let mut srv = ChildGuard::new(
            Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
                .args(["-l", &format!("unix://{}", sock.display()), "-p"]).arg(&plan)
                .args(["-b", block, "--summary-output"]).arg(&sum)
                .stderr(Stdio::piped())
                .spawn().unwrap(),
        );
        wait_for_socket(&sock, &mut srv);
        let mut wcmd = Command::new(env!("CARGO_BIN_EXE_neotape-write"));
        wcmd.args(["-c", &format!("unix://{}", sock.display()), "--spool"]).arg(&shared_spool);
        if append {
            wcmd.arg("--append");
        }
        assert_eq!(wcmd.status().unwrap().code(), Some(0));
        assert_eq!(srv.wait_with_timeout(Duration::from_secs(10)).status.code(), Some(0));
        let uid_out = Command::new("python3")
            .args(["-c", "import json,sys; print(json.load(open(sys.argv[1]))['archive']['archive_uid'])"])
            .arg(&sum).output().unwrap();
        (String::from_utf8_lossy(&uid_out.stdout).trim().to_owned(), src)
    };

    let (uid_a, _src_a) = write_appended("archA", "4K", false);
    let (uid_b, src_b) = write_appended("archB", "8K", true);

    // 1. Restore ONLY Archive B slice 2 across the 4K -> 8K archive boundary.
    let dst_b2 = tmp.path().join("dst_b2");
    let (ext_b2, _) = run_partial_extractor_readers(
        &tmp.path().join("ext_b2.sock"),
        &["--extract-dir", dst_b2.to_str().unwrap(), "--archive-uid", &uid_b, "--slices", "2"],
        std::slice::from_ref(&shared_spool),
        &[0],
    );
    assert_eq!(ext_b2.status.code(), Some(0), "stderr:\n{}", String::from_utf8_lossy(&ext_b2.stderr));
    let b2_entries: Vec<_> = fs::read_dir(&dst_b2).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(b2_entries.len(), 1, "expected exactly 1 file from Archive B slice 2, got {b2_entries:?}");
    let only_name = &b2_entries[0];
    assert!(only_name.to_string_lossy().starts_with("archB_"));
    assert_eq!(fs::read(dst_b2.join(only_name)).unwrap(), fs::read(src_b.join(only_name)).unwrap());

    // 2. Full restore of Archive B using --archive-uid alone (all_slices flag).
    let dst_b_all = tmp.path().join("dst_b_all");
    let (ext_all, _) = run_partial_extractor_readers(
        &tmp.path().join("ext_ball.sock"),
        &["--extract-dir", dst_b_all.to_str().unwrap(), "--archive-uid", &uid_b],
        std::slice::from_ref(&shared_spool),
        &[0],
    );
    assert_eq!(ext_all.status.code(), Some(0), "stderr:\n{}", String::from_utf8_lossy(&ext_all.stderr));
    for i in 1..=3 {
        let name = format!("archB_{i}.bin");
        assert_eq!(fs::read(dst_b_all.join(&name)).unwrap(), fs::read(src_b.join(&name)).unwrap());
    }
    assert!(!dst_b_all.join("archA_1.bin").exists());

    // 3. Requesting nonexistent slice 10 of Archive A overshoots into Archive B; backward probe
    //    recovers Archive A's archive_end and fails immediately with exit 1.
    let sock_a10 = tmp.path().join("ext_a10.sock");
    let (ext_a10, _) = run_partial_extractor_readers(
        &sock_a10,
        &[
            "-o",
            tmp.path().join("a10.pax").to_str().unwrap(),
            "--archive-uid",
            &uid_a,
            "--slices",
            "10",
        ],
        std::slice::from_ref(&shared_spool),
        &[1],
    );
    assert_eq!(ext_a10.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&ext_a10.stderr).contains("before requested slice(s) 10 were found")
    );
}

#[test]
fn partial_restore_salvage_slices_and_cli_usage_checks() {
    let tmp = TempDir::new().unwrap();
    let (_p, _s, salv_spools) =
        build_multi_slice_signed_archive(tmp.path(), "salv", 3, "4K", None, None);
    let sp = &salv_spools[0];
    // NT000000 = catalog, NT000001 = slice 1, NT000002 = slice 2 (2 frames of 4K), NT000003 = slice 3.
    let s2_path = sp.join("NT000002.NTS");
    let mut s2_bytes = fs::read(&s2_path).unwrap();
    assert!(s2_bytes.len() >= 8192);
    s2_bytes[512] ^= 0xFF; // corrupt frame 1 of slice 2; frame 2 (END=1) stays intact
    fs::write(&s2_path, &s2_bytes).unwrap();
    let dst_salv = tmp.path().join("dst_salv");
    let (ext_salv, _) = run_partial_extractor_readers(
        &tmp.path().join("ext_salv.sock"),
        &["--extract-dir", dst_salv.to_str().unwrap(), "--salvage", "--slices", "2,3"],
        std::slice::from_ref(sp),
        &[0],
    );
    assert_eq!(ext_salv.status.code(), Some(0), "stderr:\n{}", String::from_utf8_lossy(&ext_salv.stderr));
    assert!(
        fs::read_dir(&dst_salv).unwrap().count() >= 1,
        "expected intact slice 3 file recovered in --salvage --slices"
    );

    // Usage checks (exit 2).
    for (bin, args) in [
        (
            env!("CARGO_BIN_EXE_neotape-extractor"),
            vec!["-l", "unix:///tmp/unused.sock", "--slices", "1", "--catalog-output", "/tmp/c.plan"],
        ),
        (
            env!("CARGO_BIN_EXE_neotape-extractor"),
            vec!["-l", "unix:///tmp/unused.sock", "--slices", "0"],
        ),
        (
            env!("CARGO_BIN_EXE_neotape-raw-store"),
            vec!["-l", "unix:///tmp/unused.sock", "--summary-output", "-"],
        ),
    ] {
        assert_eq!(Command::new(bin).args(&args).status().unwrap().code(), Some(2));
    }
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_neotape-scan"))
            .args(["--spool"]).arg(sp).args(["--summary-output", "-"])
            .status().unwrap().code(),
        Some(2)
    );
}

#[test]
fn resumed_archiver_summary_report_marks_partial_history_and_matches_scan_digest() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src_res");
    fs::create_dir(&src).unwrap();
    for i in 1..=5usize {
        fs::write(src.join(format!("r{i}.bin")), vec![u8::try_from(0x50 + i).unwrap(); 6 * 1024])
            .unwrap();
    }
    let plan = tmp.path().join("res.plan");
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
            .args(["-C"]).arg(&src).args(["-n", "resumed-sum", "--slice-size", "6K", "-o"])
            .arg(&plan).arg(".")
            .status().unwrap().code(),
        Some(0)
    );

    let resume_file = tmp.path().join("res.resume");
    let sock1 = tmp.path().join("res1.sock");
    let mut arch1 = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
            .args(["-l", &format!("unix://{}", sock1.display()), "-p"]).arg(&plan)
            .args(["-b", "4K", "--resume-file"]).arg(&resume_file)
            .stderr(Stdio::piped())
            .spawn().unwrap(),
    );
    wait_for_socket(&sock1, &mut arch1);

    // Write only Volume 1 (capacity limit forces exit 3), then interrupt archiver 1.
    let v1 = tmp.path().join("res_v1");
    let w1 = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["-c", &format!("unix://{}", sock1.display()), "--spool"]).arg(&v1)
        .args(["--max-volume-bytes", "24K"])
        .output().unwrap();
    assert_eq!(w1.status.code(), Some(3), "w1 stderr:\n{}", String::from_utf8_lossy(&w1.stderr));
    drop(arch1);

    // Remove the interrupted partial trailing slice file on v1 so resume starts cleanly.
    let mut v1_files: Vec<PathBuf> = fs::read_dir(&v1)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    v1_files.sort();
    fs::remove_file(v1_files.pop().unwrap()).unwrap();

    // Resume on a new archiver with --summary-output, continuing into v1 from slice 2.
    let sock2 = tmp.path().join("res2.sock");
    let resumed_sum = tmp.path().join("resumed.summary.json");
    let mut arch2 = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
            .args(["-l", &format!("unix://{}", sock2.display()), "-p"]).arg(&plan)
            .args(["-b", "4K", "--resume-file"]).arg(&resume_file)
            .args(["--summary-output"]).arg(&resumed_sum)
            .stderr(Stdio::piped())
            .spawn().unwrap(),
    );
    wait_for_socket(&sock2, &mut arch2);
    let w2 = Command::new(env!("CARGO_BIN_EXE_neotape-write"))
        .args(["-c", &format!("unix://{}", sock2.display()), "--spool"]).arg(&v1)
        .arg("--resume")
        .output().unwrap();
    assert_eq!(w2.status.code(), Some(0), "w2 stderr:\n{}", String::from_utf8_lossy(&w2.stderr));
    let arch2_out = arch2.wait_with_timeout(Duration::from_secs(15));
    assert_eq!(arch2_out.status.code(), Some(0), "arch2 stderr:\n{}", String::from_utf8_lossy(&arch2_out.stderr));
    assert!(
        String::from_utf8_lossy(&arch2_out.stderr).contains("partial pre-resume volume history")
    );

    let scan_sum = tmp.path().join("res_scan.summary.json");
    let sc = Command::new(env!("CARGO_BIN_EXE_neotape-scan"))
        .args(["--spool"]).arg(&v1)
        .args(["--summary-output"]).arg(&scan_sum)
        .output().unwrap();
    assert_eq!(sc.status.code(), Some(0), "scan stderr:\n{}", String::from_utf8_lossy(&sc.stderr));

    let py = Command::new("python3")
        .args([
            "-c",
            r"
import json, sys
r = json.load(open(sys.argv[1]))
s = json.load(open(sys.argv[2]))
assert r['partial_history'] is True and s['partial_history'] is False
assert r['archive']['archive_uid'] == s['archive']['archive_uid']
assert r['archive']['archive_digest'] == s['archive']['archive_digest']
assert r['archive']['total_slices'] == s['archive']['total_slices']
assert r['archive']['total_content_bytes'] == s['archive']['total_content_bytes']
assert len(r['slices']) == len(s['slices'])
for sr, ss in zip(r['slices'], s['slices']):
    assert sr['slice_seq'] == ss['slice_seq']
    assert sr['start_global_seq'] == ss['start_global_seq']
",
        ])
        .arg(&resumed_sum)
        .arg(&scan_sum)
        .status()
        .unwrap();
    assert!(py.success());
}

#[test]
fn partial_restore_archive_end_total_slices_distinguishes_missing_vs_wrong_volume() {
    let tmp = TempDir::new().unwrap();
    let (_plan, _sum, spools) =
        build_multi_slice_signed_archive(tmp.path(), "ae", 6, "4K", Some("24K"), None);
    assert!(spools.len() >= 3, "expected >=3 volumes, got {}", spools.len());

    // (a) Multi-volume --slices 1,53 on a 6-slice archive: after slice 1 completes on Vol 1,
    //     reaching archive_end (total_slices=6 < 53) must fail immediately rather than waiting.
    let sock_a = tmp.path().join("ext_1_53.sock");
    let mut ext_a = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-extractor"))
            .args(["-l", &format!("unix://{}", sock_a.display()), "-o"])
            .arg(tmp.path().join("a.pax"))
            .args(["--slices", "1,53"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&sock_a, &mut ext_a);
    for sp in &spools {
        let _ = Command::new(env!("CARGO_BIN_EXE_neotape-read"))
            .args(["-c", &format!("unix://{}", sock_a.display()), "--spool"])
            .arg(sp)
            .output()
            .unwrap();
    }
    let out_a = ext_a.wait_with_timeout(Duration::from_secs(10));
    assert_eq!(out_a.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out_a.stderr).contains("53"),
        "expected fatal missing-slice error, got:\n{}",
        String::from_utf8_lossy(&out_a.stderr)
    );

    // (b) Requesting existing slice 6: load Vol 1 (forwarded_frames=0), then wrong final volume
    //     containing archive_end (total_slices=6 >= 6); extractor rejects wrong final volume
    //     and still succeeds when the real volumes are fed next.
    let dst_b = tmp.path().join("dst_s6");
    let sock_b = tmp.path().join("ext_s6.sock");
    let mut ext_b = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-extractor"))
            .args(["-l", &format!("unix://{}", sock_b.display()), "--extract-dir"])
            .arg(&dst_b)
            .args(["--slices", "6"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&sock_b, &mut ext_b);
    let r_v1 = Command::new(env!("CARGO_BIN_EXE_neotape-read"))
        .args(["-c", &format!("unix://{}", sock_b.display()), "--spool"])
        .arg(&spools[0])
        .output()
        .unwrap();
    assert_eq!(r_v1.status.code(), Some(0));
    // Construct a synthetic volume holding only archive_end (same archive_end record as last spool).
    let end_only = tmp.path().join("end_only_vol");
    fs::create_dir(&end_only).unwrap();
    let mut last_files: Vec<PathBuf> = fs::read_dir(spools.last().unwrap())
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    last_files.sort();
    fs::copy(last_files.last().unwrap(), end_only.join("NT000000.NTS")).unwrap();
    let r_wrong_end = Command::new(env!("CARGO_BIN_EXE_neotape-read"))
        .args(["-c", &format!("unix://{}", sock_b.display()), "--spool"])
        .arg(&end_only)
        .output()
        .unwrap();
    assert_eq!(r_wrong_end.status.code(), Some(1));
    // Now feed remaining real volumes; slice 6 must complete cleanly.
    for sp in &spools[1..] {
        let r = Command::new(env!("CARGO_BIN_EXE_neotape-read"))
            .args(["-c", &format!("unix://{}", sock_b.display()), "--spool"])
            .arg(sp)
            .output()
            .unwrap();
        assert_eq!(r.status.code(), Some(0), "stderr:\n{}", String::from_utf8_lossy(&r.stderr));
    }
    let out_b = ext_b.wait_with_timeout(Duration::from_secs(10));
    assert_eq!(out_b.status.code(), Some(0), "stderr:\n{}", String::from_utf8_lossy(&out_b.stderr));
    assert!(String::from_utf8_lossy(&out_b.stderr).contains("waiting for correct volume"));
    assert_eq!(fs::read_dir(&dst_b).unwrap().count(), 1);
}

#[test]
fn partial_salvage_sigterm_names_truncated_file_and_bad_summary_fails_early() {
    let tmp = TempDir::new().unwrap();

    // 1. Summary output in nonexistent directory fails immediately at startup (exit 1).
    let bad_sum = tmp.path().join("no_such_dir").join("sum.json");
    let raw_fail = Command::new(env!("CARGO_BIN_EXE_neotape-raw-store"))
        .args(["-l", &format!("unix://{}", tmp.path().join("unused.sock").display())])
        .args(["-i", "/dev/null", "--summary-output"])
        .arg(&bad_sum)
        .output()
        .unwrap();
    assert_eq!(raw_fail.status.code(), Some(1));
    assert!(!tmp.path().join("unused.sock").exists());

    // 2. Salvage --slices stopped via SIGTERM with corrupt END frame reports the truncated file name
    //    rather than silently absorbing the synthetic 1024-byte PAX EOA marker as file data.
    let (plan_s, _sum_s, salv_spools) =
        build_multi_slice_signed_archive(tmp.path(), "term", 3, "4K", None, None);
    let sp = &salv_spools[0];
    let s2_name = list_slice_bin_files(&plan_s, 2).pop().unwrap();
    // Copy only slice 2 (with its END frame corrupted) so extractor waits for next volume until SIGTERM.
    let truncated_vol = tmp.path().join("trunc_vol");
    fs::create_dir(&truncated_vol).unwrap();
    let mut s2_bytes = fs::read(sp.join("NT000002.NTS")).unwrap();
    let last_frame_off = s2_bytes.len() - 4096;
    s2_bytes[last_frame_off + 512] ^= 0xFF;
    fs::write(truncated_vol.join("NT000000.NTS"), &s2_bytes).unwrap();

    let sock_t = tmp.path().join("term.sock");
    let dst_t = tmp.path().join("dst_term");
    let mut ext_t = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-extractor"))
            .args(["-l", &format!("unix://{}", sock_t.display()), "--extract-dir"])
            .arg(&dst_t)
            .args(["--salvage", "--slices", "2"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_socket(&sock_t, &mut ext_t);
    let rt = Command::new(env!("CARGO_BIN_EXE_neotape-read"))
        .args(["-c", &format!("unix://{}", sock_t.display()), "--spool"])
        .arg(&truncated_vol)
        .output()
        .unwrap();
    assert_eq!(rt.status.code(), Some(0));
    let pid = ext_t.0.as_ref().unwrap().id();
    let _ = Command::new("kill").args(["-TERM", &pid.to_string()]).status();
    let ext_t_out = ext_t.wait_with_timeout(Duration::from_secs(10));
    let ext_t_stderr = String::from_utf8_lossy(&ext_t_out.stderr);
    assert_eq!(ext_t_out.status.code(), Some(0), "stderr:\n{ext_t_stderr}");
    assert!(
        ext_t_stderr.contains(&s2_name),
        "expected truncated file name {s2_name} in salvage stderr, got:\n{ext_t_stderr}"
    );
}

#[test]
fn partial_restore_archive_uid_skips_corrupt_earlier_foreign_archive() {
    let tmp = TempDir::new().unwrap();
    let shared = tmp.path().join("corrupt_foreign_spool");
    let write_one = |tag: &str, append: bool| -> (String, PathBuf) {
        let src = tmp.path().join(format!("cf_{tag}"));
        fs::create_dir(&src).unwrap();
        fs::write(src.join(format!("{tag}.bin")), vec![0x5Au8; 2048]).unwrap();
        let sock = tmp.path().join(format!("cf_{tag}.sock"));
        let sum = tmp.path().join(format!("cf_{tag}.json"));
        let mut srv = ChildGuard::new(
            Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
                .args(["-l", &format!("unix://{}", sock.display()), "-C"]).arg(&src)
                .args(["-b", "4K", "--summary-output"]).arg(&sum).arg(".")
                .stderr(Stdio::piped()).spawn().unwrap(),
        );
        wait_for_socket(&sock, &mut srv);
        let mut w = Command::new(env!("CARGO_BIN_EXE_neotape-write"));
        w.args(["-c", &format!("unix://{}", sock.display()), "--spool"]).arg(&shared);
        if append {
            w.arg("--append");
        }
        assert_eq!(w.status().unwrap().code(), Some(0));
        assert_eq!(srv.wait_with_timeout(Duration::from_secs(10)).status.code(), Some(0));
        let u = Command::new("python3")
            .args(["-c", "import json,sys; print(json.load(open(sys.argv[1]))['archive']['archive_uid'])"])
            .arg(&sum).output().unwrap();
        (String::from_utf8_lossy(&u.stdout).trim().to_owned(), src)
    };
    let (_uid_a, _) = write_one("foreignA", false);
    let (uid_b, src_b) = write_one("targetB", true);
    let mut first_file = fs::read(shared.join("NT000000.NTS")).unwrap();
    first_file[512] ^= 0xFF; // corrupt Archive A's first record
    fs::write(shared.join("NT000000.NTS"), &first_file).unwrap();

    let dst_b = tmp.path().join("dst_targetB");
    let (ext_b, reads_b) = run_partial_extractor_readers(
        &tmp.path().join("ext_cf.sock"),
        &["--extract-dir", dst_b.to_str().unwrap(), "--archive-uid", &uid_b],
        std::slice::from_ref(&shared),
        &[0],
    );
    assert_eq!(ext_b.status.code(), Some(0), "stderr:\n{}", String::from_utf8_lossy(&ext_b.stderr));
    assert!(String::from_utf8_lossy(&reads_b[0].stderr).contains("skipping corrupt non-target tape file"));
    assert_eq!(fs::read(dst_b.join("targetB.bin")).unwrap(), fs::read(src_b.join("targetB.bin")).unwrap());
}

#[test]
fn target_uid_and_magic_header_bitflips_are_not_skipped_and_sigterm_leaves_no_summary_tmp() {
    let tmp = TempDir::new().unwrap();

    // 1. SIGTERM while waiting for writers leaves no stray temporary summary file behind.
    let probe_dir = tmp.path().join("sigterm_sum_dir");
    fs::create_dir(&probe_dir).unwrap();
    let probe_sum = probe_dir.join("out.summary.json");
    let probe_sock = tmp.path().join("probe_sigterm.sock");
    let mut raw_wait = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-raw-store"))
            .args(["-l", &format!("unix://{}", probe_sock.display()), "-i", "/dev/null"])
            .args(["--summary-output"]).arg(&probe_sum)
            .stderr(Stdio::piped()).spawn().unwrap(),
    );
    wait_for_socket(&probe_sock, &mut raw_wait);
    let pid = raw_wait.0.as_ref().unwrap().id();
    let _ = Command::new("kill").args(["-TERM", &pid.to_string()]).status();
    let _ = raw_wait.wait_with_timeout(Duration::from_secs(5));
    assert_eq!(
        fs::read_dir(&probe_dir).unwrap().count(),
        0,
        "SIGTERM must not leave stray summary temporary files"
    );

    // 2. Archive with --catalog none and 4 small files in slice 1 (multi-frame slice).
    let src = tmp.path().join("src_hdr_flip");
    fs::create_dir(&src).unwrap();
    for i in 1..=4usize {
        fs::write(src.join(format!("g{i}.bin")), vec![u8::try_from(0x60 + i).unwrap(); 3072]).unwrap();
    }
    let plan = tmp.path().join("hf.plan");
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_neotape-plan"))
            .args(["-C"]).arg(&src).args(["--slice-size", "64K", "-o"]).arg(&plan).arg(".")
            .status().unwrap().code(),
        Some(0)
    );
    let sock = tmp.path().join("hf.sock");
    let sum = tmp.path().join("hf.summary.json");
    let mut arch = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-archiver"))
            .args(["-l", &format!("unix://{}", sock.display()), "-p"]).arg(&plan)
            .args(["--catalog", "none", "-b", "4K", "--summary-output"]).arg(&sum)
            .stderr(Stdio::piped()).spawn().unwrap(),
    );
    wait_for_socket(&sock, &mut arch);
    let base_spool = tmp.path().join("hf_spool");
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_neotape-write"))
            .args(["-c", &format!("unix://{}", sock.display()), "--spool"]).arg(&base_spool)
            .status().unwrap().code(),
        Some(0)
    );
    assert_eq!(arch.wait_with_timeout(Duration::from_secs(10)).status.code(), Some(0));
    let uid_out = Command::new("python3")
        .args(["-c", "import json,sys; print(json.load(open(sys.argv[1]))['archive']['archive_uid'])"])
        .arg(&sum).output().unwrap();
    let uid = String::from_utf8_lossy(&uid_out.stdout).trim().to_owned();

    // Flip offset 85 (archive_uid) AND offset 0 (magic) on record 0 of slice 1:
    // - normal mode --archive-uid must fail immediately (exit 1), NOT skip slice 1;
    // - --salvage --archive-uid must recover the remaining intact files from slice 1.
    for (tag, flip_off) in [("uid85", 85usize), ("magic0", 0usize)] {
        let sp = tmp.path().join(format!("hf_spool_{tag}"));
        fs::create_dir(&sp).unwrap();
        for entry in fs::read_dir(&base_spool).unwrap() {
            let p = entry.unwrap().path();
            let dst = sp.join(p.file_name().unwrap());
            let mut bytes = fs::read(&p).unwrap();
            if p.file_name().unwrap() == "NT000000.NTS" {
                bytes[flip_off] ^= 0x01;
            }
            fs::write(&dst, &bytes).unwrap();
        }
        let (ext_strict, _) = run_partial_extractor_readers(
            &tmp.path().join(format!("strict_{tag}.sock")),
            &["-o", tmp.path().join(format!("strict_{tag}.pax")).to_str().unwrap(), "--archive-uid", &uid, "--slices", "1"],
            std::slice::from_ref(&sp),
            &[1],
        );
        assert_eq!(ext_strict.status.code(), Some(1), "{tag} normal mode must fail loudly");

        let dst_salv = tmp.path().join(format!("salv_{tag}"));
        let (ext_salv, _) = run_partial_extractor_readers(
            &tmp.path().join(format!("salv_{tag}.sock")),
            &["--extract-dir", dst_salv.to_str().unwrap(), "--salvage", "--archive-uid", &uid, "--slices", "1"],
            std::slice::from_ref(&sp),
            &[0],
        );
        assert_eq!(ext_salv.status.code(), Some(0), "{tag} salvage stderr:\n{}", String::from_utf8_lossy(&ext_salv.stderr));
        assert!(
            fs::read_dir(&dst_salv).unwrap().count() >= 2,
            "{tag} salvage must recover intact trailing files from slice 1 instead of skipping the file"
        );
    }
}

#[test]
fn summary_output_to_fifo_delivers_report_and_partial_recovers_mid_restore_corrupt_vol2() {
    let tmp = TempDir::new().unwrap();

    // 1. Existing directory as --summary-output fails immediately at startup (exit 1).
    let existing_dir = tmp.path().join("already_a_dir");
    fs::create_dir(&existing_dir).unwrap();
    let dir_fail = Command::new(env!("CARGO_BIN_EXE_neotape-raw-store"))
        .args(["-l", &format!("unix://{}", tmp.path().join("dir.sock").display())])
        .args(["-i", "/dev/null", "--summary-output"]).arg(&existing_dir)
        .output().unwrap();
    assert_eq!(dir_fail.status.code(), Some(1));

    // 2. FIFO as --summary-output must NOT be opened+closed at startup; background reader must
    //    receive the complete JSON report when the archive finishes.
    let fifo = tmp.path().join("summary.fifo");
    assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success());
    let reader_guard = ChildGuard::new(
        Command::new("cat").arg(&fifo).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap(),
    );
    let raw_in = tmp.path().join("fifo_in.bin");
    fs::write(&raw_in, b"fifo-summary-payload").unwrap();
    let raw_sock = tmp.path().join("fifo_raw.sock");
    let mut raw_srv = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_neotape-raw-store"))
            .args(["-l", &format!("unix://{}", raw_sock.display()), "-i"]).arg(&raw_in)
            .args(["-b", "4K", "--summary-output"]).arg(&fifo)
            .stderr(Stdio::piped()).spawn().unwrap(),
    );
    wait_for_socket(&raw_sock, &mut raw_srv);
    let fifo_spool = tmp.path().join("fifo_spool");
    assert_eq!(
        Command::new(env!("CARGO_BIN_EXE_neotape-write"))
            .args(["-c", &format!("unix://{}", raw_sock.display()), "--spool"]).arg(&fifo_spool)
            .status().unwrap().code(),
        Some(0)
    );
    assert_eq!(raw_srv.wait_with_timeout(Duration::from_secs(10)).status.code(), Some(0));
    let fifo_out = reader_guard.wait_with_timeout(Duration::from_secs(10));
    assert!(fifo_out.status.success());
    let fifo_text = String::from_utf8_lossy(&fifo_out.stdout);
    assert!(fifo_text.contains("\"format\": \"neotape-summary/1\""));
    assert!(fifo_text.contains("\"total_content_bytes\": 20"));

    // 3. Partial restore (--slices) after Vol 1 already accepted frames (processed_frames > 0):
    //    a corrupt first record on Vol 2 is rejected as a recoverable bad volume and feeding
    //    the real remaining volumes still completes with exit 0.
    let (_plan, _sum, spools) =
        build_multi_slice_signed_archive(tmp.path(), "midcorrupt", 6, "4K", Some("24K"), None);
    assert!(spools.len() >= 3);
    let bad_vol2 = tmp.path().join("bad_vol2");
    fs::create_dir(&bad_vol2).unwrap();
    for entry in fs::read_dir(&spools[1]).unwrap() {
        let p = entry.unwrap().path();
        let mut bytes = fs::read(&p).unwrap();
        if p.file_name().unwrap() == "NT000000.NTS" {
            bytes[512] ^= 0xFF; // corrupt payload of first record on Vol 2
        }
        fs::write(bad_vol2.join(p.file_name().unwrap()), &bytes).unwrap();
    }
    let dst = tmp.path().join("dst_midcorrupt");
    let mut seq = vec![spools[0].clone(), bad_vol2];
    seq.extend(spools[1..].iter().cloned());
    let mut codes = vec![0i32, 1i32];
    codes.extend(std::iter::repeat_n(0i32, spools.len() - 1));
    let (ext_out, _) = run_partial_extractor_readers(
        &tmp.path().join("ext_midcorrupt.sock"),
        &["--extract-dir", dst.to_str().unwrap(), "--slices", "1,6"],
        &seq,
        &codes,
    );
    assert_eq!(ext_out.status.code(), Some(0), "stderr:\n{}", String::from_utf8_lossy(&ext_out.stderr));
    assert!(String::from_utf8_lossy(&ext_out.stderr).contains("waiting for correct volume"));
    assert_eq!(fs::read_dir(&dst).unwrap().count(), 2);
}
