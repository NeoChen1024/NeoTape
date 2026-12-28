//! Byte-for-byte golden verification and `bsdtar` / GNU `tar` interoperability tests
//! for `neotape_pax::pax_codec` (fixed `LC_ALL=C.UTF-8`).

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use neotape_core::plan::{PlanDeviceNumber, PlanKind, PlanTimestamp};
use neotape_pax::pax_codec::{
    PaxEntryMeta, encode_entry_header, write_entry_bytes, write_eoa_marker,
};
use tempfile::TempDir;

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("repo root")
        .join("tests/vectors/golden")
}

fn make_meta(path: Vec<u8>, kind: PlanKind, mode: u16, size: u64, mtime: Option<PlanTimestamp>) -> PaxEntryMeta {
    PaxEntryMeta {
        path,
        kind,
        mode,
        size,
        mtime,
        uid: Some(1000),
        uname: Vec::new(),
        gid: Some(1000),
        gname: Vec::new(),
        link_target: None,
        rdev: None,
    }
}

fn build_extractable_tar() -> Vec<u8> {
    let ts = |sec, nsec| Some(PlanTimestamp { sec, nsec });
    let mut plain = make_meta(b"plain.txt".to_vec(), PlanKind::Regular, 0o644, 12, ts(1_700_000_000, 0));
    plain.uname = b"alice".to_vec();
    plain.gname = b"staff".to_vec();

    let mut split = make_meta(
        [vec![b'p'; 100], vec![b'/'], vec![b'n'; 80]].concat(),
        PlanKind::Regular,
        0o600,
        5,
        ts(1_700_000_001, 0),
    );
    split.uid = Some(0);
    split.gid = Some(0);

    let mut deep = make_meta(
        [b"dir_".repeat(40), vec![b'/'], b"file_".repeat(25), b"end.txt".to_vec()].concat(),
        PlanKind::Regular,
        0o644,
        4,
        ts(1_700_000_002, 500_000_000),
    );
    deep.uid = Some(3_000_000);
    deep.uname = b"very_long_username_exceeding_31_bytes".to_vec();
    deep.gid = Some(3_000_001);
    deep.gname = b"very_long_groupname_exceeding_31_bytes".to_vec();

    let utf8 = make_meta("檔案_αβγ.txt".as_bytes().to_vec(), PlanKind::Regular, 0o644, 7, ts(-2, 0));
    let cp932 = make_meta(b"raw_\x82\xa0_cp932.bin".to_vec(), PlanKind::Regular, 0o644, 8, ts(1_700_000_003, 0));
    let sub = make_meta(b"sub".to_vec(), PlanKind::Directory, 0o755, 0, ts(1_700_000_004, 0));

    let mut hlink = make_meta(b"sub/hardlink.txt".to_vec(), PlanKind::Hardlink, 0o644, 0, ts(1_700_000_000, 0));
    hlink.link_target = Some(b"plain.txt".to_vec());

    let mut slink = make_meta(b"sub/symlink_raw".to_vec(), PlanKind::Symlink, 0o777, 0, ts(1_700_000_005, 0));
    slink.link_target = Some(b"../raw_\x82\xa0_cp932.bin".to_vec());

    let mut pipe = make_meta(b"sub/pipe".to_vec(), PlanKind::Fifo, 0o640, 0, None);
    pipe.uid = None;
    pipe.gid = None;

    let mut out = Vec::new();
    for (meta, content) in [
        (&plain, b"plain-ascii\n".as_slice()),
        (&split, b"split"),
        (&deep, b"deep"),
        (&utf8, b"utf8-ok"),
        (&cp932, b"cp932-ok"),
        (&sub, b""),
        (&hlink, b""),
        (&slink, b""),
        (&pipe, b""),
    ] {
        write_entry_bytes(meta, content, &mut out).unwrap();
    }
    write_eoa_marker(&mut out).unwrap();
    out
}

