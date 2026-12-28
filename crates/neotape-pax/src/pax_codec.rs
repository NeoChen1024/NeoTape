//! Pure-Rust deterministic POSIX.1-2001 PAX / USTAR encoder implementing the
//! NeoTape PAX Encoding Profile (`docs/spec/09-plan-metadata.md`).
//!
//! This module performs no OS queries and contains no `unsafe` code.

use std::io::{self, Read, Write};

use neotape_core::plan::{MAX_RDEV_COMPONENT, PlanDeviceNumber, PlanEntry, PlanKind, PlanTimestamp};
use thiserror::Error;

/// Standard tar/USTAR block size in bytes.
pub const TAR_BLOCK_SIZE: usize = 512;
/// Standard tar end-of-archive marker length (two zero blocks).
pub const TAR_EOA_SIZE: usize = 1024;
/// Maximum value representable in a 7-digit USTAR octal field (`2_097_151`).
const USTAR_MAX_7OCT: u32 = 0o07_777_777;
/// Maximum value representable in an 11-digit USTAR octal field (`8_589_934_591`, ~8 GiB).
const USTAR_MAX_11OCT: u64 = 0o77_777_777_777;
/// Deterministic, PID-free USTAR name for every PAX extended header block.
const PAX_EXTENDED_HEADER_NAME: &[u8] = b"PaxHeaders/entry";

/// Entry metadata consumed by the NeoTape PAX encoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaxEntryMeta {
    pub path: Vec<u8>,
    pub kind: PlanKind,
    pub mode: u16,
    pub size: u64,
    pub mtime: Option<PlanTimestamp>,
    pub uid: Option<u32>,
    pub uname: Vec<u8>,
    pub gid: Option<u32>,
    pub gname: Vec<u8>,
    pub link_target: Option<Vec<u8>>,
    pub rdev: Option<PlanDeviceNumber>,
}

impl From<&PlanEntry> for PaxEntryMeta {
    fn from(entry: &PlanEntry) -> Self {
        Self {
            path: entry.path.clone(),
            kind: entry.kind,
            mode: entry.mode,
            size: entry.size,
            mtime: entry.mtime,
            uid: entry.uid,
            uname: entry.uname.clone(),
            gid: entry.gid,
            gname: entry.gname.clone(),
            link_target: entry.link_target.clone(),
            rdev: entry.rdev,
        }
    }
}

/// Errors produced when validating or writing PAX entries.
#[derive(Debug, Error)]
pub enum PaxCodecError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid PAX entry metadata: {0}")]
    InvalidMeta(&'static str),
    #[error("content byte count {actual} does not match declared entry size {expected}")]
    SizeMismatch { expected: u64, actual: u64 },
}

fn is_ustar_ascii(bytes: &[u8]) -> bool {
    bytes.iter().all(|&b| (0x01..=0x7f).contains(&b))
}

fn split_ustar_path(path: &[u8]) -> (&[u8], &[u8], bool) {
    if is_ustar_ascii(path) {
        if path.len() <= 100 {
            return (&[], path, false);
        }
        // Largest slash index `i` with `1 <= i <= 155` and `1 <= path.len() - i - 1 <= 100`.
        let max_i = 155.min(path.len().saturating_sub(2));
        for i in (1..=max_i).rev() {
            if path[i] == b'/' {
                let tail_len = path.len() - i - 1;
                if (1..=100).contains(&tail_len) {
                    return (&path[..i], &path[i + 1..], false);
                }
            }
        }
    }
    let fallback_len = path.len().min(100);
    (&[], &path[..fallback_len], true)
}

/// Format a nanosecond timestamp into its canonical PAX decimal string per `09-plan-metadata.md`.
///
/// Uses `(sec + 1).unsigned_abs()` for negative sub-second timestamps so `i64::MIN` never overflows.
#[must_use]
pub fn format_pax_mtime(ts: PlanTimestamp) -> String {
    if ts.nsec == 0 {
        return ts.sec.to_string();
    }
    if ts.sec >= 0 {
        let frac = format!("{:09}", ts.nsec);
        let trimmed = frac.trim_end_matches('0');
        return format!("{}.{trimmed}", ts.sec);
    }
    let abs_sec = (ts.sec + 1).unsigned_abs();
    let frac = format!("{:09}", 1_000_000_000 - ts.nsec);
    let trimmed = frac.trim_end_matches('0');
    format!("-{abs_sec}.{trimmed}")
}

