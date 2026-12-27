//! Streaming Plan v1 metadata parser and serializer (`docs/spec/09-plan-metadata.md`).

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;

use thiserror::Error;

use crate::common::{CREATED_UTC_UNSPECIFIED, is_lower_hex};
use crate::format::{Hash, encode_archive_name};

/// Mandatory first record of every Plan v1 stream.
pub const PLAN_VERSION_HEADER: &[u8] = b"/neotape-plan/1";
/// Default per-slice hardlink-target metadata memory budget (256 MiB).
pub const DEFAULT_METADATA_BUFFER_BYTES: usize = 256 * 1024 * 1024;
/// Maximum allowed `<rdev>` major or minor value (`0o7777777`, matching USTAR octal).
pub const MAX_RDEV_COMPONENT: u32 = 0o07_777_777;
/// Overhead charged per tracked hardlink-target path entry.
const HARDLINK_ENTRY_OVERHEAD_BYTES: usize = 128;

/// Entry kind character (`f`, `h`, `d`, `l`, `c`, `b`, `p`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlanKind {
    Regular,
    Hardlink,
    Directory,
    Symlink,
    CharDevice,
    BlockDevice,
    Fifo,
}

impl PlanKind {
    #[must_use]
    pub fn as_byte(self) -> u8 {
        match self {
            Self::Regular => b'f',
            Self::Hardlink => b'h',
            Self::Directory => b'd',
            Self::Symlink => b'l',
            Self::CharDevice => b'c',
            Self::BlockDevice => b'b',
            Self::Fifo => b'p',
        }
    }

    pub fn from_byte(b: u8) -> Result<Self, PlanError> {
        match b {
            b'f' => Ok(Self::Regular),
            b'h' => Ok(Self::Hardlink),
            b'd' => Ok(Self::Directory),
            b'l' => Ok(Self::Symlink),
            b'c' => Ok(Self::CharDevice),
            b'b' => Ok(Self::BlockDevice),
            b'p' => Ok(Self::Fifo),
            other => Err(PlanError::InvalidKind(other)),
        }
    }
}

/// Nanosecond modification timestamp (`<sec>` + forward `0..=999_999_999` `<nsec>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanTimestamp {
    pub sec: i64,
    pub nsec: u32,
}

/// Device major/minor pair (`0..=2_097_151` each).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanDeviceNumber {
    pub major: u32,
    pub minor: u32,
}

/// Leading Plan v1 stream header fields (`archive_name`, `created_utc`, `chdir`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlanHeader {
    pub archive_name: Option<String>,
    pub created_utc: Option<i64>,
    pub chdir: Option<Vec<u8>>,
}

/// One parsed main entry record plus its `l` / `k` sub-entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanEntry {
    pub slice: u64,
    pub file_num: u64,
    pub kind: PlanKind,
    pub mode: u16,
    pub size: u64,
    pub mtime: Option<PlanTimestamp>,
    pub uid: Option<u32>,
    pub uname: Vec<u8>,
    pub gid: Option<u32>,
    pub gname: Vec<u8>,
    pub rdev: Option<PlanDeviceNumber>,
    pub blake3_hex: String,
    pub path: Vec<u8>,
    pub link_target: Option<Vec<u8>>,
    pub nlink: Option<u64>,
}

/// Policy when a slice's hardlink target set exceeds `metadata_buffer_bytes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardlinkBudgetPolicy {
    /// Archive-producing readers reject the plan immediately.
    Reject,
    /// Listing-only readers emit a warning and skip remaining `h` checks for this slice.
    WarnAndSkip,
}

/// Errors produced when reading or writing a Plan v1 stream.
#[derive(Debug, Error)]
pub enum PlanError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("missing or invalid Plan v1 header (expected /neotape-plan/1)")]
    InvalidVersionHeader,
    #[error("malformed record framing (missing NUL+LF terminator)")]
    BadRecordFraming,
    #[error("invalid plan header record: {0}")]
    InvalidHeaderRecord(String),
    #[error("invalid entry kind byte 0x{0:02x}")]
    InvalidKind(u8),
    #[error("invalid plan entry field: {0}")]
    InvalidField(String),
    #[error("unexpected or missing sub-entry record: {0}")]
    InvalidSubEntry(String),
    #[error("slice/file_num ordering error: {0}")]
    Ordering(String),
    #[error("hardlink target check failed: {0}")]
    HardlinkTarget(String),
    #[error("slice hardlink metadata buffer exceeded {0} bytes")]
    MetadataBufferExceeded(usize),
}