fn build_neg_subsec_tar() -> Vec<u8> {
    let mut out = Vec::new();
    write_entry_bytes(
        &PaxEntryMeta {
            path: b"neg_075.txt".to_vec(),
            kind: PlanKind::Regular,
            mode: 0o644,
            size: 1,
            mtime: Some(PlanTimestamp {
                sec: -1,
                nsec: 250_000_000,
            }),
            uid: Some(1000),
            uname: Vec::new(),
            gid: Some(1000),
            gname: Vec::new(),
            link_target: None,
            rdev: None,
        },
        b"a",
        &mut out,
    )
    .unwrap();
    write_entry_bytes(
        &PaxEntryMeta {
            path: b"neg_125.txt".to_vec(),
            kind: PlanKind::Regular,
            mode: 0o644,
            size: 1,
            mtime: Some(PlanTimestamp {
                sec: -2,
                nsec: 750_000_000,
            }),
            uid: Some(1000),
            uname: Vec::new(),
            gid: Some(1000),
            gname: Vec::new(),
            link_target: None,
            rdev: None,
        },
        b"b",
        &mut out,
    )
    .unwrap();
    write_eoa_marker(&mut out).unwrap();
    out
}

#[test]
fn rust_pax_codec_matches_python_golden_vectors_byte_for_byte() {
    let ts = |sec, nsec| Some(PlanTimestamp { sec, nsec });
    assert_eq!(
        build_extractable_tar(),
        fs::read(golden_dir().join("pax_extractable.tar")).unwrap()
    );
    assert_eq!(
        build_neg_subsec_tar(),
        fs::read(golden_dir().join("pax_neg_subsec.tar")).unwrap()
    );

    let large_size_hdr = encode_entry_header(&make_meta(
        b"huge.bin".to_vec(),
        PlanKind::Regular,
        0o644,
        9_000_000_000,
        ts(1_700_000_000, 0),
    ))
    .unwrap();
    assert_eq!(
        large_size_hdr,
        fs::read(golden_dir().join("pax_hdr_large_size.bin")).unwrap()
    );

    let mut min_i64 = make_meta(
        b"ancient.bin".to_vec(),
        PlanKind::Regular,
        0o644,
        0,
        ts(i64::MIN, 500_000_000),
    );
    min_i64.uid = Some(0);
    min_i64.gid = Some(0);
    assert_eq!(
        encode_entry_header(&min_i64).unwrap(),
        fs::read(golden_dir().join("pax_hdr_min_i64_mtime.bin")).unwrap()
    );

    let mut dev_null = make_meta(b"dev/null".to_vec(), PlanKind::CharDevice, 0o666, 0, ts(1_700_000_000, 0));
    dev_null.uid = Some(0);
    dev_null.gid = Some(0);
    dev_null.rdev = Some(PlanDeviceNumber { major: 1, minor: 3 });

    let mut dev_sda = make_meta(b"dev/sda".to_vec(), PlanKind::BlockDevice, 0o660, 0, ts(1_700_000_000, 0));
    dev_sda.uid = Some(0);
    dev_sda.gid = Some(0);
    dev_sda.rdev = Some(PlanDeviceNumber { major: 8, minor: 0 });

    let mut chr_blk = encode_entry_header(&dev_null).unwrap();
    chr_blk.extend_from_slice(&encode_entry_header(&dev_sda).unwrap());
    assert_eq!(
        chr_blk,
        fs::read(golden_dir().join("pax_hdr_chr_blk.bin")).unwrap()
    );

    let mut carry = make_meta(
        [b"\xc3\xa9".as_slice(), &[b'a'; 89]].concat(),
        PlanKind::Regular,
        0o644,
        0,
        ts(0, 0),
    );
    carry.uid = Some(0);
    carry.gid = Some(0);
    assert_eq!(
        encode_entry_header(&carry).unwrap(),
        fs::read(golden_dir().join("pax_hdr_len_carry.bin")).unwrap()
    );
}