/// Encode one PAX extended header record: `<len> <key>=<value>\n`.
#[must_use]
pub fn encode_pax_record(key: &[u8], value: &[u8]) -> Vec<u8> {
    // tail = " " + key + "=" + value + "\n"
    let tail_len = 1 + key.len() + 1 + value.len() + 1;
    let mut digits = 1usize;
    let total = loop {
        let candidate = digits + tail_len;
        let actual_digits = decimal_len(candidate);
        if actual_digits == digits {
            break candidate;
        }
        digits = actual_digits;
    };

    let mut out = Vec::with_capacity(total);
    let _ = write!(&mut out, "{total}");
    out.push(b' ');
    out.extend_from_slice(key);
    out.push(b'=');
    out.extend_from_slice(value);
    out.push(b'\n');
    debug_assert_eq!(out.len(), total);
    out
}

fn decimal_len(mut n: usize) -> usize {
    let mut len = 1;
    while n >= 10 {
        n /= 10;
        len += 1;
    }
    len
}

fn write_octal_7(dst: &mut [u8], value: u32) {
    debug_assert_eq!(dst.len(), 8);
    let s = format!("{value:07o}\0");
    dst.copy_from_slice(s.as_bytes());
}

fn write_octal_11(dst: &mut [u8], value: u64) {
    debug_assert_eq!(dst.len(), 12);
    let s = format!("{value:011o}\0");
    dst.copy_from_slice(s.as_bytes());
}

struct UstarFields<'a> {
    name: &'a [u8],
    mode: u16,
    uid: u32,
    gid: u32,
    size: u64,
    mtime_oct: u64,
    typeflag: u8,
    linkname: &'a [u8],
    uname: &'a [u8],
    gname: &'a [u8],
    devmajor: Option<u32>,
    devminor: Option<u32>,
    prefix: &'a [u8],
}

fn build_ustar_block(f: &UstarFields<'_>) -> [u8; TAR_BLOCK_SIZE] {
    let mut blk = [0u8; TAR_BLOCK_SIZE];
    blk[0..f.name.len()].copy_from_slice(f.name);
    write_octal_7(&mut blk[100..108], u32::from(f.mode & 0o7777));
    write_octal_7(&mut blk[108..116], f.uid);
    write_octal_7(&mut blk[116..124], f.gid);
    write_octal_11(&mut blk[124..136], f.size);
    write_octal_11(&mut blk[136..148], f.mtime_oct);
    blk[148..156].fill(b' ');
    blk[156] = f.typeflag;
    blk[157..157 + f.linkname.len()].copy_from_slice(f.linkname);
    blk[257..263].copy_from_slice(b"ustar\0");
    blk[263..265].copy_from_slice(b"00");
    blk[265..265 + f.uname.len()].copy_from_slice(f.uname);
    blk[297..297 + f.gname.len()].copy_from_slice(f.gname);
    if let Some(maj) = f.devmajor {
        write_octal_7(&mut blk[329..337], maj);
    }
    if let Some(min) = f.devminor {
        write_octal_7(&mut blk[337..345], min);
    }
    blk[345..345 + f.prefix.len()].copy_from_slice(f.prefix);

    let chksum: u32 = blk.iter().map(|&b| u32::from(b)).sum();
    let chk_str = format!("{chksum:06o}\0 ");
    blk[148..156].copy_from_slice(chk_str.as_bytes());
    blk
}

