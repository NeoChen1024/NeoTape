//! Sparse file hole detection (`SEEK_DATA`/`SEEK_HOLE` and inline zero-run scanning),
//! minimum-hole coalescing, segment bounds, and POSIX PAX `GNU.sparse` 1.0 ASCII map codec.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write as _};
use std::os::fd::AsRawFd;

use crate::pax_codec::TAR_BLOCK_SIZE;

/// Default minimum hole size encoded as a sparse gap (`64 KiB`).
///
/// Smaller holes coalesce into surrounding data segments to avoid bloated sparse maps on
/// fragmented files.
pub const DEFAULT_MIN_SPARSE_HOLE: u64 = 64 * 1024;

/// Minimum allowed `--sparse-min-hole` value (`4 KiB`).
pub const MIN_CONFIGURABLE_SPARSE_HOLE: u64 = 4 * 1024;

/// Hard upper bound on segments emitted by the encoder for a single file.
///
/// Any file exceeding this count merges the remaining tail into the final segment so map
/// memory and syscalls remain strictly bounded even on adversarial checkerboard files.
pub const MAX_ENCODER_SPARSE_SEGMENTS: usize = 65_536;

/// Hard upper bound on segments accepted by the decoder for a single `GNU.sparse` 1.0 entry.
pub const MAX_DECODER_SPARSE_SEGMENTS: usize = 262_144;

/// Hard upper bound on a single `GNU.sparse` 1.0 ASCII map payload (16 MiB).
pub const MAX_SPARSE_MAP_BYTES: usize = 16 * 1024 * 1024;

/// Block granularity for `--zero-as-sparse` zero-run scanning (`4 KiB`).
const ZERO_SCAN_CHUNK: usize = 4096;

/// Read buffer size for `--zero-as-sparse` pass-1 scanning (`256 KiB`).
const ZERO_SCAN_READ_BUF: usize = 256 * 1024;

/// How regular-file holes are discovered during archiving.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SparseDetectMode {
    /// Disabled: stream regular files sequentially as dense bytes (default).
    #[default]
    Disabled,
    /// Query filesystem holes via `lseek(SEEK_DATA / SEEK_HOLE)`.
    SeekHole,
    /// Query filesystem holes and scan data extents for inline zero runs (`--zero-as-sparse`).
    ZeroScan,
}

/// Configuration controlling sparse-file encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SparseOptions {
    pub mode: SparseDetectMode,
    pub min_hole_size: u64,
}

impl Default for SparseOptions {
    fn default() -> Self {
        Self {
            mode: SparseDetectMode::Disabled,
            min_hole_size: DEFAULT_MIN_SPARSE_HOLE,
        }
    }
}

/// One contiguous non-hole data region inside a sparse regular file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SparseSegment {
    pub offset: u64,
    pub len: u64,
}

/// Fast word-aligned check returning `true` iff every byte in `buf` is `0x00`.
#[must_use]
pub fn is_all_zero_bytes(buf: &[u8]) -> bool {
    let (chunks, rem) = buf.as_chunks::<16>();
    for c in chunks {
        if u128::from_ne_bytes(*c) != 0 {
            return false;
        }
    }
    rem.iter().all(|&b| b == 0)
}

#[derive(Debug)]
enum SeekOffsetResult {
    Offset(u64),
    NoData,
    Unsupported,
}

#[expect(unsafe_code)]
fn lseek_whence(file: &File, offset: u64, whence: libc::c_int) -> io::Result<SeekOffsetResult> {
    let Ok(off) = libc::off_t::try_from(offset) else {
        return Ok(SeekOffsetResult::Unsupported);
    };
    // SAFETY: `file.as_raw_fd()` is an open regular-file descriptor for the duration of `lseek`.
    let rc = unsafe { libc::lseek(file.as_raw_fd(), off, whence) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(libc::ENXIO) => Ok(SeekOffsetResult::NoData),
            Some(libc::EINVAL | libc::EOPNOTSUPP | libc::ESPIPE) => {
                Ok(SeekOffsetResult::Unsupported)
            }
            _ => Err(err),
        };
    }
    let pos = u64::try_from(rc).map_err(|_| io::Error::other("negative lseek result"))?;
    Ok(SeekOffsetResult::Offset(pos))
}