fn read_record_raw<R: BufRead>(reader: &mut R) -> Result<Option<Vec<u8>>, PlanError> {
    let mut buf = Vec::new();
    let mut saw_any = false;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            if !saw_any {
                return Ok(None);
            }
            return Err(PlanError::BadRecordFraming);
        }
        saw_any = true;
        if let Some(nul_pos) = chunk.iter().position(|&b| b == 0) {
            buf.extend_from_slice(&chunk[..nul_pos]);
            reader.consume(nul_pos + 1);
            // Must be immediately followed by '\n'.
            let next = reader.fill_buf()?;
            if next.first() != Some(&b'\n') {
                return Err(PlanError::BadRecordFraming);
            }
            reader.consume(1);
            return Ok(Some(buf));
        }
        let len = chunk.len();
        buf.extend_from_slice(chunk);
        reader.consume(len);
    }
}

fn parse_canonical_u64(raw: &[u8], name: &str, max: u64) -> Result<u64, PlanError> {
    if raw.is_empty() {
        return Err(PlanError::InvalidField(format!("empty {name}")));
    }
    if raw.len() > 1 && raw[0] == b'0' {
        return Err(PlanError::InvalidField(format!(
            "leading zero in {name}"
        )));
    }
    if !raw.iter().all(u8::is_ascii_digit) {
        return Err(PlanError::InvalidField(format!("invalid digits in {name}")));
    }
    let s = std::str::from_utf8(raw).expect("ASCII digits are valid UTF-8");
    let v: u64 = s
        .parse()
        .map_err(|_| PlanError::InvalidField(format!("out-of-range {name}")))?;
    if v > max {
        return Err(PlanError::InvalidField(format!("{name} exceeds max {max}")));
    }
    Ok(v)
}

fn parse_canonical_i64(raw: &[u8], name: &str) -> Result<i64, PlanError> {
    if raw.is_empty() || raw == b"-" || raw == b"-0" {
        return Err(PlanError::InvalidField(format!("invalid {name}")));
    }
    let digits = if raw[0] == b'-' { &raw[1..] } else { raw };
    if digits.is_empty() || (digits.len() > 1 && digits[0] == b'0') {
        return Err(PlanError::InvalidField(format!("invalid {name}")));
    }
    if !digits.iter().all(u8::is_ascii_digit) {
        return Err(PlanError::InvalidField(format!("invalid {name}")));
    }
    let s = std::str::from_utf8(raw).expect("ASCII signed digits are valid UTF-8");
    s.parse()
        .map_err(|_| PlanError::InvalidField(format!("out-of-range {name}")))
}

fn parse_mode(raw: &[u8]) -> Result<u16, PlanError> {
    if raw.is_empty() || raw.len() > 4 {
        return Err(PlanError::InvalidField("invalid mode".to_owned()));
    }
    let mut val = 0u16;
    for &b in raw {
        if !(b'0'..=b'7').contains(&b) {
            return Err(PlanError::InvalidField("invalid mode octal digit".to_owned()));
        }
        val = (val << 3) | u16::from(b - b'0');
    }
    Ok(val)
}

fn parse_timestamp(raw: &[u8]) -> Result<Option<PlanTimestamp>, PlanError> {
    if raw.is_empty() {
        return Ok(None);
    }
    if let Some(dot) = raw.iter().position(|&b| b == b'.') {
        let sec = parse_canonical_i64(&raw[..dot], "mtime")?;
        let nsec_raw = &raw[dot + 1..];
        if nsec_raw.len() != 9 || !nsec_raw.iter().all(u8::is_ascii_digit) {
            return Err(PlanError::InvalidField("invalid mtime nanoseconds".to_owned()));
        }
        let nsec_str = std::str::from_utf8(nsec_raw).expect("ASCII digits");
        let nsec: u32 = nsec_str
            .parse()
            .map_err(|_| PlanError::InvalidField("invalid mtime nanoseconds".to_owned()))?;
        Ok(Some(PlanTimestamp { sec, nsec }))
    } else {
        let sec = parse_canonical_i64(raw, "mtime")?;
        Ok(Some(PlanTimestamp { sec, nsec: 0 }))
    }
}