fn validate_meta(meta: &PaxEntryMeta) -> Result<(), PaxCodecError> {
    if meta.path.is_empty() || meta.path[0] == b'/' || meta.path.contains(&0) {
        return Err(PaxCodecError::InvalidMeta(
            "path must be non-empty, relative, and NUL-free",
        ));
    }
    if meta.uname.contains(&0) || meta.gname.contains(&0) {
        return Err(PaxCodecError::InvalidMeta("uname/gname must not contain NUL"));
    }
    if meta.kind != PlanKind::Regular && meta.size != 0 {
        return Err(PaxCodecError::InvalidMeta(
            "non-regular entry must have size 0",
        ));
    }
    if let Some(ts) = meta.mtime
        && ts.nsec > 999_999_999
    {
        return Err(PaxCodecError::InvalidMeta("mtime nsec exceeds 999_999_999"));
    }
    let needs_link = matches!(meta.kind, PlanKind::Hardlink | PlanKind::Symlink);
    match (needs_link, &meta.link_target) {
        (true, Some(t)) if !t.is_empty() && !t.contains(&0) => {}
        (true, _) => {
            return Err(PaxCodecError::InvalidMeta(
                "hardlink/symlink requires non-empty NUL-free link_target",
            ));
        }
        (false, Some(_)) => {
            return Err(PaxCodecError::InvalidMeta(
                "link_target only allowed on hardlink or symlink",
            ));
        }
        (false, None) => {}
    }
    let needs_rdev = matches!(meta.kind, PlanKind::CharDevice | PlanKind::BlockDevice);
    match (needs_rdev, meta.rdev) {
        (true, Some(d)) if d.major <= MAX_RDEV_COMPONENT && d.minor <= MAX_RDEV_COMPONENT => {}
        (true, _) => {
            return Err(PaxCodecError::InvalidMeta(
                "device entry requires rdev within 0..=0o7777777",
            ));
        }
        (false, Some(_)) => {
            return Err(PaxCodecError::InvalidMeta(
                "rdev only allowed on char or block device",
            ));
        }
        (false, None) => {}
    }
    Ok(())
}

struct PaxExtendedFields<'a> {
    sparse_name: Option<&'a [u8]>,
    sparse_realsize: Option<String>,
    path: Option<&'a [u8]>,
    linkpath: Option<&'a [u8]>,
    uid: Option<String>,
    gid: Option<String>,
    size: Option<String>,
    mtime: Option<String>,
    uname: Option<&'a [u8]>,
    gname: Option<&'a [u8]>,
}

impl PaxExtendedFields<'_> {
    fn is_empty(&self) -> bool {
        self.sparse_name.is_none()
            && self.sparse_realsize.is_none()
            && self.path.is_none()
            && self.linkpath.is_none()
            && self.uid.is_none()
            && self.gid.is_none()
            && self.size.is_none()
            && self.mtime.is_none()
            && self.uname.is_none()
            && self.gname.is_none()
    }
}

fn encode_pax_extended_header(meta: &PaxEntryMeta, ext: &PaxExtendedFields<'_>) -> Vec<u8> {
    let needs_binary = std::str::from_utf8(&meta.path).is_err()
        || meta
            .link_target
            .as_deref()
            .is_some_and(|t| std::str::from_utf8(t).is_err())
        || std::str::from_utf8(&meta.uname).is_err()
        || std::str::from_utf8(&meta.gname).is_err();

    // Canonical keyword order per 09-plan-metadata.md:
    // hdrcharset, GNU.sparse.major, GNU.sparse.minor, GNU.sparse.name, GNU.sparse.realsize,
    // gid, gname, linkpath, mtime, path, size, uid, uname.
    let mut payload = Vec::new();
    if needs_binary {
        payload.extend_from_slice(&encode_pax_record(b"hdrcharset", b"BINARY"));
    }
    if let (Some(sname), Some(srealsize)) = (ext.sparse_name, &ext.sparse_realsize) {
        payload.extend_from_slice(&encode_pax_record(b"GNU.sparse.major", b"1"));
        payload.extend_from_slice(&encode_pax_record(b"GNU.sparse.minor", b"0"));
        payload.extend_from_slice(&encode_pax_record(b"GNU.sparse.name", sname));
        payload.extend_from_slice(&encode_pax_record(b"GNU.sparse.realsize", srealsize.as_bytes()));
    }
    if let Some(ref v) = ext.gid {
        payload.extend_from_slice(&encode_pax_record(b"gid", v.as_bytes()));
    }
    if let Some(v) = ext.gname {
        payload.extend_from_slice(&encode_pax_record(b"gname", v));
    }
    if let Some(v) = ext.linkpath {
        payload.extend_from_slice(&encode_pax_record(b"linkpath", v));
    }
    if let Some(ref v) = ext.mtime {
        payload.extend_from_slice(&encode_pax_record(b"mtime", v.as_bytes()));
    }
    if let Some(v) = ext.path {
        payload.extend_from_slice(&encode_pax_record(b"path", v));
    }
    if let Some(ref v) = ext.size {
        payload.extend_from_slice(&encode_pax_record(b"size", v.as_bytes()));
    }
    if let Some(ref v) = ext.uid {
        payload.extend_from_slice(&encode_pax_record(b"uid", v.as_bytes()));
    }
    if let Some(v) = ext.uname {
        payload.extend_from_slice(&encode_pax_record(b"uname", v));
    }

    let pax_len = u64::try_from(payload.len()).expect("usize fits in u64");
    let x_hdr = build_ustar_block(&UstarFields {
        name: PAX_EXTENDED_HEADER_NAME,
        mode: 0o644,
        uid: 0,
        gid: 0,
        size: pax_len,
        mtime_oct: 0,
        typeflag: b'x',
        linkname: &[],
        uname: &[],
        gname: &[],
        devmajor: None,
        devminor: None,
        prefix: &[],
    });

    let rem = payload.len() % TAR_BLOCK_SIZE;
    let pad = if rem == 0 { 0 } else { TAR_BLOCK_SIZE - rem };
    let mut out = Vec::with_capacity(TAR_BLOCK_SIZE + payload.len() + pad);
    out.extend_from_slice(&x_hdr);
    out.extend_from_slice(&payload);
    out.resize(out.len() + pad, 0);
    out
}