/// Coalesces non-hole data spans while merging holes smaller than `min_hole_size` and
/// capping segment count at `MAX_ENCODER_SPARSE_SEGMENTS`.
struct SparseCoalescer {
    logical_size: u64,
    min_hole_size: u64,
    segments: Vec<SparseSegment>,
    cur_start: Option<u64>,
    cur_end: u64,
    capped: bool,
}

impl SparseCoalescer {
    fn new(logical_size: u64, min_hole_size: u64) -> Self {
        Self {
            logical_size,
            min_hole_size: min_hole_size.max(1),
            segments: Vec::new(),
            cur_start: None,
            cur_end: 0,
            capped: false,
        }
    }

    fn add_data(&mut self, start: u64, end: u64) {
        if self.capped || end <= start || start >= self.logical_size {
            return;
        }
        let end = end.min(self.logical_size);
        match self.cur_start {
            None => {
                // Absorb leading holes smaller than `min_hole_size` into the first segment.
                self.cur_start = Some(if start < self.min_hole_size { 0 } else { start });
                self.cur_end = end;
            }
            Some(ds) => {
                let gap = start.saturating_sub(self.cur_end);
                if gap < self.min_hole_size {
                    self.cur_end = self.cur_end.max(end);
                } else if self.segments.len() + 1 >= MAX_ENCODER_SPARSE_SEGMENTS {
                    // Cap reached: merge the entire remaining file tail into the final segment.
                    self.segments.push(SparseSegment {
                        offset: ds,
                        len: self.logical_size - ds,
                    });
                    self.cur_start = None;
                    self.cur_end = self.logical_size;
                    self.capped = true;
                } else {
                    self.segments.push(SparseSegment {
                        offset: ds,
                        len: self.cur_end - ds,
                    });
                    self.cur_start = Some(start);
                    self.cur_end = end;
                }
            }
        }
    }

    /// Finish coalescing and return `Some(segments)` if at least one qualifying hole exists,
    /// or `None` if the file should be streamed densely.
    fn finish(mut self) -> Option<Vec<SparseSegment>> {
        if let Some(ds) = self.cur_start {
            let trailing_hole = self.logical_size.saturating_sub(self.cur_end);
            let final_end = if trailing_hole < self.min_hole_size {
                self.logical_size
            } else {
                self.cur_end
            };
            self.segments.push(SparseSegment {
                offset: ds,
                len: final_end - ds,
            });
        }
        if self.segments.len() == 1
            && self.segments[0].offset == 0
            && self.segments[0].len == self.logical_size
        {
            return None;
        }
        Some(self.segments)
    }
}

/// Detect qualifying sparse data segments for `file`, scanning up to `scan_limit` live bytes
/// inside a logical file of length `logical_size` (which may exceed `scan_limit` when a
/// planned source file shrank in warning mode).
///
/// Streams `SEEK_DATA`/`SEEK_HOLE` extents one at a time so pass-1 memory stays strictly
/// bounded by `MAX_ENCODER_SPARSE_SEGMENTS` even on heavily fragmented files.
///
/// Returns `Ok(None)` when the file should be streamed densely, or `Ok(Some(segments))` when
/// `GNU.sparse` 1.0 encoding saves at least `opts.min_hole_size` bytes. Always resets `file`
/// back to offset `0` before returning.
pub fn detect_sparse_segments(
    file: &mut File,
    scan_limit: u64,
    logical_size: u64,
    opts: SparseOptions,
) -> io::Result<Option<Vec<SparseSegment>>> {
    if opts.mode == SparseDetectMode::Disabled || logical_size < opts.min_hole_size {
        return Ok(None);
    }
    let scan_limit = scan_limit.min(logical_size);
    let mut coalescer = SparseCoalescer::new(logical_size, opts.min_hole_size);

    match opts.mode {
        SparseDetectMode::Disabled => unreachable!("handled above"),
        SparseDetectMode::SeekHole => {
            if !scan_os_extents_streaming(file, scan_limit, &mut coalescer)? {
                file.seek(SeekFrom::Start(0))?;
                return Ok(None);
            }
        }
        SparseDetectMode::ZeroScan => {
            scan_zero_runs_streaming(file, scan_limit, &mut coalescer)?;
        }
    }

    file.seek(SeekFrom::Start(0))?;
    Ok(coalescer.finish())
}