fn parse_rdev(raw: &[u8], kind: PlanKind) -> Result<Option<PlanDeviceNumber>, PlanError> {
    let needs = matches!(kind, PlanKind::CharDevice | PlanKind::BlockDevice);
    if !needs {
        if !raw.is_empty() {
            return Err(PlanError::InvalidField(
                "unexpected rdev for non-device entry".to_owned(),
            ));
        }
        return Ok(None);
    }
    let Some(colon) = raw.iter().position(|&b| b == b':') else {
        return Err(PlanError::InvalidField("invalid rdev (missing ':')".to_owned()));
    };
    if raw[colon + 1..].contains(&b':') {
        return Err(PlanError::InvalidField("invalid rdev (extra ':')".to_owned()));
    }
    let max = u64::from(MAX_RDEV_COMPONENT);
    let major = u32::try_from(parse_canonical_u64(&raw[..colon], "rdev major", max)?)
        .expect("<= 0o7777777 fits in u32");
    let minor = u32::try_from(parse_canonical_u64(&raw[colon + 1..], "rdev minor", max)?)
        .expect("<= 0o7777777 fits in u32");
    Ok(Some(PlanDeviceNumber { major, minor }))
}

fn parse_ext_flags(raw: &[u8], kind: PlanKind) -> Result<(bool, bool), PlanError> {
    let (has_l, has_k) = match raw {
        b"" => (false, false),
        b"l" => (true, false),
        b"k" => (false, true),
        b"lk" => (true, true),
        _ => {
            return Err(PlanError::InvalidField(
                "invalid, duplicate, or out-of-order <ext> flags (allowed subset of lk)".to_owned(),
            ));
        }
    };
    let needs_l = matches!(kind, PlanKind::Hardlink | PlanKind::Symlink);
    if has_l != needs_l {
        return Err(PlanError::InvalidField(
            "<ext> 'l' must be set if and only if kind is h or l".to_owned(),
        ));
    }
    if has_k && matches!(kind, PlanKind::Hardlink | PlanKind::Directory) {
        return Err(PlanError::InvalidField(
            "<ext> 'k' is prohibited on hardlink and directory entries".to_owned(),
        ));
    }
    Ok((has_l, has_k))
}

/// Streaming Plan v1 reader with bounded per-slice hardlink target validation.
#[derive(Debug)]
pub struct PlanReader<R: BufRead> {
    reader: R,
    header: PlanHeader,
    pending_first_entry: Option<Vec<u8>>,
    started_entries: bool,
    current_slice: u64,
    next_file_num: u64,
    hardlink_targets: HashSet<Vec<u8>>,
    hardlink_bytes: usize,
    hardlink_budget_bytes: usize,
    hardlink_policy: HardlinkBudgetPolicy,
    hardlink_check_disabled_for_slice: bool,
    warnings: Vec<String>,
}

impl<R: BufRead> PlanReader<R> {
    /// Open a Plan v1 stream, reading and validating its version and optional header records.
    pub fn open(
        mut reader: R,
        hardlink_budget_bytes: usize,
        hardlink_policy: HardlinkBudgetPolicy,
    ) -> Result<Self, PlanError> {
        let Some(first) = read_record_raw(&mut reader)? else {
            return Err(PlanError::InvalidVersionHeader);
        };
        if first != PLAN_VERSION_HEADER {
            return Err(PlanError::InvalidVersionHeader);
        }

        let mut header = PlanHeader::default();
        // Stage order: 0 = after version, 1 = after archive_name, 2 = after created_utc, 3 = after chdir.
        let mut stage = 0u8;
        let mut pending_first_entry = None;

        while let Some(rec) = read_record_raw(&mut reader)? {
            if let Some(rest) = rec.strip_prefix(b"/archive_name/") {
                if stage >= 1 {
                    return Err(PlanError::InvalidHeaderRecord(
                        "duplicate or out-of-order /archive_name/".to_owned(),
                    ));
                }
                if rest.is_empty() {
                    return Err(PlanError::InvalidHeaderRecord(
                        "empty /archive_name/ must be omitted".to_owned(),
                    ));
                }
                let name = std::str::from_utf8(rest).map_err(|_| {
                    PlanError::InvalidHeaderRecord("/archive_name/ must be valid UTF-8".to_owned())
                })?;
                encode_archive_name(name).map_err(|e| {
                    PlanError::InvalidHeaderRecord(format!("invalid /archive_name/: {e}"))
                })?;
                header.archive_name = Some(name.to_owned());
                stage = 1;
            } else if let Some(rest) = rec.strip_prefix(b"/created_utc/") {
                if stage >= 2 {
                    return Err(PlanError::InvalidHeaderRecord(
                        "duplicate or out-of-order /created_utc/".to_owned(),
                    ));
                }
                let sec = parse_canonical_i64(rest, "created_utc")?;
                if sec == CREATED_UTC_UNSPECIFIED {
                    return Err(PlanError::InvalidHeaderRecord(
                        "/created_utc/ must not encode -2^63".to_owned(),
                    ));
                }
                header.created_utc = Some(sec);
                stage = 2;
            } else if let Some(rest) = rec.strip_prefix(b"/chdir/") {
                if stage >= 3 {
                    return Err(PlanError::InvalidHeaderRecord(
                        "duplicate or out-of-order /chdir/".to_owned(),
                    ));
                }
                if rest.is_empty() {
                    return Err(PlanError::InvalidHeaderRecord(
                        "empty /chdir/ path".to_owned(),
                    ));
                }
                header.chdir = Some(rest.to_vec());
                stage = 3;
            } else {
                pending_first_entry = Some(rec);
                break;
            }
        }

        Ok(Self {
            reader,
            header,
            pending_first_entry,
            started_entries: false,
            current_slice: 0,
            next_file_num: 0,
            hardlink_targets: HashSet::new(),
            hardlink_bytes: 0,
            hardlink_budget_bytes,
            hardlink_policy,
            hardlink_check_disabled_for_slice: false,
            warnings: Vec::new(),
        })
    }