fn split_ustar_id(id: Option<u32>) -> (u32, Option<String>) {
    match id {
        None => (0, None),
        Some(v) if v <= USTAR_MAX_7OCT => (v, None),
        Some(v) => (0, Some(v.to_string())),
    }
}

fn split_ustar_name_field(field: &[u8]) -> (&[u8], Option<&[u8]>) {
    if field.is_empty() {
        (&[], None)
    } else if is_ustar_ascii(field) && field.len() <= 31 {
        (field, None)
    } else {
        (&field[..field.len().min(31)], Some(field))
    }
}

fn encode_mtime_field(mtime: Option<PlanTimestamp>) -> (u64, Option<String>) {
    match mtime {
        None => (0, None),
        Some(ts) => {
            let in_ustar_sec = ts.sec >= 0 && ts.sec.cast_unsigned() <= USTAR_MAX_11OCT;
            if in_ustar_sec && ts.nsec == 0 {
                (ts.sec.cast_unsigned(), None)
            } else {
                let fallback = if in_ustar_sec {
                    ts.sec.cast_unsigned()
                } else {
                    0
                };
                (fallback, Some(format_pax_mtime(ts)))
            }
        }
    }
}

fn build_sparse_ustar_name(path: &[u8]) -> Vec<u8> {
    let base = path
        .rsplit(|&b| b == b'/')
        .find(|s| !s.is_empty())
        .unwrap_or(b"file");
    let mut name = Vec::with_capacity(100);
    name.extend_from_slice(b"GNUSparseFile.0/");
    let avail = 100usize.saturating_sub(name.len());
    name.extend_from_slice(&base[..base.len().min(avail)]);
    name
}

/// Encode the complete header sequence for one entry: optional 512B-padded PAX `'x'`
/// extended header followed by the 512B USTAR header.
pub fn encode_entry_header(meta: &PaxEntryMeta) -> Result<Vec<u8>, PaxCodecError> {
    validate_meta(meta)?;

    let typeflag = match meta.kind {
        PlanKind::Regular => b'0',
        PlanKind::Hardlink => b'1',
        PlanKind::Symlink => b'2',
        PlanKind::CharDevice => b'3',
        PlanKind::BlockDevice => b'4',
        PlanKind::Directory => b'5',
        PlanKind::Fifo => b'6',
    };

    let (prefix, entry_name, need_pax_path) = split_ustar_path(&meta.path);
    let (link_field, pax_linkpath): (&[u8], Option<&[u8]>) = match meta.link_target.as_deref() {
        Some(target) if is_ustar_ascii(target) && target.len() <= 100 => (target, None),
        Some(target) => (&target[..target.len().min(100)], Some(target)),
        None => (&[], None),
    };
    let (owner_uid, pax_owner_uid) = split_ustar_id(meta.uid);
    let (group_gid, pax_group_gid) = split_ustar_id(meta.gid);
    let (owner_name, pax_owner_name) = split_ustar_name_field(&meta.uname);
    let (group_name, pax_group_name) = split_ustar_name_field(&meta.gname);

    let (size_field, pax_size) = if meta.kind == PlanKind::Regular {
        if meta.size <= USTAR_MAX_11OCT {
            (meta.size, None)
        } else {
            (0, Some(meta.size.to_string()))
        }
    } else {
        (0, None)
    };

    let (mtime_field, pax_mtime) = encode_mtime_field(meta.mtime);

    let ext = PaxExtendedFields {
        sparse_name: None,
        sparse_realsize: None,
        path: need_pax_path.then_some(meta.path.as_slice()),
        linkpath: pax_linkpath,
        uid: pax_owner_uid,
        gid: pax_group_gid,
        size: pax_size,
        mtime: pax_mtime,
        uname: pax_owner_name,
        gname: pax_group_name,
    };

    let mut out = if ext.is_empty() {
        Vec::with_capacity(TAR_BLOCK_SIZE)
    } else {
        encode_pax_extended_header(meta, &ext)
    };

    let (devmajor, devminor) = match meta.rdev {
        Some(d) => (Some(d.major), Some(d.minor)),
        None => (None, None),
    };
    let ustar = build_ustar_block(&UstarFields {
        name: entry_name,
        mode: meta.mode,
        uid: owner_uid,
        gid: group_gid,
        size: size_field,
        mtime_oct: mtime_field,
        typeflag,
        linkname: link_field,
        uname: owner_name,
        gname: group_name,
        devmajor,
        devminor,
        prefix,
    });
    out.extend_from_slice(&ustar);
    Ok(out)
}