/// Stream OS data extents via `SEEK_DATA`/`SEEK_HOLE` directly into `coalescer` with O(1)
/// auxiliary memory. Returns `Ok(false)` if the filesystem does not support `SEEK_DATA`/`SEEK_HOLE`.
fn scan_os_extents_streaming(
    file: &File,
    scan_limit: u64,
    coalescer: &mut SparseCoalescer,
) -> io::Result<bool> {
    let max_probes = MAX_ENCODER_SPARSE_SEGMENTS.saturating_mul(4);
    let mut pos = 0u64;
    let mut probes = 0usize;
    while pos < scan_limit && !coalescer.capped {
        let data_start = match lseek_whence(file, pos, libc::SEEK_DATA)? {
            SeekOffsetResult::Offset(off) => off,
            SeekOffsetResult::NoData => break,
            SeekOffsetResult::Unsupported => return Ok(false),
        };
        if data_start >= scan_limit {
            break;
        }
        let data_end = match lseek_whence(file, data_start, libc::SEEK_HOLE)? {
            SeekOffsetResult::Offset(off) => off.min(scan_limit),
            SeekOffsetResult::NoData => scan_limit,
            SeekOffsetResult::Unsupported => return Ok(false),
        };
        if data_end <= data_start {
            return Ok(false);
        }
        coalescer.add_data(data_start, data_end);
        pos = data_end;
        probes += 1;
        if probes >= max_probes && pos < scan_limit {
            coalescer.add_data(pos, scan_limit);
            break;
        }
    }
    Ok(true)
}

/// Stream `SEEK_DATA`/`SEEK_HOLE` extents one at a time and scan each extent for inline zero
/// runs with O(1) auxiliary memory (falling back to linear scan when `SEEK_HOLE` is unsupported).
fn scan_zero_runs_streaming(
    file: &mut File,
    scan_limit: u64,
    coalescer: &mut SparseCoalescer,
) -> io::Result<()> {
    let mut buf = vec![0u8; ZERO_SCAN_READ_BUF];
    let mut pos = 0u64;
    let mut seek_hole_supported = true;

    while pos < scan_limit && !coalescer.capped {
        let (ext_start, ext_end) = if seek_hole_supported {
            match lseek_whence(file, pos, libc::SEEK_DATA)? {
                SeekOffsetResult::Offset(ds) if ds >= scan_limit => break,
                SeekOffsetResult::Offset(ds) => match lseek_whence(file, ds, libc::SEEK_HOLE)? {
                    SeekOffsetResult::Offset(de) if de > ds => (ds, de.min(scan_limit)),
                    SeekOffsetResult::NoData => (ds, scan_limit),
                    SeekOffsetResult::Offset(_) | SeekOffsetResult::Unsupported => {
                        seek_hole_supported = false;
                        (pos, scan_limit)
                    }
                },
                SeekOffsetResult::NoData => break,
                SeekOffsetResult::Unsupported => {
                    seek_hole_supported = false;
                    (pos, scan_limit)
                }
            }
        } else {
            (pos, scan_limit)
        };

        scan_one_extent_for_zeros(file, ext_start, ext_end, &mut buf, coalescer)?;
        pos = ext_end;
    }
    Ok(())
}