    #[must_use]
    pub fn header(&self) -> &PlanHeader {
        &self.header
    }

    pub fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    fn advance_entry_order(&mut self, slice: u64, file_num: u64) -> Result<(), PlanError> {
        if slice == 0 || file_num == 0 {
            return Err(PlanError::Ordering(format!(
                "plan slice and file_num are 1-based, got slice={slice}, file_num={file_num}"
            )));
        }
        if !self.started_entries {
            if slice != 1 || file_num != 1 {
                return Err(PlanError::Ordering(format!(
                    "first entry must be slice=1, file_num=1, got slice={slice}, file_num={file_num}"
                )));
            }
            self.started_entries = true;
            self.current_slice = 1;
            self.next_file_num = 2;
            return Ok(());
        }
        if slice == self.current_slice {
            if file_num != self.next_file_num {
                return Err(PlanError::Ordering(format!(
                    "expected file_num={}, got {file_num} in slice {slice}",
                    self.next_file_num
                )));
            }
            self.next_file_num += 1;
            return Ok(());
        }
        if slice == self.current_slice + 1 && file_num == 1 {
            self.current_slice = slice;
            self.next_file_num = 2;
            self.hardlink_targets.clear();
            self.hardlink_bytes = 0;
            self.hardlink_check_disabled_for_slice = false;
            return Ok(());
        }
        Err(PlanError::Ordering(format!(
            "invalid slice/file_num transition from ({}, {}) to ({slice}, {file_num})",
            self.current_slice, self.next_file_num
        )))
    }

    fn read_sub_entries(
        &mut self,
        has_l: bool,
        has_k: bool,
    ) -> Result<(Option<Vec<u8>>, Option<u64>), PlanError> {
        let link_target = if has_l {
            let sub = read_record_raw(&mut self.reader)?.ok_or_else(|| {
                PlanError::InvalidSubEntry("unexpected EOF before /link/ sub-entry".to_owned())
            })?;
            let target = sub.strip_prefix(b"/link/").ok_or_else(|| {
                PlanError::InvalidSubEntry("expected /link/ sub-entry record".to_owned())
            })?;
            if target.is_empty() {
                return Err(PlanError::InvalidSubEntry(
                    "empty /link/ target path".to_owned(),
                ));
            }
            Some(target.to_vec())
        } else {
            None
        };

        let nlink = if has_k {
            let sub = read_record_raw(&mut self.reader)?.ok_or_else(|| {
                PlanError::InvalidSubEntry("unexpected EOF before /nlink/ sub-entry".to_owned())
            })?;
            let count_raw = sub.strip_prefix(b"/nlink/").ok_or_else(|| {
                PlanError::InvalidSubEntry("expected /nlink/ sub-entry record".to_owned())
            })?;
            let count = parse_canonical_u64(count_raw, "nlink", u64::MAX)?;
            if count < 2 {
                return Err(PlanError::InvalidSubEntry(
                    "/nlink/ count must be >= 2".to_owned(),
                ));
            }
            Some(count)
        } else {
            None
        };
        Ok((link_target, nlink))
    }