/// Encode a POSIX PAX `GNU.sparse` 1.0 header sequence (512B-padded PAX `'x'` header followed
/// by the 512B USTAR header with deterministic `GNUSparseFile.0/<basename>` placeholder).
///
/// `encoded_payload_size` is the total byte length of the 512B-padded ASCII sparse map plus
/// all concatenated segment payload bytes (before final 512B tar entry padding).
pub fn encode_sparse_entry_header(
    meta: &PaxEntryMeta,
    encoded_payload_size: u64,
) -> Result<Vec<u8>, PaxCodecError> {
    validate_meta(meta)?;
    if meta.kind != PlanKind::Regular {
        return Err(PaxCodecError::InvalidMeta(
            "GNU.sparse 1.0 encoding is only valid for regular files",
        ));
    }

    let placeholder = build_sparse_ustar_name(&meta.path);
    let (owner_uid, pax_owner_uid) = split_ustar_id(meta.uid);
    let (group_gid, pax_group_gid) = split_ustar_id(meta.gid);
    let (owner_name, pax_owner_name) = split_ustar_name_field(&meta.uname);
    let (group_name, pax_group_name) = split_ustar_name_field(&meta.gname);
    let (size_field, pax_size) = if encoded_payload_size <= USTAR_MAX_11OCT {
        (encoded_payload_size, None)
    } else {
        (0, Some(encoded_payload_size.to_string()))
    };
    let (mtime_field, pax_mtime) = encode_mtime_field(meta.mtime);

    let ext = PaxExtendedFields {
        sparse_name: Some(meta.path.as_slice()),
        sparse_realsize: Some(meta.size.to_string()),
        path: None,
        linkpath: None,
        uid: pax_owner_uid,
        gid: pax_group_gid,
        size: pax_size,
        mtime: pax_mtime,
        uname: pax_owner_name,
        gname: pax_group_name,
    };

    let mut out = encode_pax_extended_header(meta, &ext);
    let ustar = build_ustar_block(&UstarFields {
        name: &placeholder,
        mode: meta.mode,
        uid: owner_uid,
        gid: group_gid,
        size: size_field,
        mtime_oct: mtime_field,
        typeflag: b'0',
        linkname: &[],
        uname: owner_name,
        gname: group_name,
        devmajor: None,
        devminor: None,
        prefix: &[],
    });
    out.extend_from_slice(&ustar);
    Ok(out)
}

/// Write trailing zero padding to align `payload_bytes` to a 512-byte boundary.
pub fn write_block_padding<W: Write>(
    payload_bytes: u64,
    writer: &mut W,
) -> Result<usize, PaxCodecError> {
    let rem = usize::try_from(payload_bytes % (TAR_BLOCK_SIZE as u64)).expect("< 512 fits usize");
    if rem == 0 {
        return Ok(0);
    }
    let pad = TAR_BLOCK_SIZE - rem;
    let zeroes = [0u8; TAR_BLOCK_SIZE];
    writer.write_all(&zeroes[..pad])?;
    Ok(pad)
}