#[test]
fn bsdtar_and_gnu_tar_extract_rust_pax_under_utf8_locale() {
    let tar_bytes = build_extractable_tar();
    for tool in ["bsdtar", "tar"] {
        let dir = TempDir::new().unwrap();
        let tar_path = dir.path().join("archive.tar");
        let out_dir = dir.path().join("out");
        fs::create_dir(&out_dir).unwrap();
        fs::write(&tar_path, &tar_bytes).unwrap();

        let output = Command::new(tool)
            .env("LC_ALL", "C.UTF-8")
            .args(["-xf"])
            .arg(&tar_path)
            .args(["-C"])
            .arg(&out_dir)
            .output()
            .unwrap_or_else(|e| panic!("failed to run {tool}: {e}"));
        assert!(
            output.status.success(),
            "{tool} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        assert_eq!(fs::read(out_dir.join("plain.txt")).unwrap(), b"plain-ascii\n");
        let split_path = out_dir.join("p".repeat(100)).join("n".repeat(80));
        assert_eq!(fs::read(&split_path).unwrap(), b"split");

        let deep_path = out_dir
            .join("dir_".repeat(40))
            .join(format!("{}end.txt", "file_".repeat(25)));
        assert_eq!(fs::read(&deep_path).unwrap(), b"deep");
        let deep_meta = fs::metadata(&deep_path).unwrap();
        assert_eq!(deep_meta.mtime(), 1_700_000_002);
        assert_eq!(deep_meta.mtime_nsec(), 500_000_000);

        let utf8_path = out_dir.join("檔案_αβγ.txt");
        assert_eq!(fs::read(&utf8_path).unwrap(), b"utf8-ok");
        assert_eq!(fs::metadata(&utf8_path).unwrap().mtime(), -2);
        assert_eq!(fs::metadata(&utf8_path).unwrap().mtime_nsec(), 0);

        let cp932_path = out_dir.join(Path::new(OsStr::from_bytes(b"raw_\x82\xa0_cp932.bin")));
        assert_eq!(fs::read(&cp932_path).unwrap(), b"cp932-ok");

        let plain_ino = fs::metadata(out_dir.join("plain.txt")).unwrap().ino();
        let hardlink_ino = fs::metadata(out_dir.join("sub/hardlink.txt"))
            .unwrap()
            .ino();
        assert_eq!(plain_ino, hardlink_ino);

        let sym_target = fs::read_link(out_dir.join("sub/symlink_raw")).unwrap();
        assert_eq!(sym_target.as_os_str().as_bytes(), b"../raw_\x82\xa0_cp932.bin");

        let pipe_meta = fs::symlink_metadata(out_dir.join("sub/pipe")).unwrap();
        assert!(pipe_meta.file_type().is_fifo());
    }
}

#[test]
fn gnu_tar_restores_negative_subsecond_mtime_per_posix() {
    // Per R1 in 09-plan-metadata.md, GNU tar 1.35 restores negative sub-second PAX mtime
    // accurately while bsdtar 3.8.11 has a known sign-parsing defect.
    let tar_bytes = build_neg_subsec_tar();
    let dir = TempDir::new().unwrap();
    let tar_path = dir.path().join("neg.tar");
    let out_dir = dir.path().join("out");
    fs::create_dir(&out_dir).unwrap();
    fs::write(&tar_path, &tar_bytes).unwrap();

    let output = Command::new("tar")
        .env("LC_ALL", "C.UTF-8")
        .args(["-xf"])
        .arg(&tar_path)
        .args(["-C"])
        .arg(&out_dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "GNU tar failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let m075 = fs::metadata(out_dir.join("neg_075.txt")).unwrap();
    assert_eq!(m075.mtime(), -1);
    assert_eq!(m075.mtime_nsec(), 250_000_000);

    let m125 = fs::metadata(out_dir.join("neg_125.txt")).unwrap();
    assert_eq!(m125.mtime(), -2);
    assert_eq!(m125.mtime_nsec(), 750_000_000);
}

#[test]
fn rust_pax_extractor_extracts_python_golden_vectors() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    use neotape_pax::extract::{ExtractOptions, PaxExtractor};

    let dir = TempDir::new().unwrap();
    let g_out = dir.path().join("golden_out");
    let golden_bytes = fs::read(golden_dir().join("pax_extractable.tar")).unwrap();
    let mut ext = PaxExtractor::open(&g_out, ExtractOptions::default()).unwrap();
    ext.write_all(&golden_bytes).unwrap();
    let sum = ext.finish(false).unwrap();
    assert!(sum.saw_eoa);
    assert_eq!(sum.entries_extracted, 9);
    assert_eq!(fs::read(g_out.join("plain.txt")).unwrap(), b"plain-ascii\n");
    assert_eq!(
        fs::symlink_metadata(g_out.join("plain.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o644
    );
    let split_path = g_out.join("p".repeat(100)).join("n".repeat(80));
    assert_eq!(fs::read(&split_path).unwrap(), b"split");
    assert_eq!(
        fs::symlink_metadata(&split_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o600
    );
    let deep_path = g_out
        .join("dir_".repeat(40))
        .join(format!("{}end.txt", "file_".repeat(25)));
    assert_eq!(fs::read(&deep_path).unwrap(), b"deep");
    assert_eq!(fs::metadata(&deep_path).unwrap().mtime(), 1_700_000_002);
    assert_eq!(
        fs::metadata(&deep_path).unwrap().mtime_nsec(),
        500_000_000
    );
    assert_eq!(fs::read(g_out.join("檔案_αβγ.txt")).unwrap(), b"utf8-ok");
    assert_eq!(fs::metadata(g_out.join("檔案_αβγ.txt")).unwrap().mtime(), -2);
    let cp932 = g_out.join(Path::new(OsStr::from_bytes(b"raw_\x82\xa0_cp932.bin")));
    assert_eq!(fs::read(&cp932).unwrap(), b"cp932-ok");
    assert_eq!(
        fs::metadata(g_out.join("plain.txt")).unwrap().ino(),
        fs::metadata(g_out.join("sub/hardlink.txt")).unwrap().ino()
    );
    assert_eq!(
        fs::read_link(g_out.join("sub/symlink_raw"))
            .unwrap()
            .as_os_str()
            .as_bytes(),
        b"../raw_\x82\xa0_cp932.bin"
    );
    assert!(
        fs::symlink_metadata(g_out.join("sub/pipe"))
            .unwrap()
            .file_type()
            .is_fifo()
    );

    let neg_out = dir.path().join("neg_out");
    let neg_bytes = fs::read(golden_dir().join("pax_neg_subsec.tar")).unwrap();
    let mut neg_ext = PaxExtractor::open(&neg_out, ExtractOptions::default()).unwrap();
    neg_ext.write_all(&neg_bytes).unwrap();
    neg_ext.finish(false).unwrap();
    assert_eq!(fs::metadata(neg_out.join("neg_075.txt")).unwrap().mtime(), -1);
    assert_eq!(
        fs::metadata(neg_out.join("neg_075.txt"))
            .unwrap()
            .mtime_nsec(),
        250_000_000
    );
    assert_eq!(fs::metadata(neg_out.join("neg_125.txt")).unwrap().mtime(), -2);
    assert_eq!(
        fs::metadata(neg_out.join("neg_125.txt"))
            .unwrap()
            .mtime_nsec(),
        750_000_000
    );
}

#[test]
fn rust_pax_extractor_extracts_gnu_tar_and_bsdtar_archives() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    use neotape_pax::extract::{ExtractOptions, PaxExtractor};

    let dir = TempDir::new().unwrap();
    let src = dir.path().join("third_party_src");
    fs::create_dir_all(src.join("sticky_dir")).unwrap();
    fs::write(src.join("sticky_dir/hello.txt"), b"from-third-party-tar").unwrap();
    fs::hard_link(
        src.join("sticky_dir/hello.txt"),
        src.join("sticky_dir/hello_link.txt"),
    )
    .unwrap();
    std::os::unix::fs::symlink("hello.txt", src.join("sticky_dir/sym")).unwrap();
    fs::set_permissions(
        src.join("sticky_dir/hello.txt"),
        fs::Permissions::from_mode(0o4640),
    )
    .unwrap();
    fs::set_permissions(
        src.join("sticky_dir"),
        fs::Permissions::from_mode(0o1755),
    )
    .unwrap();

    for (tool, args) in [
        ("tar", vec!["--format=posix", "-cf"]),
        ("bsdtar", vec!["--format", "pax", "-cf"]),
    ] {
        let tar_file = dir.path().join(format!("{tool}.pax"));
        let status = Command::new(tool)
            .env("LC_ALL", "C.UTF-8")
            .args(&args)
            .arg(&tar_file)
            .args(["-C"])
            .arg(&src)
            .arg("sticky_dir")
            .status()
            .unwrap();
        assert!(status.success(), "{tool} archive creation failed");

        let dst = dir.path().join(format!("out_{tool}"));
        let bytes = fs::read(&tar_file).unwrap();
        let mut ext = PaxExtractor::open(&dst, ExtractOptions::default()).unwrap();
        ext.write_all(&bytes).unwrap();
        let sum = ext.finish(false).unwrap();
        assert!(sum.saw_eoa);
        assert_eq!(
            fs::read(dst.join("sticky_dir/hello.txt")).unwrap(),
            b"from-third-party-tar"
        );
        // Setuid 04000 stripped -> 0640; sticky 01000 preserved -> 01755.
        assert_eq!(
            fs::symlink_metadata(dst.join("sticky_dir/hello.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o0640
        );
        assert_eq!(
            fs::symlink_metadata(dst.join("sticky_dir"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o1755
        );
        assert_eq!(
            fs::metadata(dst.join("sticky_dir/hello.txt")).unwrap().ino(),
            fs::metadata(dst.join("sticky_dir/hello_link.txt"))
                .unwrap()
                .ino()
        );
        assert_eq!(
            fs::read_link(dst.join("sticky_dir/sym"))
                .unwrap()
                .as_os_str()
                .as_bytes(),
            b"hello.txt"
        );
    }
}

fn create_sparse_interop_tree(src: &Path) {
    use std::io::{Seek, SeekFrom, Write};

    let long_dir = src.join("d".repeat(55)).join("e".repeat(55));
    fs::create_dir_all(&long_dir).unwrap();

    // 1. Small (< 4 MiB) multi-hole sparse file (2 MiB logical, 8 KiB data).
    let mut f1 = fs::File::create(src.join("multi_2m.bin")).unwrap();
    f1.write_all(&vec![0x3Au8; 4096]).unwrap();
    f1.seek(SeekFrom::Start(1024 * 1024)).unwrap();
    f1.write_all(&vec![0x7Cu8; 4096]).unwrap();
    f1.set_len(2 * 1024 * 1024).unwrap();

    // 2. Large (>= 4 MiB) sparse file (6 MiB logical, 8 KiB data) exercising stream_large_sparse_file.
    let mut f2 = fs::File::create(src.join("large_6m.bin")).unwrap();
    f2.seek(SeekFrom::Start(2 * 1024 * 1024)).unwrap();
    f2.write_all(&vec![0x9Du8; 8192]).unwrap();
    f2.set_len(6 * 1024 * 1024).unwrap();

    // 3. All-hole file (1 MiB logical, 0 bytes data).
    let f3 = fs::File::create(src.join("all_hole_1m.bin")).unwrap();
    f3.set_len(1024 * 1024).unwrap();

    // 4. Long-path (> 110 bytes) sparse file.
    let mut f4 = fs::File::create(long_dir.join("long_sparse.bin")).unwrap();
    f4.write_all(&vec![0x5Eu8; 4096]).unwrap();
    f4.set_len(512 * 1024).unwrap();
}

fn assert_sparse_tree_matches(src: &Path, dst: &Path) {
    use std::os::unix::fs::MetadataExt;

    let long_rel = Path::new(&"d".repeat(55))
        .join("e".repeat(55))
        .join("long_sparse.bin");
    for rel in [
        Path::new("multi_2m.bin"),
        Path::new("large_6m.bin"),
        Path::new("all_hole_1m.bin"),
        long_rel.as_path(),
    ] {
        let want = fs::read(src.join(rel)).unwrap();
        let got = fs::read(dst.join(rel)).unwrap();
        assert_eq!(got, want, "content mismatch for {}", rel.display());
        let md = fs::symlink_metadata(dst.join(rel)).unwrap();
        assert!(
            md.blocks() * 512 < md.size(),
            "expected {} to remain sparse (blocks*512={} size={})",
            rel.display(),
            md.blocks() * 512,
            md.size()
        );
    }
}

#[test]
fn bidirectional_gnu_sparse_1_0_interop_with_gnu_tar_and_bsdtar() {
    use std::ffi::OsString;
    use std::io::Write;
    use std::sync::Arc;

    use neotape_pax::extract::{ExtractOptions, PaxExtractor};
    use neotape_pax::pipeline::{PaxProgressState, PaxSink, PaxWriterOptions, write_pax};
    use neotape_pax::sparse::{DEFAULT_MIN_SPARSE_HOLE, SparseDetectMode, SparseOptions};

    struct FileSink(fs::File);
    impl PaxSink for FileSink {
        fn write_chunk(&mut self, bytes: &[u8]) -> Result<(), String> {
            self.0.write_all(bytes).map_err(|e| e.to_string())
        }
    }

    let dir = TempDir::new().unwrap();
    let src = dir.path().join("sp_src");
    create_sparse_interop_tree(&src);

    // Direction 1: GNU tar -S and bsdtar -> NeoTape PaxExtractor.
    for (tool, args) in [
        ("tar", vec!["--format=posix", "-S", "-cf"]),
        ("bsdtar", vec!["--format", "pax", "-cf"]),
    ] {
        let tar_file = dir.path().join(format!("from_{tool}.pax"));
        let status = Command::new(tool)
            .env("LC_ALL", "C.UTF-8")
            .args(&args)
            .arg(&tar_file)
            .args(["-C"])
            .arg(&src)
            .arg(".")
            .status()
            .unwrap();
        assert!(status.success(), "{tool} sparse pack failed");
        let dst = dir.path().join(format!("ext_from_{tool}"));
        let mut ext = PaxExtractor::open(&dst, ExtractOptions::default()).unwrap();
        ext.write_all(&fs::read(&tar_file).unwrap()).unwrap();
        ext.finish(false).unwrap();
        assert_sparse_tree_matches(&src, &dst);
    }

    // Direction 2: NeoTape write_pax (-S, -j 4) -> GNU tar and bsdtar!
    let opts = PaxWriterOptions {
        chdir: Some(src.as_os_str().as_bytes().to_vec()),
        sources: vec![OsString::from(".")],
        io_threads: 4,
        sparse: SparseOptions {
            mode: SparseDetectMode::SeekHole,
            min_hole_size: DEFAULT_MIN_SPARSE_HOLE,
        },
        ..PaxWriterOptions::default()
    };
    let progress_state = Arc::new(PaxProgressState::default());
    let out_tar = dir.path().join("from_neotape.pax");
    let sink = FileSink(fs::File::create(&out_tar).unwrap());
    let res = write_pax(&opts, dir.path(), Box::new(sink), progress_state).unwrap();
    assert_eq!(res.warning_count, 0);
    // Logical source is 9.5 MiB; sparse PAX archive must stay well below 2 MiB even on
    // filesystems with a 128 KiB recordsize (such as ZFS).
    assert!(
        fs::metadata(&out_tar).unwrap().len() < 2 * 1024 * 1024,
        "expected compact GNU.sparse 1.0 archive, got {} bytes",
        fs::metadata(&out_tar).unwrap().len()
    );

    for (tool, args) in [
        ("tar", vec!["-xpf"]),
        ("bsdtar", vec!["-xpf"]),
    ] {
        let dst = dir.path().join(format!("ext_by_{tool}"));
        fs::create_dir(&dst).unwrap();
        let status = Command::new(tool)
            .env("LC_ALL", "C.UTF-8")
            .args(&args)
            .arg(&out_tar)
            .args(["-C"])
            .arg(&dst)
            .status()
            .unwrap();
        assert!(status.success(), "{tool} extract of NeoTape sparse PAX failed");
        assert_sparse_tree_matches(&src, &dst);
    }
}