    fn track_hardlinks(
        &mut self,
        kind: PlanKind,
        filepath: &[u8],
        link_target: Option<&Vec<u8>>,
        has_k: bool,
    ) -> Result<(), PlanError> {
        if kind == PlanKind::Hardlink && !self.hardlink_check_disabled_for_slice {
            let target = link_target.expect("hardlink always has /link/ target");
            if !self.hardlink_targets.contains(target) {
                return Err(PlanError::HardlinkTarget(
                    "hardlink target not seen earlier in current slice with /nlink/".to_owned(),
                ));
            }
        }
        if has_k && !self.hardlink_check_disabled_for_slice {
            let entry_cost = filepath.len().saturating_add(HARDLINK_ENTRY_OVERHEAD_BYTES);
            let would_exceed = !self.hardlink_targets.is_empty()
                && self.hardlink_bytes.saturating_add(entry_cost) > self.hardlink_budget_bytes;
            if would_exceed {
                match self.hardlink_policy {
                    HardlinkBudgetPolicy::Reject => {
                        return Err(PlanError::MetadataBufferExceeded(
                            self.hardlink_budget_bytes,
                        ));
                    }
                    HardlinkBudgetPolicy::WarnAndSkip => {
                        self.hardlink_check_disabled_for_slice = true;
                        self.hardlink_targets.clear();
                        self.hardlink_bytes = 0;
                        self.warnings.push(format!(
                            "slice {} exceeded metadata buffer limit ({} bytes); skipping remaining hardlink target checks in this slice",
                            self.current_slice, self.hardlink_budget_bytes
                        ));
                    }
                }
            } else if self.hardlink_targets.insert(filepath.to_vec()) {
                self.hardlink_bytes = self.hardlink_bytes.saturating_add(entry_cost);
            }
        }
        Ok(())
    }

    /// Read and validate the next main entry (together with its `l` / `k` sub-entries).
    pub fn next_entry(&mut self) -> Result<Option<PlanEntry>, PlanError> {
        let rec = match self.pending_first_entry.take() {
            Some(r) => r,
            None => match read_record_raw(&mut self.reader)? {
                Some(r) => r,
                None => return Ok(None),
            },
        };

        let Some(body) = rec.strip_prefix(b"/") else {
            return Err(PlanError::InvalidField(
                "entry record must begin with '/'".to_owned(),
            ));
        };

        let mut fields: [&[u8]; 13] = [&[]; 13];
        let mut rest = body;
        for slot in &mut fields {
            let Some(slash) = rest.iter().position(|&b| b == b'/') else {
                return Err(PlanError::InvalidField(
                    "main entry record has fewer than 14 fields".to_owned(),
                ));
            };
            *slot = &rest[..slash];
            rest = &rest[slash + 1..];
        }
        let filepath = rest;
        if filepath.is_empty() || filepath[0] == b'/' {
            return Err(PlanError::InvalidField(
                "filepath must be non-empty and relative".to_owned(),
            ));
        }

        let slice = parse_canonical_u64(fields[0], "slice", u64::MAX)?;
        let file_num = parse_canonical_u64(fields[1], "file_num", u64::MAX)?;
        if fields[2].len() != 1 {
            return Err(PlanError::InvalidField("kind must be 1 byte".to_owned()));
        }
        let kind = PlanKind::from_byte(fields[2][0])?;
        let (has_l, has_k) = parse_ext_flags(fields[3], kind)?;
        let mode = parse_mode(fields[4])?;
        let size = parse_canonical_u64(fields[5], "size", u64::MAX)?;
        if kind != PlanKind::Regular && size != 0 {
            return Err(PlanError::InvalidField(
                "size must be 0 for non-regular entry".to_owned(),
            ));
        }
        let mtime = parse_timestamp(fields[6])?;
        let uid = if fields[7].is_empty() {
            None
        } else {
            Some(
                u32::try_from(parse_canonical_u64(fields[7], "uid", u64::from(u32::MAX))?)
                    .expect("fits in u32"),
            )
        };
        let gid = if fields[9].is_empty() {
            None
        } else {
            Some(
                u32::try_from(parse_canonical_u64(fields[9], "gid", u64::from(u32::MAX))?)
                    .expect("fits in u32"),
            )
        };
        let rdev = parse_rdev(fields[11], kind)?;
        let blake3_hex = parse_blake3_field(fields[12], kind)?;

        self.advance_entry_order(slice, file_num)?;
        let (link_target, nlink) = self.read_sub_entries(has_l, has_k)?;
        self.track_hardlinks(kind, filepath, link_target.as_ref(), has_k)?;

        Ok(Some(PlanEntry {
            slice,
            file_num,
            kind,
            mode,
            size,
            mtime,
            uid,
            uname: fields[8].to_vec(),
            gid,
            gname: fields[10].to_vec(),
            rdev,
            blake3_hex,
            path: filepath.to_vec(),
            link_target,
            nlink,
        }))
    }

    /// Consume the reader and return the underlying buffered reader.
    pub fn into_inner(self) -> R {
        self.reader
    }
}

struct PlanHashingReader<R: Read> {
    inner: R,
    hasher: blake3::Hasher,
}