/// Write a complete entry (header + in-memory content + 512-byte padding).
pub fn write_entry_bytes<W: Write>(
    meta: &PaxEntryMeta,
    content: &[u8],
    writer: &mut W,
) -> Result<u64, PaxCodecError> {
    let actual = u64::try_from(content.len()).expect("usize fits in u64");
    if actual != meta.size {
        return Err(PaxCodecError::SizeMismatch {
            expected: meta.size,
            actual,
        });
    }
    let hdr = encode_entry_header(meta)?;
    writer.write_all(&hdr)?;
    if !content.is_empty() {
        writer.write_all(content)?;
    }
    let pad = write_block_padding(actual, writer)?;
    Ok(u64::try_from(hdr.len()).expect("fits u64") + actual + u64::try_from(pad).expect("fits u64"))
}

/// Stream a regular-file entry (header + exact `meta.size` bytes from `reader` + 512B padding).
pub fn write_entry_stream<R: Read, W: Write>(
    meta: &PaxEntryMeta,
    reader: &mut R,
    writer: &mut W,
) -> Result<u64, PaxCodecError> {
    let hdr = encode_entry_header(meta)?;
    writer.write_all(&hdr)?;
    let mut copied = 0u64;
    if meta.size > 0 {
        let mut buf = vec![0u8; 64 * 1024];
        while copied < meta.size {
            let remaining = meta.size - copied;
            let want = usize::try_from(remaining.min(buf.len() as u64)).expect("<= 64 KiB");
            let n = reader.read(&mut buf[..want])?;
            if n == 0 {
                return Err(PaxCodecError::SizeMismatch {
                    expected: meta.size,
                    actual: copied,
                });
            }
            writer.write_all(&buf[..n])?;
            copied += u64::try_from(n).expect("fits u64");
        }
    }
    let pad = write_block_padding(copied, writer)?;
    Ok(u64::try_from(hdr.len()).expect("fits u64") + copied + u64::try_from(pad).expect("fits u64"))
}

/// Write the 1024-byte zero tar end-of-archive marker (only at the end of the final slice).
pub fn write_eoa_marker<W: Write>(writer: &mut W) -> Result<usize, PaxCodecError> {
    const EOA: [u8; TAR_EOA_SIZE] = [0u8; TAR_EOA_SIZE];
    writer.write_all(&EOA)?;
    Ok(TAR_EOA_SIZE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pax_record_length_carry_boundaries() {
        // 9 -> 10 boundary: key="a" (1B), " a=" (3B) + "\n" (1B) = 4B tail.
        assert_eq!(encode_pax_record(b"a", b"1234"), b"9 a=1234\n");
        assert_eq!(encode_pax_record(b"a", b"12345"), b"11 a=12345\n");

        // 99 -> 100 boundary: key="path" (4B) -> tail = 7 + len(val).
        let two_digit = encode_pax_record(b"path", &[b'x'; 90]);
        assert_eq!(two_digit.len(), 99);
        assert!(two_digit.starts_with(b"99 path="));

        let three_digit_min = encode_pax_record(b"path", &[b'x'; 91]);
        assert_eq!(three_digit_min.len(), 101);
        assert!(three_digit_min.starts_with(b"101 path="));

        // 999 -> 1000 boundary.
        let three_digit_max = encode_pax_record(b"path", &[b'x'; 989]);
        assert_eq!(three_digit_max.len(), 999);
        assert!(three_digit_max.starts_with(b"999 path="));

        let four_digit_min = encode_pax_record(b"path", &[b'x'; 990]);
        assert_eq!(four_digit_min.len(), 1001);
        assert!(four_digit_min.starts_with(b"1001 path="));
    }

    #[test]
    fn pax_mtime_handles_negative_subsec_and_i64_min() {
        assert_eq!(
            format_pax_mtime(PlanTimestamp { sec: -1, nsec: 250_000_000 }),
            "-0.75"
        );
        assert_eq!(
            format_pax_mtime(PlanTimestamp { sec: -2, nsec: 750_000_000 }),
            "-1.25"
        );
        assert_eq!(
            format_pax_mtime(PlanTimestamp { sec: -2, nsec: 0 }),
            "-2"
        );
        assert_eq!(
            format_pax_mtime(PlanTimestamp { sec: i64::MIN, nsec: 0 }),
            "-9223372036854775808"
        );
        assert_eq!(
            format_pax_mtime(PlanTimestamp { sec: i64::MIN, nsec: 500_000_000 }),
            "-9223372036854775807.5"
        );
    }
}