fn scan_one_extent_for_zeros(
    file: &mut File,
    ext_start: u64,
    ext_end: u64,
    buf: &mut [u8],
    coalescer: &mut SparseCoalescer,
) -> io::Result<()> {
    file.seek(SeekFrom::Start(ext_start))?;
    let mut cursor = ext_start;
    let mut remaining = ext_end - ext_start;
    while remaining > 0 && !coalescer.capped {
        let want = usize::try_from(
            remaining.min(u64::try_from(buf.len()).expect("usize fits u64")),
        )
        .expect("<= buf.len()");
        let n = loop {
            match file.read(&mut buf[..want]) {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        };
        if n == 0 {
            break;
        }
        let mut off = 0usize;
        while off < n && !coalescer.capped {
            let step = ZERO_SCAN_CHUNK.min(n - off);
            let chunk = &buf[off..off + step];
            let step_u64 = u64::try_from(step).expect("fits u64");
            if !is_all_zero_bytes(chunk) {
                coalescer.add_data(cursor, cursor + step_u64);
            }
            cursor += step_u64;
            off += step;
        }
        remaining -= u64::try_from(n).expect("fits u64");
    }
    Ok(())
}

/// Encode the 512-byte zero-padded POSIX PAX `GNU.sparse` 1.0 ASCII map.
///
/// Matches GNU `tar 1.35` and `bsdtar 3.8.11`: appends a trailing zero-length sentinel
/// `(realsize, 0)` whenever the file has zero data segments (`realsize > 0`) or ends with a
/// trailing hole.
#[must_use]
pub fn encode_gnu_sparse_1_0_map(segments: &[SparseSegment], realsize: u64) -> Vec<u8> {
    let last_end = segments.last().map_or(0, |s| s.offset + s.len);
    let need_eof_sentinel = realsize > 0 && (segments.is_empty() || last_end < realsize);
    let count = segments.len() + usize::from(need_eof_sentinel);

    let mut out = Vec::with_capacity(TAR_BLOCK_SIZE);
    let _ = writeln!(&mut out, "{count}");
    for seg in segments {
        let _ = writeln!(&mut out, "{}", seg.offset);
        let _ = writeln!(&mut out, "{}", seg.len);
    }
    if need_eof_sentinel {
        let _ = writeln!(&mut out, "{realsize}");
        let _ = writeln!(&mut out, "0");
    }
    let rem = out.len() % TAR_BLOCK_SIZE;
    if rem != 0 {
        out.resize(out.len() + (TAR_BLOCK_SIZE - rem), 0);
    }
    out
}

/// Parse the leading `<num_segments>\n` line from an incoming `GNU.sparse` 1.0 map buffer.
/// Returns `Ok(None)` if the first newline has not arrived yet.
pub fn parse_sparse_map_segment_count(buf: &[u8]) -> Result<Option<usize>, String> {
    let Some(nl) = buf.iter().position(|&b| b == b'\n') else {
        if buf.len() > 32 {
            return Err("GNU.sparse 1.0 map missing newline after segment count".to_owned());
        }
        return Ok(None);
    };
    let count = parse_canonical_u64(&buf[..nl], "segment count")?;
    let count_usize =
        usize::try_from(count).map_err(|_| "GNU.sparse 1.0 segment count overflow".to_owned())?;
    if count_usize > MAX_DECODER_SPARSE_SEGMENTS {
        return Err(format!(
            "GNU.sparse 1.0 segment count {count_usize} exceeds maximum {MAX_DECODER_SPARSE_SEGMENTS}"
        ));
    }
    Ok(Some(count_usize))
}

/// Parse and validate a complete 512-byte-padded `GNU.sparse` 1.0 ASCII map.
///
/// Validates monotonicity, non-overlap, bounds (`offset + len <= realsize`), zero padding in
/// the final 512-byte map block, and exact agreement between total segment bytes and
/// `expected_data_bytes`. Zero-length sentinel entries (such as `(0, 0)` or `(realsize, 0)`)
/// are validated and omitted from the returned data-segment list.
pub fn parse_gnu_sparse_1_0_map(
    buf: &[u8],
    realsize: u64,
    expected_data_bytes: u64,
) -> Result<Vec<SparseSegment>, String> {
    if realsize > i64::MAX.cast_unsigned() {
        return Err(format!(
            "GNU.sparse 1.0 realsize {realsize} exceeds maximum signed 64-bit file offset"
        ));
    }
    if buf.is_empty() || !buf.len().is_multiple_of(TAR_BLOCK_SIZE) {
        return Err("GNU.sparse 1.0 map must be a non-empty multiple of 512 bytes".to_owned());
    }
    let Some(count) = parse_sparse_map_segment_count(buf)? else {
        return Err("GNU.sparse 1.0 map missing segment count".to_owned());
    };
    let expected_lines = 1usize
        .checked_add(count.saturating_mul(2))
        .ok_or_else(|| "GNU.sparse 1.0 line count overflow".to_owned())?;

    let mut pos = 0usize;
    let mut lines: Vec<&[u8]> = Vec::with_capacity(expected_lines);
    for _ in 0..expected_lines {
        let rest = &buf[pos..];
        let Some(nl) = rest.iter().position(|&b| b == b'\n') else {
            return Err("truncated GNU.sparse 1.0 map".to_owned());
        };
        lines.push(&rest[..nl]);
        pos += nl + 1;
    }

    // All remaining bytes after the last newline up to the 512-byte block boundary MUST be NUL,
    // and there must be no extra unused trailing 512-byte blocks.
    let expected_padded = pos.div_ceil(TAR_BLOCK_SIZE) * TAR_BLOCK_SIZE;
    if buf.len() != expected_padded {
        return Err(format!(
            "GNU.sparse 1.0 map block length mismatch ({} != {expected_padded})",
            buf.len()
        ));
    }
    if buf[pos..].iter().any(|&b| b != 0) {
        return Err("non-zero padding byte in GNU.sparse 1.0 map block".to_owned());
    }

    let mut segments = Vec::with_capacity(count);
    let mut prev_end = 0u64;
    let mut total_data = 0u64;
    for pair in lines[1..].as_chunks::<2>().0 {
        let offset = parse_canonical_u64(pair[0], "segment offset")?;
        let len = parse_canonical_u64(pair[1], "segment length")?;
        let end = offset
            .checked_add(len)
            .ok_or_else(|| "GNU.sparse 1.0 segment offset + length overflow".to_owned())?;
        if end > realsize {
            return Err(format!(
                "GNU.sparse 1.0 segment [{offset}..{end}) exceeds realsize {realsize}"
            ));
        }
        if offset < prev_end {
            return Err(format!(
                "GNU.sparse 1.0 segment offset {offset} overlaps previous end {prev_end}"
            ));
        }
        prev_end = end;
        if len > 0 {
            total_data = total_data
                .checked_add(len)
                .ok_or_else(|| "GNU.sparse 1.0 total data size overflow".to_owned())?;
            segments.push(SparseSegment { offset, len });
        }
    }

    if total_data != expected_data_bytes {
        return Err(format!(
            "GNU.sparse 1.0 map data bytes ({total_data}) do not match entry payload size ({expected_data_bytes})"
        ));
    }
    Ok(segments)
}

fn parse_canonical_u64(bytes: &[u8], field: &'static str) -> Result<u64, String> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return Err(format!("invalid GNU.sparse 1.0 {field}"));
    }
    let s = std::str::from_utf8(bytes).map_err(|_| format!("non-UTF-8 GNU.sparse 1.0 {field}"))?;
    s.parse::<u64>()
        .map_err(|_| format!("out-of-range GNU.sparse 1.0 {field} '{s}'"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use tempfile::TempDir;

    #[test]
    fn coalescer_merges_small_holes_preserves_large_holes_and_caps_segments() {
        // 256 KiB file: data [0..4K], tiny hole [4K..20K] (16K < 64K), data [20K..24K],
        // big hole [24K..160K] (136K >= 64K), data [160K..164K], trailing hole [164K..256K] (92K >= 64K).
        let mut c = SparseCoalescer::new(256 * 1024, DEFAULT_MIN_SPARSE_HOLE);
        c.add_data(0, 4 * 1024);
        c.add_data(20 * 1024, 24 * 1024);
        c.add_data(160 * 1024, 164 * 1024);
        let segs = c.finish().unwrap();
        assert_eq!(
            segs,
            vec![
                SparseSegment {
                    offset: 0,
                    len: 24 * 1024
                },
                SparseSegment {
                    offset: 160 * 1024,
                    len: 4 * 1024
                },
            ]
        );

        // All holes < min_hole_size -> returns None (dense).
        let mut c_dense = SparseCoalescer::new(128 * 1024, DEFAULT_MIN_SPARSE_HOLE);
        c_dense.add_data(8 * 1024, 40 * 1024);
        c_dense.add_data(72 * 1024, 100 * 1024);
        assert!(c_dense.finish().is_none());

        // Adversarial file with > MAX_ENCODER_SPARSE_SEGMENTS holes stays capped cleanly.
        let stride = 8 * 1024u64;
        let count = u64::try_from(MAX_ENCODER_SPARSE_SEGMENTS + 200).unwrap();
        let total = count * stride;
        let mut c_cap = SparseCoalescer::new(total, 4 * 1024);
        for i in 0..count {
            let start = i * stride;
            c_cap.add_data(start, start + 4 * 1024);
        }
        let capped_segs = c_cap.finish().unwrap();
        assert_eq!(capped_segs.len(), MAX_ENCODER_SPARSE_SEGMENTS);
        let last = capped_segs.last().unwrap();
        assert_eq!(last.offset + last.len, total);
    }

    #[test]
    fn gnu_sparse_1_0_map_roundtrip_and_validation() {
        let segs = vec![
            SparseSegment {
                offset: 0,
                len: 4096,
            },
            SparseSegment {
                offset: 1024 * 1024,
                len: 4096,
            },
        ];
        let encoded = encode_gnu_sparse_1_0_map(&segs, 2 * 1024 * 1024);
        assert_eq!(encoded.len(), 512);
        assert!(encoded.starts_with(b"3\n0\n4096\n1048576\n4096\n2097152\n0\n"));
        let decoded = parse_gnu_sparse_1_0_map(&encoded, 2 * 1024 * 1024, 8192).unwrap();
        assert_eq!(decoded, segs);

        // All-hole file encodes single EOF sentinel (matching GNU tar 1.35) and decodes to [].
        let hole_map = encode_gnu_sparse_1_0_map(&[], 512 * 1024);
        assert!(hole_map.starts_with(b"1\n524288\n0\n"));
        assert_eq!(
            parse_gnu_sparse_1_0_map(&hole_map, 512 * 1024, 0).unwrap(),
            Vec::new()
        );

        // Overlapping segments, mismatched payload length, or offsets/realsize >= 2^63 must fail.
        let mut overlap = b"2\n0\n4096\n2048\n4096\n".to_vec();
        overlap.resize(512, 0);
        assert!(parse_gnu_sparse_1_0_map(&overlap, 65536, 8192).is_err());
        assert!(parse_gnu_sparse_1_0_map(&encoded, 2 * 1024 * 1024, 4096).is_err());
        let too_big = i64::MAX.cast_unsigned() + 1;
        let mut huge_map = format!("1\n{too_big}\n0\n").into_bytes();
        huge_map.resize(512, 0);
        assert!(parse_gnu_sparse_1_0_map(&huge_map, too_big, 0).is_err());
        let mut huge_off = format!("1\n{too_big}\n4096\n").into_bytes();
        huge_off.resize(512, 0);
        assert!(parse_gnu_sparse_1_0_map(&huge_off, i64::MAX.cast_unsigned(), 4096).is_err());
    }

    #[test]
    fn detect_sparse_segments_covers_seek_hole_and_zero_scan() {
        let tmp = TempDir::new().unwrap();

        // 1. OS sparse file: 4 KiB head, 256 KiB hole, 4 KiB tail, 128 KiB trailing hole.
        let sp_path = tmp.path().join("os_sparse.bin");
        {
            let mut f = OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(&sp_path)
                .unwrap();
            f.write_all(&vec![0xABu8; 4096]).unwrap();
            f.seek(SeekFrom::Start(260 * 1024)).unwrap();
            f.write_all(&vec![0xCDu8; 4096]).unwrap();
            f.set_len(392 * 1024).unwrap();
        }
        let mut f = File::open(&sp_path).unwrap();
        let segs = detect_sparse_segments(
            &mut f,
            392 * 1024,
            392 * 1024,
            SparseOptions {
                mode: SparseDetectMode::SeekHole,
                min_hole_size: DEFAULT_MIN_SPARSE_HOLE,
            },
        )
        .unwrap()
        .expect("sparse file should produce segments");
        assert!(segs.len() >= 2);
        let data_sum: u64 = segs.iter().map(|s| s.len).sum();
        assert!(data_sum < 392 * 1024);

        // 2. Dense file filled with explicit zero runs: SeekHole returns None, ZeroScan detects holes.
        let dense_zeros = tmp.path().join("dense_zeros.bin");
        let mut raw = vec![0u8; 256 * 1024];
        raw[0..4096].fill(0x11);
        raw[192 * 1024..196 * 1024].fill(0x22);
        std::fs::write(&dense_zeros, &raw).unwrap();

        let mut fz = File::open(&dense_zeros).unwrap();
        assert!(
            detect_sparse_segments(
                &mut fz,
                256 * 1024,
                256 * 1024,
                SparseOptions {
                    mode: SparseDetectMode::SeekHole,
                    min_hole_size: DEFAULT_MIN_SPARSE_HOLE,
                },
            )
            .unwrap()
            .is_none()
        );
        let zero_segs = detect_sparse_segments(
            &mut fz,
            256 * 1024,
            256 * 1024,
            SparseOptions {
                mode: SparseDetectMode::ZeroScan,
                min_hole_size: DEFAULT_MIN_SPARSE_HOLE,
            },
        )
        .unwrap()
        .expect("ZeroScan should detect 188 KiB middle hole");
        assert_eq!(
            zero_segs,
            vec![
                SparseSegment {
                    offset: 0,
                    len: 4096
                },
                SparseSegment {
                    offset: 192 * 1024,
                    len: 64 * 1024 // 60 KiB trailing hole < 64 KiB coalesced into second segment
                },
            ]
        );
    }
}