impl<R: Read> Read for PlanHashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
        }
        Ok(n)
    }
}

/// Summary returned by [`validate_and_summarize_plan`].
#[derive(Debug, Clone)]
pub struct PlanValidationSummary {
    pub header: PlanHeader,
    pub hash: Hash,
    pub total_slices: u64,
    pub total_entries: u64,
    pub total_apparent_bytes: u64,
}

/// Stream-validate an entire Plan v1 file in a single pass, returning its header, BLAKE3 hash,
/// and total slice/entry/apparent-byte counts for progress and ETA reporting.
pub fn validate_and_summarize_plan(
    path: &Path,
    metadata_buffer_size: usize,
) -> Result<PlanValidationSummary, PlanError> {
    let file = File::open(path)?;
    let hr = PlanHashingReader {
        inner: file,
        hasher: blake3::Hasher::new(),
    };
    let mut reader = PlanReader::open(
        BufReader::with_capacity(256 * 1024, hr),
        metadata_buffer_size,
        HardlinkBudgetPolicy::Reject,
    )?;
    let header = reader.header().clone();
    let mut total_slices = 0u64;
    let mut total_entries = 0u64;
    let mut total_apparent_bytes = 0u64;
    while let Some(entry) = reader.next_entry()? {
        total_slices = total_slices.max(entry.slice);
        total_entries += 1;
        total_apparent_bytes = total_apparent_bytes.saturating_add(entry.size);
    }
    let hash = *reader
        .into_inner()
        .into_inner()
        .hasher
        .finalize()
        .as_bytes();
    Ok(PlanValidationSummary {
        header,
        hash,
        total_slices,
        total_entries,
        total_apparent_bytes,
    })
}

/// Stream-validate an entire Plan v1 file in a single pass and return its header and BLAKE3 hash.
pub fn validate_and_hash_plan(
    path: &Path,
    metadata_buffer_size: usize,
) -> Result<(PlanHeader, Hash), PlanError> {
    let summary = validate_and_summarize_plan(path, metadata_buffer_size)?;
    Ok((summary.header, summary.hash))
}

fn parse_blake3_field(raw: &[u8], kind: PlanKind) -> Result<String, PlanError> {
    if raw.is_empty() {
        return Ok(String::new());
    }
    if kind != PlanKind::Regular {
        return Err(PlanError::InvalidField(
            "blake3 digest permitted only on regular files".to_owned(),
        ));
    }
    let s = std::str::from_utf8(raw)
        .map_err(|_| PlanError::InvalidField("blake3 digest must be ASCII hex".to_owned()))?;
    if !is_lower_hex(s, 64) {
        return Err(PlanError::InvalidField(
            "blake3 digest must be 64 lowercase hex characters".to_owned(),
        ));
    }
    Ok(s.to_owned())
}

/// Write the Plan v1 header records (`/neotape-plan/1`, optional `/archive_name/`,
/// `/created_utc/`, `/chdir/`).
pub fn write_plan_header<W: Write>(writer: &mut W, header: &PlanHeader) -> Result<(), PlanError> {
    writer.write_all(PLAN_VERSION_HEADER)?;
    writer.write_all(b"\0\n")?;

    if let Some(ref name) = header.archive_name
        && !name.is_empty()
    {
        encode_archive_name(name)
            .map_err(|e| PlanError::InvalidHeaderRecord(format!("invalid archive_name: {e}")))?;
        writer.write_all(b"/archive_name/")?;
        writer.write_all(name.as_bytes())?;
        writer.write_all(b"\0\n")?;
    }
    if let Some(sec) = header.created_utc {
        if sec == CREATED_UTC_UNSPECIFIED {
            return Err(PlanError::InvalidHeaderRecord(
                "created_utc must be None when unspecified".to_owned(),
            ));
        }
        write!(writer, "/created_utc/{sec}")?;
        writer.write_all(b"\0\n")?;
    }
    if let Some(ref chdir) = header.chdir {
        if chdir.is_empty() || chdir.contains(&0) {
            return Err(PlanError::InvalidHeaderRecord(
                "invalid /chdir/ path".to_owned(),
            ));
        }
        writer.write_all(b"/chdir/")?;
        writer.write_all(chdir)?;
        writer.write_all(b"\0\n")?;
    }
    Ok(())
}

/// Write one Plan v1 main entry record and its `l` / `k` sub-entries.
pub fn write_plan_entry<W: Write>(writer: &mut W, entry: &PlanEntry) -> Result<(), PlanError> {
    if entry.slice == 0 || entry.file_num == 0 {
        return Err(PlanError::InvalidField(
            "plan slice and file_num must be >= 1".to_owned(),
        ));
    }
    if entry.path.is_empty() || entry.path[0] == b'/' || entry.path.contains(&0) {
        return Err(PlanError::InvalidField("invalid entry filepath".to_owned()));
    }
    if entry.uname.contains(&b'/') || entry.uname.contains(&0) {
        return Err(PlanError::InvalidField("invalid uname".to_owned()));
    }
    if entry.gname.contains(&b'/') || entry.gname.contains(&0) {
        return Err(PlanError::InvalidField("invalid gname".to_owned()));
    }
    if entry.kind != PlanKind::Regular && entry.size != 0 {
        return Err(PlanError::InvalidField(
            "non-regular entry must have size 0".to_owned(),
        ));
    }

    let has_l = entry.link_target.is_some();
    let has_k = entry.nlink.is_some();
    let ext = match (has_l, has_k) {
        (false, false) => "",
        (true, false) => "l",
        (false, true) => "k",
        (true, true) => "lk",
    };
    let _ = parse_ext_flags(ext.as_bytes(), entry.kind)?;

    let mtime_str = match entry.mtime {
        None => String::new(),
        Some(ts) if ts.nsec == 0 => ts.sec.to_string(),
        Some(ts) => {
            if ts.nsec > 999_999_999 {
                return Err(PlanError::InvalidField("mtime nsec > 999999999".to_owned()));
            }
            format!("{}.{:09}", ts.sec, ts.nsec)
        }
    };
    let uid_str = entry.uid.map_or_else(String::new, |v| v.to_string());
    let gid_str = entry.gid.map_or_else(String::new, |v| v.to_string());
    let rdev_str = match (entry.kind, entry.rdev) {
        (PlanKind::CharDevice | PlanKind::BlockDevice, Some(d)) => {
            if d.major > MAX_RDEV_COMPONENT || d.minor > MAX_RDEV_COMPONENT {
                return Err(PlanError::InvalidField("rdev exceeds 0o7777777".to_owned()));
            }
            format!("{}:{}", d.major, d.minor)
        }
        (PlanKind::CharDevice | PlanKind::BlockDevice, None) => {
            return Err(PlanError::InvalidField("device entry missing rdev".to_owned()));
        }
        (_, Some(_)) => {
            return Err(PlanError::InvalidField(
                "non-device entry must not have rdev".to_owned(),
            ));
        }
        (_, None) => String::new(),
    };
    if !entry.blake3_hex.is_empty()
        && (entry.kind != PlanKind::Regular || !is_lower_hex(&entry.blake3_hex, 64))
    {
        return Err(PlanError::InvalidField("invalid blake3 digest".to_owned()));
    }

    write!(
        writer,
        "/{}/{}/{}/{}/{:04o}/{}/{}/{}/",
        entry.slice,
        entry.file_num,
        char::from(entry.kind.as_byte()),
        ext,
        entry.mode & 0o7777,
        entry.size,
        mtime_str,
        uid_str
    )?;
    writer.write_all(&entry.uname)?;
    write!(writer, "/{gid_str}/")?;
    writer.write_all(&entry.gname)?;
    write!(writer, "/{rdev_str}/{}/", entry.blake3_hex)?;
    writer.write_all(&entry.path)?;
    writer.write_all(b"\0\n")?;

    if let Some(ref target) = entry.link_target {
        if target.is_empty() || target.contains(&0) {
            return Err(PlanError::InvalidSubEntry("invalid /link/ target".to_owned()));
        }
        writer.write_all(b"/link/")?;
        writer.write_all(target)?;
        writer.write_all(b"\0\n")?;
    }
    if let Some(count) = entry.nlink {
        if count < 2 {
            return Err(PlanError::InvalidSubEntry(
                "/nlink/ count must be >= 2".to_owned(),
            ));
        }
        write!(writer, "/nlink/{count}")?;
        writer.write_all(b"\0\n")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn plan_v1_round_trip_with_opaque_bytes_and_hardlinks() {
        let mut buf = Vec::new();
        let header = PlanHeader {
            archive_name: Some("work-2026".to_owned()),
            created_utc: Some(1_718_400_000),
            chdir: Some(b"/data/raw_\x82\xa0".to_vec()),
        };
        write_plan_header(&mut buf, &header).unwrap();

        let e0 = PlanEntry {
            slice: 1,
            file_num: 1,
            kind: PlanKind::Regular,
            mode: 0o644,
            size: 1234,
            mtime: Some(PlanTimestamp {
                sec: 1_718_400_000,
                nsec: 500_000_000,
            }),
            uid: Some(1000),
            uname: b"alice".to_vec(),
            gid: Some(1000),
            gname: b"staff".to_vec(),
            rdev: None,
            blake3_hex: "5079ee47bd2b280cfde66af2d277ac82f67e359d0f0502dcd62a8757b3c0b642"
                .to_owned(),
            path: b"raw_\x82\xa0\nline.bin".to_vec(),
            link_target: None,
            nlink: Some(2),
        };
        let e1 = PlanEntry {
            slice: 1,
            file_num: 2,
            kind: PlanKind::Hardlink,
            mode: 0o644,
            size: 0,
            mtime: Some(PlanTimestamp {
                sec: 1_718_400_000,
                nsec: 500_000_000,
            }),
            uid: Some(1000),
            uname: b"alice".to_vec(),
            gid: Some(1000),
            gname: b"staff".to_vec(),
            rdev: None,
            blake3_hex: String::new(),
            path: b"link_to_raw".to_vec(),
            link_target: Some(b"raw_\x82\xa0\nline.bin".to_vec()),
            nlink: None,
        };
        write_plan_entry(&mut buf, &e0).unwrap();
        write_plan_entry(&mut buf, &e1).unwrap();

        let mut reader = PlanReader::open(
            Cursor::new(buf),
            DEFAULT_METADATA_BUFFER_BYTES,
            HardlinkBudgetPolicy::Reject,
        )
        .unwrap();
        assert_eq!(reader.header(), &header);
        assert_eq!(reader.next_entry().unwrap().unwrap(), e0);
        assert_eq!(reader.next_entry().unwrap().unwrap(), e1);
        assert!(reader.next_entry().unwrap().is_none());
    }

    #[test]
    fn rejects_zero_ordinals_cross_slice_hardlink_socket_and_oversized_rdev() {
        let missing_ver = b"/1/1/f//0644/0/0/0//0////a\0\n";
        assert!(matches!(
            PlanReader::open(
                Cursor::new(&missing_ver[..]),
                DEFAULT_METADATA_BUFFER_BYTES,
                HardlinkBudgetPolicy::Reject
            ),
            Err(PlanError::InvalidVersionHeader)
        ));

        let zero_slice = b"/neotape-plan/1\0\n/0/1/f//0644/0/0/0//0////a\0\n";
        let mut r = PlanReader::open(
            Cursor::new(&zero_slice[..]),
            DEFAULT_METADATA_BUFFER_BYTES,
            HardlinkBudgetPolicy::Reject,
        )
        .unwrap();
        assert!(matches!(r.next_entry(), Err(PlanError::Ordering(_))));

        let zero_file_num = b"/neotape-plan/1\0\n/1/0/f//0644/0/0/0//0////a\0\n";
        let mut r = PlanReader::open(
            Cursor::new(&zero_file_num[..]),
            DEFAULT_METADATA_BUFFER_BYTES,
            HardlinkBudgetPolicy::Reject,
        )
        .unwrap();
        assert!(matches!(r.next_entry(), Err(PlanError::Ordering(_))));

        let socket_plan = b"/neotape-plan/1\0\n/1/1/s//0755/0/0/0//0////sock\0\n";
        let mut r = PlanReader::open(
            Cursor::new(&socket_plan[..]),
            DEFAULT_METADATA_BUFFER_BYTES,
            HardlinkBudgetPolicy::Reject,
        )
        .unwrap();
        assert!(matches!(r.next_entry(), Err(PlanError::InvalidKind(b's'))));

        let big_rdev = b"/neotape-plan/1\0\n/1/1/c//0666/0/0/0//0//2097152:0//devnull\0\n";
        let mut r = PlanReader::open(
            Cursor::new(&big_rdev[..]),
            DEFAULT_METADATA_BUFFER_BYTES,
            HardlinkBudgetPolicy::Reject,
        )
        .unwrap();
        assert!(matches!(r.next_entry(), Err(PlanError::InvalidField(_))));

        let cross_slice = concat!(
            "/neotape-plan/1\0\n",
            "/1/1/f/k/0644/10/0/0//0////a\0\n/nlink/2\0\n",
            "/2/1/h/l/0644/0/0/0//0////b\0\n/link/a\0\n",
        );
        let mut r = PlanReader::open(
            Cursor::new(cross_slice.as_bytes()),
            DEFAULT_METADATA_BUFFER_BYTES,
            HardlinkBudgetPolicy::Reject,
        )
        .unwrap();
        assert!(r.next_entry().unwrap().is_some());
        assert!(matches!(r.next_entry(), Err(PlanError::HardlinkTarget(_))));
    }
}
