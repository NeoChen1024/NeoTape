//! Pure-Rust streaming POSIX.1-2001 PAX / USTAR decoder implementing the
//! NeoTape PAX Encoding Profile (`docs/spec/09-plan-metadata.md`).
//!
//! Push-based (`feed(&[u8])` + `finish()`): accepts arbitrary byte chunk sizes
//! without intermediate threads or pipes, performs no OS queries, and contains
//! no `unsafe` code.

use std::fmt;

use neotape_core::common::escape_bytes_for_diagnostic;
use neotape_core::plan::{MAX_RDEV_COMPONENT, PlanDeviceNumber, PlanKind, PlanTimestamp};
use thiserror::Error;

use crate::pax_codec::{PaxEntryMeta, TAR_BLOCK_SIZE};
use crate::sparse::{
    MAX_SPARSE_MAP_BYTES, SparseSegment, parse_gnu_sparse_1_0_map, parse_sparse_map_segment_count,
};

/// Hard upper bound on a single PAX `'x'` or `'g'` extended header payload (16 MiB).
pub const MAX_PAX_EXT_HEADER_SIZE: usize = 16 * 1024 * 1024;

/// Errors returned while decoding a POSIX PAX / USTAR byte stream.
#[derive(Debug, Error)]
pub enum PaxDecodeError {
    #[error("invalid USTAR header checksum (expected {expected:#o}, actual {actual:#o})")]
    InvalidChecksum { expected: u32, actual: u32 },
    #[error("unrecognized USTAR magic header")]
    InvalidMagic,
    #[error("invalid USTAR octal field '{field}'")]
    InvalidOctalField { field: &'static str },
    #[error("unsupported tar typeflag 0x{0:02x}")]
    UnsupportedTypeflag(u8),
    #[error("invalid PAX extended header: {0}")]
    InvalidPaxHeader(String),
    #[error("PAX extended header size {0} exceeds maximum {MAX_PAX_EXT_HEADER_SIZE}")]
    PaxHeaderTooLarge(u64),
    #[error("non-regular entry has non-zero size {0}")]
    NonRegularHasSize(u64),
    #[error("entry metadata invalid: {0}")]
    InvalidEntry(&'static str),
    #[error("unexpected EOF in PAX stream: {0}")]
    UnexpectedEof(&'static str),
    #[error("non-zero trailing data after tar end-of-archive marker")]
    TrailingGarbageAfterEoa,
    #[error("{0}")]
    Sink(String),
}

/// Sink notified as entries and regular-file payload chunks are decoded from a PAX stream.
pub trait PaxDecodeSink {
    /// Called once per decoded non-extended entry header. For [`PlanKind::Regular`], followed by
    /// zero or more [`Self::write_file_data`] calls totaling `meta.size` bytes and one
    /// [`Self::end_file`] call.
    fn begin_entry(&mut self, meta: PaxEntryMeta) -> Result<(), String>;

    /// Called for each contiguous chunk of the currently active regular file's payload.
    fn write_file_data(&mut self, data: &[u8]) -> Result<(), String>;

    /// Called after all `meta.size` payload bytes of the active regular file have been delivered.
    fn end_file(&mut self) -> Result<(), String>;

    /// Seek the currently active regular file to logical byte `offset` (used by `GNU.sparse` 1.0).
    fn seek_file_to(&mut self, _offset: u64) -> Result<(), String> {
        Ok(())
    }

    /// Mark the currently active regular file as originating from a `GNU.sparse` 1.0 entry so
    /// the sink ensures its logical size is extended sparsely to `meta.size` at `end_file`.
    fn mark_active_file_sparse(&mut self) {}

    /// Called in salvage mode when a corrupt/desynced tar block is skipped while resyncing to
    /// the next valid 512-byte header.
    fn on_salvage_warning(&mut self, _msg: &str) {}
}

/// Parsed keyword overrides from a PAX `'x'` (per-entry) or `'g'` (global) extended header.
#[derive(Debug, Default, Clone)]
struct PaxOverrides {
    path: Option<Vec<u8>>,
    linkpath: Option<Vec<u8>>,
    size: Option<u64>,
    mtime: Option<PlanTimestamp>,
    uid: Option<u32>,
    gid: Option<u32>,
    uname: Option<Vec<u8>>,
    gname: Option<Vec<u8>>,
    sparse_major: Option<u32>,
    sparse_minor: Option<u32>,
    sparse_name: Option<Vec<u8>>,
    sparse_realsize: Option<u64>,
}

impl PaxOverrides {
    fn merge_from(&mut self, other: &Self) {
        if let Some(ref v) = other.path {
            self.path = Some(v.clone());
        }
        if let Some(ref v) = other.linkpath {
            self.linkpath = Some(v.clone());
        }
        if let Some(v) = other.size {
            self.size = Some(v);
        }
        if let Some(v) = other.mtime {
            self.mtime = Some(v);
        }
        if let Some(v) = other.uid {
            self.uid = Some(v);
        }
        if let Some(v) = other.gid {
            self.gid = Some(v);
        }
        if let Some(ref v) = other.uname {
            self.uname = Some(v.clone());
        }
        if let Some(ref v) = other.gname {
            self.gname = Some(v.clone());
        }
        if let Some(v) = other.sparse_major {
            self.sparse_major = Some(v);
        }
        if let Some(v) = other.sparse_minor {
            self.sparse_minor = Some(v);
        }
        if let Some(ref v) = other.sparse_name {
            self.sparse_name = Some(v.clone());
        }
        if let Some(v) = other.sparse_realsize {
            self.sparse_realsize = Some(v);
        }
    }

    fn has_any_sparse(&self) -> bool {
        self.sparse_major.is_some()
            || self.sparse_minor.is_some()
            || self.sparse_name.is_some()
            || self.sparse_realsize.is_some()
    }
}

enum DecoderState {
    Header {
        buf: [u8; TAR_BLOCK_SIZE],
        filled: usize,
    },
    PaxPayload {
        is_global: bool,
        buf: Vec<u8>,
        remaining: usize,
        pad_remaining: usize,
    },
    FileData {
        remaining: u64,
        pad_remaining: usize,
    },
    /// Reading 512-byte-aligned blocks of a `GNU.sparse` 1.0 ASCII map before opening the file.
    SparseMap {
        meta: Box<PaxEntryMeta>,
        encoded_remaining: u64,
        pad_remaining: usize,
        buf: Vec<u8>,
        expected_lines: Option<usize>,
        lines_seen: usize,
    },
    /// Streaming validated non-zero data segments of a `GNU.sparse` 1.0 regular file.
    SparseData {
        segments: Vec<SparseSegment>,
        seg_index: usize,
        seg_offset_written: u64,
        pad_remaining: usize,
    },
    Padding {
        remaining: usize,
    },
    /// Salvage mode: scanning 512-byte blocks forward until a valid USTAR/PAX header appears.
    /// `align_skip` discards leftover bytes of a partially consumed 512-byte block first so
    /// resync always stays 512-byte aligned even under unaligned feed chunks.
    Resyncing {
        buf: [u8; TAR_BLOCK_SIZE],
        filled: usize,
        skipped_blocks: u64,
        align_skip: usize,
    },
    /// Reached clean end-of-archive (first all-zero 512-byte block); buffer 512-byte blocks
    /// so salvage resync after trailing non-zero bytes stays block-aligned.
    EndOfArchive {
        buf: [u8; TAR_BLOCK_SIZE],
        filled: usize,
    },
}

/// Outcome of advancing [`PaxStreamDecoder`] across a known-length salvage frame gap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SalvageGapOutcome {
    /// Gap lies strictly inside the active regular file; caller should seek forward by
    /// `missing_bytes` (leaving a zero-filled hole) and keep streaming the file's tail.
    SeekActiveFile { missing_bytes: u64 },
    /// Gap lies inside a `GNU.sparse` 1.0 regular file; caller should seek the open file to
    /// exact logical byte `offset` and keep streaming remaining segment data.
    SeekActiveFileTo { offset: u64, missing_bytes: u64 },
    /// Gap covers the remainder of the active regular file (and at most its 512-byte padding);
    /// caller should zero-extend the file to its declared size and finalize it.
    FinishActiveFile {
        missing_file_bytes: u64,
        total_missing: u64,
    },
    /// Gap fell strictly inside trailing block padding or after clean EOA; no file was damaged.
    PreservedAlignment,
    /// Gap interrupted a `GNU.sparse` 1.0 map before the file was opened; decoder entered
    /// 512-byte resync mode and caller should warn naming `path`.
    AbortedSparseMap { path: Vec<u8> },
    /// Gap crossed an entry header, PAX payload, or slice boundary; decoder entered 512-byte
    /// resync mode and caller should close any active truncated file.
    EnteredResync,
}

impl fmt::Debug for DecoderState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Header { filled, .. } => {
                f.debug_struct("Header").field("filled", filled).finish()
            }
            Self::PaxPayload {
                is_global,
                remaining,
                pad_remaining,
                ..
            } => f
                .debug_struct("PaxPayload")
                .field("is_global", is_global)
                .field("remaining", remaining)
                .field("pad_remaining", pad_remaining)
                .finish(),
            Self::FileData {
                remaining,
                pad_remaining,
            } => f
                .debug_struct("FileData")
                .field("remaining", remaining)
                .field("pad_remaining", pad_remaining)
                .finish(),
            Self::SparseMap {
                encoded_remaining,
                pad_remaining,
                lines_seen,
                ..
            } => f
                .debug_struct("SparseMap")
                .field("encoded_remaining", encoded_remaining)
                .field("pad_remaining", pad_remaining)
                .field("lines_seen", lines_seen)
                .finish(),
            Self::SparseData {
                segments,
                seg_index,
                seg_offset_written,
                pad_remaining,
            } => f
                .debug_struct("SparseData")
                .field("segments", &segments.len())
                .field("seg_index", seg_index)
                .field("seg_offset_written", seg_offset_written)
                .field("pad_remaining", pad_remaining)
                .finish(),
            Self::Padding { remaining } => f
                .debug_struct("Padding")
                .field("remaining", remaining)
                .finish(),
            Self::Resyncing {
                filled,
                skipped_blocks,
                ..
            } => f
                .debug_struct("Resyncing")
                .field("filled", filled)
                .field("skipped_blocks", skipped_blocks)
                .finish(),
            Self::EndOfArchive { filled, .. } => f
                .debug_struct("EndOfArchive")
                .field("filled", filled)
                .finish(),
        }
    }
}

/// Push-based streaming POSIX PAX / USTAR decoder.
#[derive(Debug)]
pub struct PaxStreamDecoder {
    state: DecoderState,
    global_pax: PaxOverrides,
    next_pax: Option<PaxOverrides>,
    saw_eoa: bool,
    salvage: bool,
    after_salvage_resync: bool,
}

impl Default for PaxStreamDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl PaxStreamDecoder {
    #[must_use]
    pub fn new() -> Self {
        Self::with_salvage(false)
    }

    /// Construct a decoder; when `salvage` is `true`, header/PAX decode errors log a warning
    /// and scan forward in 512-byte steps to the next valid USTAR header instead of aborting.
    #[must_use]
    pub fn with_salvage(salvage: bool) -> Self {
        Self {
            state: DecoderState::Header {
                buf: [0u8; TAR_BLOCK_SIZE],
                filled: 0,
            },
            global_pax: PaxOverrides::default(),
            next_pax: None,
            saw_eoa: false,
            salvage,
            after_salvage_resync: false,
        }
    }

    /// Drop any active file/header state after a skipped NeoTape frame in salvage mode and
    /// scan forward in 512-byte steps for the next valid tar header.
    pub fn enter_salvage_resync(&mut self) {
        self.enter_salvage_resync_aligned(0);
    }

    fn enter_salvage_resync_aligned(&mut self, align_skip: usize) {
        self.next_pax = None;
        self.after_salvage_resync = true;
        self.state = DecoderState::Resyncing {
            buf: [0u8; TAR_BLOCK_SIZE],
            filled: 0,
            skipped_blocks: 0,
            align_skip,
        };
    }

    /// Returns the archive path of a `GNU.sparse` 1.0 entry whose ASCII map has not finished
    /// decoding yet (used to report the affected filename when salvage stops mid-map).
    #[must_use]
    pub fn pending_sparse_map_path(&self) -> Option<&[u8]> {
        match &self.state {
            DecoderState::SparseMap { meta, .. } => Some(&meta.path),
            _ => None,
        }
    }

    /// Advance the decoder across a salvage frame gap.
    ///
    /// When `exact_missing_bytes` is `Some(missing)` (derived from intra-slice missing full
    /// frames per `02-frame-header.md`) and falls within the active regular file or its trailing
    /// padding, stream alignment is preserved without resyncing into file contents. Otherwise
    /// the decoder transitions to 512-byte header resync mode.
    pub fn handle_salvage_gap(&mut self, exact_missing_bytes: Option<u64>) -> SalvageGapOutcome {
        if matches!(self.state, DecoderState::EndOfArchive { .. }) {
            return SalvageGapOutcome::PreservedAlignment;
        }
        if matches!(self.state, DecoderState::SparseMap { .. }) {
            let path = match std::mem::replace(
                &mut self.state,
                DecoderState::Resyncing {
                    buf: [0u8; TAR_BLOCK_SIZE],
                    filled: 0,
                    skipped_blocks: 0,
                    align_skip: 0,
                },
            ) {
                DecoderState::SparseMap { meta, .. } => meta.path,
                _ => unreachable!("checked"),
            };
            self.next_pax = None;
            self.after_salvage_resync = true;
            return SalvageGapOutcome::AbortedSparseMap { path };
        }
        let Some(missing) = exact_missing_bytes.filter(|&n| n > 0) else {
            self.enter_salvage_resync();
            return SalvageGapOutcome::EnteredResync;
        };
        match &mut self.state {
            DecoderState::FileData {
                remaining,
                pad_remaining,
            } => {
                if missing < *remaining {
                    // Guard against falling into `missing - *remaining` when missing > i64::MAX.
                    if i64::try_from(missing).is_ok() {
                        *remaining -= missing;
                        return SalvageGapOutcome::SeekActiveFile {
                            missing_bytes: missing,
                        };
                    }
                    self.enter_salvage_resync();
                    return SalvageGapOutcome::EnteredResync;
                }
                let total_left = remaining.saturating_add(
                    u64::try_from(*pad_remaining).expect("usize fits in u64"),
                );
                if missing <= total_left {
                    let missing_file_bytes = *remaining;
                    let pad_consumed =
                        usize::try_from(missing - *remaining).expect("<= pad_remaining");
                    let new_pad = *pad_remaining - pad_consumed;
                    self.state = if new_pad > 0 {
                        DecoderState::Padding { remaining: new_pad }
                    } else {
                        DecoderState::Header {
                            buf: [0u8; TAR_BLOCK_SIZE],
                            filled: 0,
                        }
                    };
                    SalvageGapOutcome::FinishActiveFile {
                        missing_file_bytes,
                        total_missing: missing,
                    }
                } else {
                    self.enter_salvage_resync();
                    SalvageGapOutcome::EnteredResync
                }
            }
            DecoderState::SparseData { .. } => self.handle_salvage_gap_sparse_data(missing),
            DecoderState::Padding { remaining } => {
                let rem_u64 = u64::try_from(*remaining).expect("usize fits in u64");
                match missing.cmp(&rem_u64) {
                    std::cmp::Ordering::Less => {
                        *remaining -= usize::try_from(missing).expect("< remaining");
                        SalvageGapOutcome::PreservedAlignment
                    }
                    std::cmp::Ordering::Equal => {
                        self.state = DecoderState::Header {
                            buf: [0u8; TAR_BLOCK_SIZE],
                            filled: 0,
                        };
                        SalvageGapOutcome::PreservedAlignment
                    }
                    std::cmp::Ordering::Greater => {
                        self.enter_salvage_resync();
                        SalvageGapOutcome::EnteredResync
                    }
                }
            }
            DecoderState::Header { .. }
            | DecoderState::PaxPayload { .. }
            | DecoderState::SparseMap { .. }
            | DecoderState::Resyncing { .. } => {
                self.enter_salvage_resync();
                SalvageGapOutcome::EnteredResync
            }
            DecoderState::EndOfArchive { .. } => unreachable!("handled above"),
        }
    }

    fn handle_salvage_gap_sparse_data(&mut self, missing: u64) -> SalvageGapOutcome {
        let DecoderState::SparseData {
            segments,
            seg_index,
            seg_offset_written,
            pad_remaining,
        } = &mut self.state
        else {
            unreachable!("guarded by caller");
        };
        let mut rem_data = segments[*seg_index].len - *seg_offset_written;
        for seg in &segments[*seg_index + 1..] {
            rem_data = rem_data.saturating_add(seg.len);
        }
        if missing < rem_data {
            let mut skip = missing;
            while skip > 0 {
                let cur_rem = segments[*seg_index].len - *seg_offset_written;
                if skip < cur_rem {
                    *seg_offset_written += skip;
                    skip = 0;
                } else {
                    skip -= cur_rem;
                    *seg_index += 1;
                    *seg_offset_written = 0;
                }
            }
            let target_offset = segments[*seg_index].offset + *seg_offset_written;
            return SalvageGapOutcome::SeekActiveFileTo {
                offset: target_offset,
                missing_bytes: missing,
            };
        }
        let total_left =
            rem_data.saturating_add(u64::try_from(*pad_remaining).expect("usize fits in u64"));
        if missing <= total_left {
            let pad_consumed = usize::try_from(missing - rem_data).expect("<= pad_remaining");
            let new_pad = *pad_remaining - pad_consumed;
            self.state = if new_pad > 0 {
                DecoderState::Padding { remaining: new_pad }
            } else {
                DecoderState::Header {
                    buf: [0u8; TAR_BLOCK_SIZE],
                    filled: 0,
                }
            };
            SalvageGapOutcome::FinishActiveFile {
                missing_file_bytes: rem_data,
                total_missing: missing,
            }
        } else {
            self.enter_salvage_resync();
            SalvageGapOutcome::EnteredResync
        }
    }

    /// Returns `true` if a zero end-of-archive block was decoded.
    #[must_use]
    pub fn saw_eoa(&self) -> bool {
        self.saw_eoa
    }

    /// Feed an arbitrary slice of bytes from the PAX stream into the decoder.
    pub fn feed(
        &mut self,
        mut input: &[u8],
        sink: &mut dyn PaxDecodeSink,
    ) -> Result<(), PaxDecodeError> {
        while !input.is_empty() {
            match &mut self.state {
                DecoderState::Header { buf, filled } => {
                    let take = (TAR_BLOCK_SIZE - *filled).min(input.len());
                    buf[*filled..*filled + take].copy_from_slice(&input[..take]);
                    *filled += take;
                    input = &input[take..];
                    if *filled == TAR_BLOCK_SIZE {
                        let block = *buf;
                        self.handle_header_or_resync(&block, sink)?;
                    }
                }
                DecoderState::Resyncing { .. } => {
                    input = self.feed_resyncing(input, sink)?;
                }
                DecoderState::PaxPayload {
                    is_global,
                    buf,
                    remaining,
                    pad_remaining,
                } => {
                    let take = (*remaining).min(input.len());
                    buf.extend_from_slice(&input[..take]);
                    *remaining -= take;
                    input = &input[take..];
                    if *remaining == 0 {
                        let global = *is_global;
                        let pad = *pad_remaining;
                        let payload = std::mem::take(buf);
                        self.finish_pax_payload(global, &payload, pad, sink)?;
                    }
                }
                DecoderState::FileData {
                    remaining,
                    pad_remaining,
                } => {
                    let take_u64 = (*remaining).min(u64::try_from(input.len()).expect("fits u64"));
                    let take = usize::try_from(take_u64).expect("<= input.len()");
                    sink.write_file_data(&input[..take])
                        .map_err(PaxDecodeError::Sink)?;
                    *remaining -= take_u64;
                    input = &input[take..];
                    if *remaining == 0 {
                        let pad = *pad_remaining;
                        self.finish_file_data(pad, sink)?;
                    }
                }
                DecoderState::SparseMap { .. } => {
                    input = self.feed_sparse_map(input, sink)?;
                }
                DecoderState::SparseData { .. } => {
                    input = self.feed_sparse_data(input, sink)?;
                }
                DecoderState::Padding { remaining } => {
                    let take = (*remaining).min(input.len());
                    *remaining -= take;
                    input = &input[take..];
                    if *remaining == 0 {
                        self.state = DecoderState::Header {
                            buf: [0u8; TAR_BLOCK_SIZE],
                            filled: 0,
                        };
                    }
                }
                DecoderState::EndOfArchive { buf, filled } => {
                    let take = (TAR_BLOCK_SIZE - *filled).min(input.len());
                    buf[*filled..*filled + take].copy_from_slice(&input[..take]);
                    *filled += take;
                    input = &input[take..];
                    if !self.salvage && buf[..*filled].iter().any(|&b| b != 0) {
                        return Err(PaxDecodeError::TrailingGarbageAfterEoa);
                    }
                    if *filled == TAR_BLOCK_SIZE {
                        let block = *buf;
                        *filled = 0;
                        self.handle_eoa_block(&block, sink)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn handle_eoa_block(
        &mut self,
        block: &[u8; TAR_BLOCK_SIZE],
        sink: &mut dyn PaxDecodeSink,
    ) -> Result<(), PaxDecodeError> {
        if is_all_zero(block) {
            return Ok(());
        }
        if !self.salvage {
            return Err(PaxDecodeError::TrailingGarbageAfterEoa);
        }
        sink.on_salvage_warning("non-zero data after EOA marker in salvage mode; resyncing");
        self.next_pax = None;
        self.after_salvage_resync = true;
        if is_valid_resync_header(block) {
            self.handle_header_or_resync(block, sink)
        } else {
            self.state = DecoderState::Resyncing {
                buf: [0u8; TAR_BLOCK_SIZE],
                filled: 0,
                skipped_blocks: 1,
                align_skip: 0,
            };
            Ok(())
        }
    }

    fn feed_resyncing<'a>(
        &mut self,
        input: &'a [u8],
        sink: &mut dyn PaxDecodeSink,
    ) -> Result<&'a [u8], PaxDecodeError> {
        let DecoderState::Resyncing {
            buf,
            filled,
            skipped_blocks,
            align_skip,
        } = &mut self.state
        else {
            unreachable!("guarded by caller");
        };
        if *align_skip > 0 {
            let drop_n = (*align_skip).min(input.len());
            *align_skip -= drop_n;
            return Ok(&input[drop_n..]);
        }
        let take = (TAR_BLOCK_SIZE - *filled).min(input.len());
        buf[*filled..*filled + take].copy_from_slice(&input[..take]);
        *filled += take;
        let rest = &input[take..];
        if *filled == TAR_BLOCK_SIZE {
            let block = *buf;
            if is_valid_resync_header(&block) {
                let skipped = *skipped_blocks;
                if skipped > 0 {
                    sink.on_salvage_warning(&format!(
                        "salvage resynced after skipping {skipped} non-header 512-byte blocks"
                    ));
                }
                self.handle_header_or_resync(&block, sink)?;
            } else {
                *filled = 0;
                *skipped_blocks += 1;
            }
        }
        Ok(rest)
    }

    fn finish_file_data(
        &mut self,
        pad: usize,
        sink: &mut dyn PaxDecodeSink,
    ) -> Result<(), PaxDecodeError> {
        sink.end_file().map_err(PaxDecodeError::Sink)?;
        self.state = if pad > 0 {
            DecoderState::Padding { remaining: pad }
        } else {
            DecoderState::Header {
                buf: [0u8; TAR_BLOCK_SIZE],
                filled: 0,
            }
        };
        Ok(())
    }

    fn feed_sparse_map<'a>(
        &mut self,
        input: &'a [u8],
        sink: &mut dyn PaxDecodeSink,
    ) -> Result<&'a [u8], PaxDecodeError> {
        let DecoderState::SparseMap {
            meta,
            encoded_remaining,
            pad_remaining,
            buf,
            expected_lines,
            lines_seen,
        } = &mut self.state
        else {
            unreachable!("guarded by caller");
        };

        let rem_in_block = TAR_BLOCK_SIZE - (buf.len() % TAR_BLOCK_SIZE);
        let max_take = rem_in_block
            .min(usize::try_from(*encoded_remaining).unwrap_or(usize::MAX))
            .min(input.len());
        if buf.len().saturating_add(max_take) > MAX_SPARSE_MAP_BYTES {
            return self.handle_sparse_map_error(
                format!("GNU.sparse 1.0 map exceeds maximum {MAX_SPARSE_MAP_BYTES} bytes"),
                sink,
                input,
            );
        }

        let old_len = buf.len();
        buf.extend_from_slice(&input[..max_take]);
        *encoded_remaining -= u64::try_from(max_take).expect("usize fits in u64");
        let rest = &input[max_take..];
        *lines_seen += buf[old_len..].split(|&b| b == b'\n').count() - 1;

        if expected_lines.is_none() {
            match parse_sparse_map_segment_count(buf) {
                Ok(Some(count)) => {
                    *expected_lines = Some(1 + count * 2);
                }
                Ok(None) => {}
                Err(msg) => return self.handle_sparse_map_error(msg, sink, rest),
            }
        }

        if buf.len().is_multiple_of(TAR_BLOCK_SIZE) {
            if expected_lines.is_some_and(|exp| *lines_seen >= exp) {
                let map_buf = std::mem::take(buf);
                let data_rem = *encoded_remaining;
                let pad = *pad_remaining;
                let realsize = meta.size;
                let segments = match parse_gnu_sparse_1_0_map(&map_buf, realsize, data_rem) {
                    Ok(segs) => segs,
                    Err(msg) => return self.handle_sparse_map_error(msg, sink, rest),
                };
                let entry_meta = match std::mem::replace(
                    &mut self.state,
                    DecoderState::Header {
                        buf: [0u8; TAR_BLOCK_SIZE],
                        filled: 0,
                    },
                ) {
                    DecoderState::SparseMap { meta, .. } => *meta,
                    _ => unreachable!("checked"),
                };
                sink.begin_entry(entry_meta).map_err(PaxDecodeError::Sink)?;
                sink.mark_active_file_sparse();
                if segments.is_empty() {
                    self.finish_file_data(pad, sink)?;
                } else {
                    self.state = DecoderState::SparseData {
                        segments,
                        seg_index: 0,
                        seg_offset_written: 0,
                        pad_remaining: pad,
                    };
                }
            } else if *encoded_remaining == 0 {
                return self.handle_sparse_map_error(
                    "truncated GNU.sparse 1.0 map before segment list completed".to_owned(),
                    sink,
                    rest,
                );
            }
        } else if *encoded_remaining == 0 {
            return self.handle_sparse_map_error(
                "truncated GNU.sparse 1.0 map block".to_owned(),
                sink,
                rest,
            );
        }
        Ok(rest)
    }

    fn handle_sparse_map_error<'a>(
        &mut self,
        msg: String,
        sink: &mut dyn PaxDecodeSink,
        rest: &'a [u8],
    ) -> Result<&'a [u8], PaxDecodeError> {
        let (path, align_skip) = match &self.state {
            DecoderState::SparseMap { meta, buf, .. } => {
                let rem = buf.len() % TAR_BLOCK_SIZE;
                let to_block = if rem == 0 { 0 } else { TAR_BLOCK_SIZE - rem };
                (meta.path.clone(), to_block)
            }
            _ => (Vec::new(), 0),
        };
        if self.salvage {
            sink.on_salvage_warning(&format!(
                "salvage skipped corrupt GNU.sparse 1.0 map for '{}' ({msg}); file cannot be recovered, scanning for next valid header",
                escape_bytes_for_diagnostic(&path)
            ));
            self.enter_salvage_resync_aligned(align_skip);
            Ok(rest)
        } else {
            Err(PaxDecodeError::InvalidPaxHeader(msg))
        }
    }

    fn feed_sparse_data<'a>(
        &mut self,
        input: &'a [u8],
        sink: &mut dyn PaxDecodeSink,
    ) -> Result<&'a [u8], PaxDecodeError> {
        let DecoderState::SparseData {
            segments,
            seg_index,
            seg_offset_written,
            pad_remaining,
        } = &mut self.state
        else {
            unreachable!("guarded by caller");
        };
        let seg = segments[*seg_index];
        if *seg_offset_written == 0 {
            sink.seek_file_to(seg.offset).map_err(PaxDecodeError::Sink)?;
        }
        let seg_rem = seg.len - *seg_offset_written;
        let take_u64 = seg_rem.min(u64::try_from(input.len()).expect("fits u64"));
        let take = usize::try_from(take_u64).expect("<= input.len()");
        sink.write_file_data(&input[..take])
            .map_err(PaxDecodeError::Sink)?;
        *seg_offset_written += take_u64;
        let rest = &input[take..];
        if *seg_offset_written == seg.len {
            *seg_index += 1;
            *seg_offset_written = 0;
            if *seg_index == segments.len() {
                let pad = *pad_remaining;
                self.finish_file_data(pad, sink)?;
            }
        }
        Ok(rest)
    }

    fn handle_header_or_resync(
        &mut self,
        block: &[u8; TAR_BLOCK_SIZE],
        sink: &mut dyn PaxDecodeSink,
    ) -> Result<(), PaxDecodeError> {
        match self.process_header_block(block, sink) {
            Ok(()) => Ok(()),
            Err(PaxDecodeError::Sink(msg)) => Err(PaxDecodeError::Sink(msg)),
            Err(err) if self.salvage => {
                sink.on_salvage_warning(&format!(
                    "salvage skipped corrupt tar header ({err}); scanning for next valid header"
                ));
                self.enter_salvage_resync();
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    fn finish_pax_payload(
        &mut self,
        is_global: bool,
        payload: &[u8],
        pad: usize,
        sink: &mut dyn PaxDecodeSink,
    ) -> Result<(), PaxDecodeError> {
        let parsed = match parse_pax_records(payload) {
            Ok(p) => p,
            Err(err) if self.salvage => {
                sink.on_salvage_warning(&format!(
                    "salvage skipped corrupt PAX extended header ({err}); scanning for next valid header"
                ));
                self.enter_salvage_resync_aligned(pad);
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        if is_global {
            self.global_pax.merge_from(&parsed);
        } else {
            let entry_ov = self.next_pax.get_or_insert_with(PaxOverrides::default);
            entry_ov.merge_from(&parsed);
        }
        self.state = if pad > 0 {
            DecoderState::Padding { remaining: pad }
        } else {
            DecoderState::Header {
                buf: [0u8; TAR_BLOCK_SIZE],
                filled: 0,
            }
        };
        Ok(())
    }

    /// Validate that the stream ended at a clean boundary (either at EOA or at an exact
    /// 512-byte entry boundary with no pending `'x'` header, supporting isolated non-final slices).
    pub fn finish(&mut self) -> Result<(), PaxDecodeError> {
        if self.next_pax.is_some() {
            return Err(PaxDecodeError::UnexpectedEof(
                "dangling PAX extended header without following entry",
            ));
        }
        match self.state {
            DecoderState::EndOfArchive { buf, filled } => {
                if !self.salvage && buf[..filled].iter().any(|&b| b != 0) {
                    Err(PaxDecodeError::TrailingGarbageAfterEoa)
                } else {
                    Ok(())
                }
            }
            DecoderState::Header { filled: 0, .. } | DecoderState::Resyncing { .. } => Ok(()),
            DecoderState::Header { .. } => Err(PaxDecodeError::UnexpectedEof(
                "truncated 512-byte tar header block",
            )),
            DecoderState::PaxPayload { .. } => Err(PaxDecodeError::UnexpectedEof(
                "truncated PAX extended header payload",
            )),
            DecoderState::FileData { .. } => Err(PaxDecodeError::UnexpectedEof(
                "truncated regular file payload",
            )),
            DecoderState::SparseMap { .. } => Err(PaxDecodeError::UnexpectedEof(
                "truncated GNU.sparse 1.0 map",
            )),
            DecoderState::SparseData { .. } => Err(PaxDecodeError::UnexpectedEof(
                "truncated GNU.sparse 1.0 file payload",
            )),
            DecoderState::Padding { .. } => Err(PaxDecodeError::UnexpectedEof(
                "truncated 512-byte block padding",
            )),
        }
    }

    fn process_header_block(
        &mut self,
        blk: &[u8; TAR_BLOCK_SIZE],
        sink: &mut dyn PaxDecodeSink,
    ) -> Result<(), PaxDecodeError> {
        if is_all_zero(blk) {
            if self.next_pax.is_some() {
                return Err(PaxDecodeError::UnexpectedEof(
                    "PAX extended header followed by zero EOA block",
                ));
            }
            // Stop at the first all-zero 512-byte block (matching GNU tar and bsdtar).
            self.saw_eoa = true;
            self.after_salvage_resync = false;
            self.state = DecoderState::EndOfArchive {
                buf: [0u8; TAR_BLOCK_SIZE],
                filled: 0,
            };
            return Ok(());
        }

        let is_posix_ustar = verify_ustar_header(blk)?;

        let typeflag = blk[156];
        let ustar_size = parse_octal_u64(&blk[124..136], "size")?.unwrap_or(0);

        if typeflag == b'x' || typeflag == b'g' {
            self.after_salvage_resync = false;
            let max_u64 = u64::try_from(MAX_PAX_EXT_HEADER_SIZE).expect("fits u64");
            if ustar_size > max_u64 {
                return Err(PaxDecodeError::PaxHeaderTooLarge(ustar_size));
            }
            let len = usize::try_from(ustar_size).expect("<= 16 MiB fits usize");
            let pad = pad_to_block(ustar_size);
            if len == 0 {
                self.state = DecoderState::Header {
                    buf: [0u8; TAR_BLOCK_SIZE],
                    filled: 0,
                };
            } else {
                self.state = DecoderState::PaxPayload {
                    is_global: typeflag == b'g',
                    buf: Vec::with_capacity(len.min(64 * 1024)),
                    remaining: len,
                    pad_remaining: pad,
                };
            }
            return Ok(());
        }

        let kind = match typeflag {
            b'0' | 0 => PlanKind::Regular,
            b'1' => PlanKind::Hardlink,
            b'2' => PlanKind::Symlink,
            b'3' => PlanKind::CharDevice,
            b'4' => PlanKind::BlockDevice,
            b'5' => PlanKind::Directory,
            b'6' => PlanKind::Fifo,
            other => return Err(PaxDecodeError::UnsupportedTypeflag(other)),
        };

        let mut ov = self.global_pax.clone();
        if let Some(per_entry) = self.next_pax.take() {
            ov.merge_from(&per_entry);
        }

        let is_sparse = ov.has_any_sparse();
        let encoded_size = ov.size.unwrap_or(ustar_size);
        let meta = build_entry_meta(blk, is_posix_ustar, kind, ustar_size, ov)?;
        self.maybe_warn_truncated_bare_ustar(blk, kind, ustar_size, &meta.path, sink);
        if is_sparse {
            let min_map = u64::try_from(TAR_BLOCK_SIZE).expect("512 fits u64");
            if encoded_size < min_map {
                return Err(PaxDecodeError::InvalidPaxHeader(format!(
                    "GNU.sparse 1.0 encoded payload size {encoded_size} is smaller than 512-byte map"
                )));
            }
            self.state = DecoderState::SparseMap {
                meta: Box::new(meta),
                encoded_remaining: encoded_size,
                pad_remaining: pad_to_block(encoded_size),
                buf: Vec::with_capacity(TAR_BLOCK_SIZE),
                expected_lines: None,
                lines_seen: 0,
            };
            return Ok(());
        }
        let file_size = meta.size;
        sink.begin_entry(meta).map_err(PaxDecodeError::Sink)?;

        if kind == PlanKind::Regular {
            if file_size == 0 {
                sink.end_file().map_err(PaxDecodeError::Sink)?;
                self.state = DecoderState::Header {
                    buf: [0u8; TAR_BLOCK_SIZE],
                    filled: 0,
                };
            } else {
                self.state = DecoderState::FileData {
                    remaining: file_size,
                    pad_remaining: pad_to_block(file_size),
                };
            }
        } else {
            self.state = DecoderState::Header {
                buf: [0u8; TAR_BLOCK_SIZE],
                filled: 0,
            };
        }
        Ok(())
    }

    fn maybe_warn_truncated_bare_ustar(
        &mut self,
        blk: &[u8; TAR_BLOCK_SIZE],
        kind: PlanKind,
        ustar_size: u64,
        path: &[u8],
        sink: &mut dyn PaxDecodeSink,
    ) {
        if !self.after_salvage_resync {
            return;
        }
        self.after_salvage_resync = false;
        let is_gnu_sparse_placeholder = path
            .split(|&b| b == b'/')
            .any(|seg| seg.starts_with(b"GNUSparseFile."));
        if is_gnu_sparse_placeholder {
            sink.on_salvage_warning(&format!(
                "salvage recovered '{}' directly after gap without its PAX extended header; file contains raw GNU.sparse map and data segments (original path unknown and duplicate basenames may collide)",
                escape_bytes_for_diagnostic(path)
            ));
            return;
        }
        let ustar_name_full = c_bytes(&blk[0..100]).len() == 100;
        let ustar_link_full = matches!(kind, PlanKind::Hardlink | PlanKind::Symlink)
            && c_bytes(&blk[157..257]).len() == 100;
        let possible_large_file = kind == PlanKind::Regular && ustar_size == 0;
        if ustar_name_full || ustar_link_full || possible_large_file {
            sink.on_salvage_warning(&format!(
                "salvage recovered '{}' directly after gap without a preceding PAX extended header; long path, link target, or >8 GiB size may be truncated",
                escape_bytes_for_diagnostic(path)
            ));
        }
    }
}

fn validate_sparse_overrides(kind: PlanKind, ov: &PaxOverrides) -> Result<Option<u64>, PaxDecodeError> {
    if !ov.has_any_sparse() {
        return Ok(None);
    }
    if ov.sparse_major != Some(1) || ov.sparse_minor != Some(0) {
        return Err(PaxDecodeError::InvalidPaxHeader(
            "unsupported GNU.sparse version (only GNU.sparse 1.0 is supported)".to_owned(),
        ));
    }
    if kind != PlanKind::Regular {
        return Err(PaxDecodeError::InvalidPaxHeader(
            "GNU.sparse 1.0 is only valid for regular files".to_owned(),
        ));
    }
    let Some(realsize) = ov.sparse_realsize else {
        return Err(PaxDecodeError::InvalidPaxHeader(
            "GNU.sparse 1.0 entry missing GNU.sparse.realsize".to_owned(),
        ));
    };
    if realsize > i64::MAX.cast_unsigned() {
        return Err(PaxDecodeError::InvalidPaxHeader(format!(
            "GNU.sparse 1.0 realsize {realsize} exceeds maximum signed 64-bit file offset"
        )));
    }
    Ok(Some(realsize))
}

fn build_entry_meta(
    blk: &[u8; TAR_BLOCK_SIZE],
    is_posix_ustar: bool,
    kind: PlanKind,
    ustar_size: u64,
    ov: PaxOverrides,
) -> Result<PaxEntryMeta, PaxDecodeError> {
    let sparse_realsize = validate_sparse_overrides(kind, &ov)?;

    let path = if let Some(p) = ov.sparse_name.or(ov.path) {
        p
    } else {
        let name = c_bytes(&blk[0..100]);
        // Only POSIX `ustar\0` uses bytes 345..500 as a path prefix; GNU `ustar ` stores
        // atime/ctime and sparse metadata there.
        let prefix = if is_posix_ustar {
            c_bytes(&blk[345..500])
        } else {
            &[]
        };
        if prefix.is_empty() {
            name.to_vec()
        } else {
            let mut joined = Vec::with_capacity(prefix.len() + 1 + name.len());
            joined.extend_from_slice(prefix);
            joined.push(b'/');
            joined.extend_from_slice(name);
            joined
        }
    };
    if path.is_empty() || path.contains(&0) {
        return Err(PaxDecodeError::InvalidEntry(
            "entry path must be non-empty and NUL-free",
        ));
    }

    let mode_u64 = parse_octal_u64(&blk[100..108], "mode")?.unwrap_or(0);
    let mode = u16::try_from(mode_u64 & 0o7777).expect("masked to 12 bits");

    let uid = match ov.uid {
        Some(u) => Some(u),
        None => parse_octal_u32(&blk[108..116], "uid")?,
    };
    let gid = match ov.gid {
        Some(g) => Some(g),
        None => parse_octal_u32(&blk[116..124], "gid")?,
    };

    let size = sparse_realsize.unwrap_or_else(|| ov.size.unwrap_or(ustar_size));
    if kind != PlanKind::Regular && size != 0 {
        return Err(PaxDecodeError::NonRegularHasSize(size));
    }

    let mtime = match ov.mtime {
        Some(ts) => Some(ts),
        None => parse_octal_u64(&blk[136..148], "mtime")?.map(|sec| PlanTimestamp {
            sec: i64::try_from(sec).unwrap_or(i64::MAX),
            nsec: 0,
        }),
    };

    let uname = ov.uname.unwrap_or_else(|| c_bytes(&blk[265..297]).to_vec());
    let gname = ov.gname.unwrap_or_else(|| c_bytes(&blk[297..329]).to_vec());
    if uname.contains(&0) || gname.contains(&0) {
        return Err(PaxDecodeError::InvalidEntry(
            "uname/gname must not contain NUL",
        ));
    }

    let link_target = if matches!(kind, PlanKind::Hardlink | PlanKind::Symlink) {
        let target = ov
            .linkpath
            .unwrap_or_else(|| c_bytes(&blk[157..257]).to_vec());
        if target.is_empty() || target.contains(&0) {
            return Err(PaxDecodeError::InvalidEntry(
                "hardlink/symlink requires non-empty NUL-free link target",
            ));
        }
        Some(target)
    } else {
        None
    };

    let rdev = if matches!(kind, PlanKind::CharDevice | PlanKind::BlockDevice) {
        let major = parse_octal_u32(&blk[329..337], "devmajor")?.unwrap_or(0);
        let minor = parse_octal_u32(&blk[337..345], "devminor")?.unwrap_or(0);
        if major > MAX_RDEV_COMPONENT || minor > MAX_RDEV_COMPONENT {
            return Err(PaxDecodeError::InvalidEntry(
                "device major/minor exceeds USTAR range",
            ));
        }
        Some(PlanDeviceNumber { major, minor })
    } else {
        None
    };

    Ok(PaxEntryMeta {
        path,
        kind,
        mode,
        size,
        mtime,
        uid,
        uname,
        gid,
        gname,
        link_target,
        rdev,
    })
}

fn is_all_zero(block: &[u8; TAR_BLOCK_SIZE]) -> bool {
    block.iter().all(|&b| b == 0)
}

fn pad_to_block(len: u64) -> usize {
    let rem = usize::try_from(len % (TAR_BLOCK_SIZE as u64)).expect("< 512 fits usize");
    if rem == 0 { 0 } else { TAR_BLOCK_SIZE - rem }
}

fn c_bytes(field: &[u8]) -> &[u8] {
    match field.iter().position(|&b| b == 0) {
        Some(pos) => &field[..pos],
        None => field,
    }
}

/// Returns `Ok(true)` for POSIX `ustar\0` (`00`) and `Ok(false)` for GNU `ustar ` (` \0`).
fn verify_ustar_header(blk: &[u8; TAR_BLOCK_SIZE]) -> Result<bool, PaxDecodeError> {
    let stored = parse_octal_u32(&blk[148..156], "chksum")?
        .ok_or(PaxDecodeError::InvalidOctalField { field: "chksum" })?;
    let mut sum = 0u32;
    for (idx, &b) in blk.iter().enumerate() {
        let v = if (148..156).contains(&idx) { b' ' } else { b };
        sum += u32::from(v);
    }
    if sum != stored {
        return Err(PaxDecodeError::InvalidChecksum {
            expected: stored,
            actual: sum,
        });
    }
    let magic = &blk[257..263];
    let version = &blk[263..265];
    if magic == b"ustar\0" && version == b"00" {
        Ok(true)
    } else if magic == b"ustar " && version == b" \0" {
        Ok(false)
    } else {
        Err(PaxDecodeError::InvalidMagic)
    }
}

fn is_valid_resync_header(blk: &[u8; TAR_BLOCK_SIZE]) -> bool {
    if is_all_zero(blk) {
        return false;
    }
    if verify_ustar_header(blk).is_err() {
        return false;
    }
    matches!(
        blk[156],
        b'0' | 0 | b'1' | b'2' | b'3' | b'4' | b'5' | b'6' | b'x' | b'g'
    )
}

fn parse_octal_u64(field: &[u8], name: &'static str) -> Result<Option<u64>, PaxDecodeError> {
    // Trim leading spaces/NULs and stop at trailing space/NUL.
    let trimmed = field
        .iter()
        .copied()
        .skip_while(|&b| b == b' ' || b == 0)
        .take_while(|&b| b != 0 && b != b' ')
        .collect::<Vec<_>>();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let mut val = 0u64;
    for b in trimmed {
        if !(b'0'..=b'7').contains(&b) {
            return Err(PaxDecodeError::InvalidOctalField { field: name });
        }
        val = val
            .checked_mul(8)
            .and_then(|v| v.checked_add(u64::from(b - b'0')))
            .ok_or(PaxDecodeError::InvalidOctalField { field: name })?;
    }
    Ok(Some(val))
}

fn parse_octal_u32(field: &[u8], name: &'static str) -> Result<Option<u32>, PaxDecodeError> {
    match parse_octal_u64(field, name)? {
        None => Ok(None),
        Some(v) => u32::try_from(v)
            .map(Some)
            .map_err(|_| PaxDecodeError::InvalidOctalField { field: name }),
    }
}

fn parse_pax_records(payload: &[u8]) -> Result<PaxOverrides, PaxDecodeError> {
    let mut ov = PaxOverrides::default();
    let mut pos = 0usize;
    while pos < payload.len() {
        let rest = &payload[pos..];
        let Some(sp) = rest.iter().position(|&b| b == b' ') else {
            return Err(PaxDecodeError::InvalidPaxHeader(
                "missing space after record length".to_owned(),
            ));
        };
        if sp == 0 {
            return Err(PaxDecodeError::InvalidPaxHeader(
                "empty record length".to_owned(),
            ));
        }
        let len_str = std::str::from_utf8(&rest[..sp])
            .map_err(|_| PaxDecodeError::InvalidPaxHeader("non-ASCII record length".to_owned()))?;
        let rec_len: usize = len_str
            .parse()
            .map_err(|_| PaxDecodeError::InvalidPaxHeader(format!("invalid length '{len_str}'")))?;
        if rec_len <= sp + 2 || rec_len > rest.len() {
            return Err(PaxDecodeError::InvalidPaxHeader(format!(
                "record length {rec_len} out of bounds (remaining {})",
                rest.len()
            )));
        }
        let rec = &rest[..rec_len];
        if *rec.last().expect("non-empty") != b'\n' {
            return Err(PaxDecodeError::InvalidPaxHeader(
                "record missing trailing newline".to_owned(),
            ));
        }
        let body = &rec[sp + 1..rec_len - 1];
        let Some(eq) = body.iter().position(|&b| b == b'=') else {
            return Err(PaxDecodeError::InvalidPaxHeader(
                "record missing '=' separator".to_owned(),
            ));
        };
        let key = &body[..eq];
        let val = &body[eq + 1..];
        apply_pax_keyword(&mut ov, key, val)?;
        pos += rec_len;
    }
    Ok(ov)
}

fn apply_pax_keyword(
    ov: &mut PaxOverrides,
    key: &[u8],
    val: &[u8],
) -> Result<(), PaxDecodeError> {
    match key {
        b"path" => {
            if val.is_empty() || val.contains(&0) {
                return Err(PaxDecodeError::InvalidPaxHeader(
                    "PAX path must be non-empty and NUL-free".to_owned(),
                ));
            }
            ov.path = Some(val.to_vec());
        }
        b"linkpath" => {
            if val.is_empty() || val.contains(&0) {
                return Err(PaxDecodeError::InvalidPaxHeader(
                    "PAX linkpath must be non-empty and NUL-free".to_owned(),
                ));
            }
            ov.linkpath = Some(val.to_vec());
        }
        b"size" => {
            let s = std::str::from_utf8(val)
                .map_err(|_| PaxDecodeError::InvalidPaxHeader("non-UTF-8 PAX size".to_owned()))?;
            let n = s
                .parse::<u64>()
                .map_err(|_| PaxDecodeError::InvalidPaxHeader(format!("invalid PAX size '{s}'")))?;
            ov.size = Some(n);
        }
        b"uid" => {
            let s = std::str::from_utf8(val)
                .map_err(|_| PaxDecodeError::InvalidPaxHeader("non-UTF-8 PAX uid".to_owned()))?;
            let n = s
                .parse::<u32>()
                .map_err(|_| PaxDecodeError::InvalidPaxHeader(format!("invalid PAX uid '{s}'")))?;
            ov.uid = Some(n);
        }
        b"gid" => {
            let s = std::str::from_utf8(val)
                .map_err(|_| PaxDecodeError::InvalidPaxHeader("non-UTF-8 PAX gid".to_owned()))?;
            let n = s
                .parse::<u32>()
                .map_err(|_| PaxDecodeError::InvalidPaxHeader(format!("invalid PAX gid '{s}'")))?;
            ov.gid = Some(n);
        }
        b"uname" => {
            if val.contains(&0) {
                return Err(PaxDecodeError::InvalidPaxHeader(
                    "PAX uname must not contain NUL".to_owned(),
                ));
            }
            ov.uname = Some(val.to_vec());
        }
        b"gname" => {
            if val.contains(&0) {
                return Err(PaxDecodeError::InvalidPaxHeader(
                    "PAX gname must not contain NUL".to_owned(),
                ));
            }
            ov.gname = Some(val.to_vec());
        }
        b"mtime" => {
            let s = std::str::from_utf8(val).map_err(|_| {
                PaxDecodeError::InvalidPaxHeader("non-UTF-8 PAX mtime".to_owned())
            })?;
            ov.mtime = Some(parse_pax_mtime(s)?);
        }
        k if k.starts_with(b"GNU.sparse.") => apply_sparse_pax_keyword(ov, k, val)?,
        _ => {
            // Per POSIX.1-2001, `hdrcharset` (paths/names are always opaque bytes) and any
            // unrecognized PAX extended header keywords are ignored.
        }
    }
    Ok(())
}

fn apply_sparse_pax_keyword(
    ov: &mut PaxOverrides,
    key: &[u8],
    val: &[u8],
) -> Result<(), PaxDecodeError> {
    match key {
        b"GNU.sparse.major" => {
            let s = std::str::from_utf8(val).map_err(|_| {
                PaxDecodeError::InvalidPaxHeader("non-UTF-8 GNU.sparse.major".to_owned())
            })?;
            let n = s.parse::<u32>().map_err(|_| {
                PaxDecodeError::InvalidPaxHeader(format!("invalid GNU.sparse.major '{s}'"))
            })?;
            ov.sparse_major = Some(n);
        }
        b"GNU.sparse.minor" => {
            let s = std::str::from_utf8(val).map_err(|_| {
                PaxDecodeError::InvalidPaxHeader("non-UTF-8 GNU.sparse.minor".to_owned())
            })?;
            let n = s.parse::<u32>().map_err(|_| {
                PaxDecodeError::InvalidPaxHeader(format!("invalid GNU.sparse.minor '{s}'"))
            })?;
            ov.sparse_minor = Some(n);
        }
        b"GNU.sparse.name" => {
            if val.is_empty() || val.contains(&0) {
                return Err(PaxDecodeError::InvalidPaxHeader(
                    "GNU.sparse.name must be non-empty and NUL-free".to_owned(),
                ));
            }
            ov.sparse_name = Some(val.to_vec());
        }
        b"GNU.sparse.realsize" => {
            let s = std::str::from_utf8(val).map_err(|_| {
                PaxDecodeError::InvalidPaxHeader("non-UTF-8 GNU.sparse.realsize".to_owned())
            })?;
            let n = s.parse::<u64>().map_err(|_| {
                PaxDecodeError::InvalidPaxHeader(format!("invalid GNU.sparse.realsize '{s}'"))
            })?;
            ov.sparse_realsize = Some(n);
        }
        _ => {
            // Reject unsupported GNU sparse 0.0 / 0.1 keywords instead of silently extracting
            // truncated/renamed `GNUSparseFile.*` placeholders.
            return Err(PaxDecodeError::InvalidPaxHeader(
                "unsupported GNU sparse PAX format (only GNU.sparse 1.0 is supported)".to_owned(),
            ));
        }
    }
    Ok(())
}

/// Parse a POSIX.1-2001 PAX decimal timestamp string (including negative sub-second values
/// such as `"-0.75"` -> `{ sec: -1, nsec: 250_000_000 }` and `i64::MIN`).
pub fn parse_pax_mtime(text: &str) -> Result<PlanTimestamp, PaxDecodeError> {
    if text.is_empty() {
        return Err(PaxDecodeError::InvalidPaxHeader(
            "empty PAX mtime".to_owned(),
        ));
    }
    let (neg, unsigned_str) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (int_str, frac_str) = match unsigned_str.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (unsigned_str, None),
    };
    if int_str.is_empty() || !int_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(PaxDecodeError::InvalidPaxHeader(format!(
            "invalid PAX mtime '{text}'"
        )));
    }
    let mag: u64 = int_str
        .parse()
        .map_err(|_| PaxDecodeError::InvalidPaxHeader(format!("PAX mtime overflow '{text}'")))?;

    let frac_nsec = if let Some(frac) = frac_str {
        if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return Err(PaxDecodeError::InvalidPaxHeader(format!(
                "invalid PAX mtime fraction '{text}'"
            )));
        }
        let mut nsec = 0u32;
        let mut scale = 100_000_000u32;
        for b in frac.bytes().take(9) {
            nsec += u32::from(b - b'0') * scale;
            scale /= 10;
        }
        nsec
    } else {
        0
    };

    if !neg {
        let sec = i64::try_from(mag)
            .map_err(|_| PaxDecodeError::InvalidPaxHeader(format!("PAX mtime overflow '{text}'")))?;
        return Ok(PlanTimestamp {
            sec,
            nsec: frac_nsec,
        });
    }

    if frac_nsec == 0 {
        let min_mag = i64::MIN.unsigned_abs();
        if mag > min_mag {
            return Err(PaxDecodeError::InvalidPaxHeader(format!(
                "PAX mtime underflow '{text}'"
            )));
        }
        let sec = if mag == min_mag {
            i64::MIN
        } else {
            -i64::try_from(mag).expect("< i64::MIN.unsigned_abs() fits i64")
        };
        return Ok(PlanTimestamp { sec, nsec: 0 });
    }

    // Negative fractional timestamp: -(mag + frac) = -(mag + 1) + (1e9 - frac_nsec).
    let max_subsec_mag = i64::MAX.cast_unsigned(); // 2^63 - 1 => -(mag + 1) == i64::MIN
    if mag > max_subsec_mag {
        return Err(PaxDecodeError::InvalidPaxHeader(format!(
            "PAX mtime underflow '{text}'"
        )));
    }
    let sec = -i64::try_from(mag).expect("<= i64::MAX fits i64") - 1;
    Ok(PlanTimestamp {
        sec,
        nsec: 1_000_000_000 - frac_nsec,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pax_codec::{format_pax_mtime, write_entry_bytes, write_eoa_marker};

    #[derive(Default)]
    struct CollectSink {
        entries: Vec<(PaxEntryMeta, Vec<u8>)>,
        active: Option<(PaxEntryMeta, Vec<u8>, usize, bool)>,
        warnings: Vec<String>,
    }

    impl PaxDecodeSink for CollectSink {
        fn begin_entry(&mut self, meta: PaxEntryMeta) -> Result<(), String> {
            if meta.kind == PlanKind::Regular {
                self.active = Some((meta, Vec::new(), 0, false));
            } else {
                self.entries.push((meta, Vec::new()));
            }
            Ok(())
        }
        fn write_file_data(&mut self, data: &[u8]) -> Result<(), String> {
            let (_, buf, pos, _) = self.active.as_mut().expect("active regular file");
            let end = *pos + data.len();
            if buf.len() < end {
                buf.resize(end, 0);
            }
            buf[*pos..end].copy_from_slice(data);
            *pos = end;
            Ok(())
        }
        fn seek_file_to(&mut self, offset: u64) -> Result<(), String> {
            let (_, buf, pos, _) = self.active.as_mut().expect("active regular file");
            let off = usize::try_from(offset).expect("test offset fits usize");
            if buf.len() < off {
                buf.resize(off, 0);
            }
            *pos = off;
            Ok(())
        }
        fn mark_active_file_sparse(&mut self) {
            if let Some(active) = self.active.as_mut() {
                active.3 = true;
            }
        }
        fn end_file(&mut self) -> Result<(), String> {
            let (meta, mut buf, _, is_sparse) = self.active.take().expect("active regular file");
            if is_sparse {
                buf.resize(usize::try_from(meta.size).expect("test size fits usize"), 0);
            }
            self.entries.push((meta, buf));
            Ok(())
        }
        fn on_salvage_warning(&mut self, msg: &str) {
            self.warnings.push(msg.to_owned());
        }
    }

    #[test]
    fn pax_mtime_parse_and_format_exact_roundtrip() {
        let cases = [
            PlanTimestamp { sec: 0, nsec: 0 },
            PlanTimestamp {
                sec: 1_718_400_000,
                nsec: 500_000_000,
            },
            PlanTimestamp {
                sec: -1,
                nsec: 250_000_000,
            },
            PlanTimestamp {
                sec: -2,
                nsec: 750_000_000,
            },
            PlanTimestamp { sec: -2, nsec: 0 },
            PlanTimestamp {
                sec: i64::MIN,
                nsec: 0,
            },
            PlanTimestamp {
                sec: i64::MIN,
                nsec: 500_000_000,
            },
            PlanTimestamp {
                sec: i64::MAX,
                nsec: 999_999_999,
            },
        ];
        for ts in cases {
            let formatted = format_pax_mtime(ts);
            let parsed = parse_pax_mtime(&formatted).unwrap();
            assert_eq!(parsed, ts, "formatted={formatted}");
        }
        assert_eq!(parse_pax_mtime("-0.0").unwrap(), PlanTimestamp { sec: 0, nsec: 0 });
        assert_eq!(
            parse_pax_mtime("-1.000").unwrap(),
            PlanTimestamp { sec: -1, nsec: 0 }
        );
    }

    #[test]
    fn decoder_handles_chunked_1byte_streaming_opaque_paths_and_rejects_corruption() {
        let mut stream = Vec::new();
        let file_meta = PaxEntryMeta {
            path: b"dir/\xffnonutf8-\n-file.bin".to_vec(),
            kind: PlanKind::Regular,
            mode: 0o1640,
            size: 13,
            mtime: Some(PlanTimestamp {
                sec: -1,
                nsec: 250_000_000,
            }),
            uid: Some(3_000_000),
            uname: b"alice".to_vec(),
            gid: Some(4_000_000),
            gname: b"staff".to_vec(),
            link_target: None,
            rdev: None,
        };
        write_entry_bytes(&file_meta, b"hello-payload", &mut stream).unwrap();
        let sym_meta = PaxEntryMeta {
            path: b"dir/sym".to_vec(),
            kind: PlanKind::Symlink,
            mode: 0o777,
            size: 0,
            mtime: Some(PlanTimestamp {
                sec: 1_700_000_000,
                nsec: 0,
            }),
            uid: Some(1000),
            uname: Vec::new(),
            gid: Some(1000),
            gname: Vec::new(),
            link_target: Some(b"../target".to_vec()),
            rdev: None,
        };
        write_entry_bytes(&sym_meta, &[], &mut stream).unwrap();
        write_eoa_marker(&mut stream).unwrap();

        // Feed 1 byte at a time to exercise every state transition boundary.
        let mut dec = PaxStreamDecoder::new();
        let mut sink = CollectSink::default();
        for b in &stream {
            dec.feed(std::slice::from_ref(b), &mut sink).unwrap();
        }
        dec.finish().unwrap();
        assert!(dec.saw_eoa());
        assert_eq!(sink.entries.len(), 2);
        assert_eq!(sink.entries[0].0, file_meta);
        assert_eq!(sink.entries[0].1, b"hello-payload");
        assert_eq!(sink.entries[1].0, sym_meta);

        // Corrupt checksum must fail.
        let mut bad = stream.clone();
        bad[10] ^= 0xff;
        let mut bad_dec = PaxStreamDecoder::new();
        let mut bad_sink = CollectSink::default();
        assert!(matches!(
            bad_dec.feed(&bad, &mut bad_sink),
            Err(PaxDecodeError::InvalidChecksum { .. })
        ));

        // Truncated payload must fail at finish().
        let mut trunc_dec = PaxStreamDecoder::new();
        let mut trunc_sink = CollectSink::default();
        trunc_dec.feed(&stream[..stream.len() - 1030], &mut trunc_sink).unwrap();
        assert!(matches!(
            trunc_dec.finish(),
            Err(PaxDecodeError::UnexpectedEof(_))
        ));
    }

    #[test]
    fn rejects_gnu_sparse_ignores_gnu_prefix_bytes_and_stops_at_first_zero_block() {
        use crate::pax_codec::encode_pax_record;

        // Unsupported GNU sparse 0.0 / 0.1 PAX keywords (such as GNU.sparse.map) must fail explicitly.
        let mut sparse_payload = Vec::new();
        sparse_payload.extend_from_slice(&encode_pax_record(b"GNU.sparse.map", b"0,4096"));
        assert!(matches!(
            parse_pax_records(&sparse_payload),
            Err(PaxDecodeError::InvalidPaxHeader(ref m)) if m.contains("sparse")
        ));

        // GNU magic `ustar  \0` must NOT read bytes 345..500 (atime/ctime) as path prefix.
        let mut gnu_blk = [0u8; TAR_BLOCK_SIZE];
        gnu_blk[0..9].copy_from_slice(b"plain.txt");
        gnu_blk[100..108].copy_from_slice(b"0000644\0");
        gnu_blk[108..116].copy_from_slice(b"0001000\0");
        gnu_blk[116..124].copy_from_slice(b"0001000\0");
        gnu_blk[124..136].copy_from_slice(b"00000000000\0");
        gnu_blk[136..148].copy_from_slice(b"00000000000\0");
        gnu_blk[148..156].fill(b' ');
        gnu_blk[156] = b'0';
        gnu_blk[257..263].copy_from_slice(b"ustar ");
        gnu_blk[263..265].copy_from_slice(b" \0");
        // Put GNU atime digits at offset 345..357 (where POSIX prefix lives).
        gnu_blk[345..357].copy_from_slice(b"14567012345\0");
        let sum: u32 = gnu_blk.iter().map(|&b| u32::from(b)).sum();
        gnu_blk[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());

        let mut stream = gnu_blk.to_vec();
        // A single all-zero 512B block ends the archive (matching GNU tar / bsdtar).
        stream.extend_from_slice(&[0u8; TAR_BLOCK_SIZE]);
        let mut dec = PaxStreamDecoder::new();
        let mut sink = CollectSink::default();
        dec.feed(&stream, &mut sink).unwrap();
        dec.finish().unwrap();
        assert!(dec.saw_eoa());
        assert_eq!(sink.entries.len(), 1);
        assert_eq!(sink.entries[0].0.path, b"plain.txt");
    }

    #[test]
    fn salvage_eoa_resync_stays_512_aligned_across_unaligned_chunks() {
        let m1 = PaxEntryMeta {
            path: b"first.txt".to_vec(),
            kind: PlanKind::Regular,
            mode: 0o644,
            size: 5,
            mtime: Some(PlanTimestamp { sec: 1_700_000_000, nsec: 0 }),
            uid: Some(1000),
            uname: Vec::new(),
            gid: Some(1000),
            gname: Vec::new(),
            link_target: None,
            rdev: None,
        };
        let m2 = PaxEntryMeta {
            path: b"second.txt".to_vec(),
            ..m1.clone()
        };
        let mut stream = Vec::new();
        write_entry_bytes(&m1, b"11111", &mut stream).unwrap();
        write_eoa_marker(&mut stream).unwrap();
        // Extra zero block followed by a valid entry after EOA.
        stream.extend_from_slice(&[0u8; TAR_BLOCK_SIZE]);
        write_entry_bytes(&m2, b"22222", &mut stream).unwrap();
        write_eoa_marker(&mut stream).unwrap();

        // Feed in 73-byte unaligned chunks so chunk boundaries cross inside the EOA zero padding.
        let mut dec = PaxStreamDecoder::with_salvage(true);
        let mut sink = CollectSink::default();
        for chunk in stream.chunks(73) {
            dec.feed(chunk, &mut sink).unwrap();
        }
        dec.finish().unwrap();
        assert_eq!(sink.entries.len(), 2);
        assert_eq!(sink.entries[0].0.path, b"first.txt");
        assert_eq!(sink.entries[0].1, b"11111");
        assert_eq!(sink.entries[1].0.path, b"second.txt");
        assert_eq!(sink.entries[1].1, b"22222");
    }

    #[test]
    fn salvage_gap_guards_i64_max_underflow_and_warns_truncated_bare_ustar_only() {
        // missing < remaining with missing > i64::MAX must enter resync without underflow.
        let mut dec = PaxStreamDecoder::with_salvage(true);
        dec.state = DecoderState::FileData {
            remaining: u64::MAX,
            pad_remaining: 0,
        };
        assert_eq!(
            dec.handle_salvage_gap(Some(u64::MAX - 1)),
            SalvageGapOutcome::EnteredResync
        );

        let base_meta = PaxEntryMeta {
            path: b"short_int_sec.txt".to_vec(),
            kind: PlanKind::Regular,
            mode: 0o644,
            size: 2,
            mtime: Some(PlanTimestamp {
                sec: 1_700_000_000,
                nsec: 0,
            }),
            uid: Some(1000),
            uname: Vec::new(),
            gid: Some(1000),
            gname: Vec::new(),
            link_target: None,
            rdev: None,
        };

        // 1. Short-name non-empty integer-second file after resync MUST NOT emit false warning.
        let mut short_stream = Vec::new();
        write_entry_bytes(&base_meta, b"ok", &mut short_stream).unwrap();
        write_eoa_marker(&mut short_stream).unwrap();
        let mut dec_short = PaxStreamDecoder::with_salvage(true);
        dec_short.enter_salvage_resync();
        let mut sink_short = CollectSink::default();
        dec_short.feed(&short_stream, &mut sink_short).unwrap();
        dec_short.finish().unwrap();
        assert_eq!(sink_short.entries.len(), 1);
        assert!(
            sink_short.warnings.is_empty(),
            "unexpected false-positive warning on normal short USTAR entry: {:?}",
            sink_short.warnings
        );

        // 2. Full 100-byte USTAR name (e.g. lost PAX 'x' header) MUST emit truncation warning.
        let long_name = vec![b'a'; 100];
        let mut trunc_stream = Vec::new();
        write_entry_bytes(
            &PaxEntryMeta {
                path: long_name,
                ..base_meta.clone()
            },
            b"ok",
            &mut trunc_stream,
        )
        .unwrap();
        write_eoa_marker(&mut trunc_stream).unwrap();
        let mut dec_trunc = PaxStreamDecoder::with_salvage(true);
        dec_trunc.enter_salvage_resync();
        let mut sink_trunc = CollectSink::default();
        dec_trunc.feed(&trunc_stream, &mut sink_trunc).unwrap();
        dec_trunc.finish().unwrap();
        assert!(
            sink_trunc
                .warnings
                .iter()
                .any(|w| w.contains("without a preceding PAX")),
            "expected truncation warning for 100-byte USTAR name, got {:?}",
            sink_trunc.warnings
        );

        // 3. Zero-size regular file after resync (may hide >8 GiB PAX size) MUST emit warning.
        let mut zero_stream = Vec::new();
        write_entry_bytes(
            &PaxEntryMeta {
                path: b"maybe_huge.img".to_vec(),
                size: 0,
                ..base_meta
            },
            &[],
            &mut zero_stream,
        )
        .unwrap();
        write_eoa_marker(&mut zero_stream).unwrap();
        let mut dec_zero = PaxStreamDecoder::with_salvage(true);
        dec_zero.enter_salvage_resync();
        let mut sink_zero = CollectSink::default();
        dec_zero.feed(&zero_stream, &mut sink_zero).unwrap();
        dec_zero.finish().unwrap();
        assert!(
            sink_zero
                .warnings
                .iter()
                .any(|w| w.contains("maybe_huge.img") && w.contains("without a preceding PAX")),
            "expected truncation warning for zero-size bare USTAR entry, got {:?}",
            sink_zero.warnings
        );
    }

    #[test]
    fn decodes_gnu_sparse_1_0_1byte_multi_block_map_all_hole_and_salvage() {
        use crate::pax_codec::{encode_sparse_entry_header, write_block_padding};
        use crate::sparse::encode_gnu_sparse_1_0_map;

        // Build an 80-segment sparse file (multi-block >512B map!) with non-512B segment lengths
        // and an opaque non-UTF-8 pathname.
        let realsize = 80 * 8192 + 5000u64;
        let mut expected = vec![0u8; usize::try_from(realsize).unwrap()];
        let mut segs = Vec::new();
        let mut payload = Vec::new();
        for i in 0..80u64 {
            let off = i * 8192 + 123;
            let len = 100 + (i % 37);
            let fill = u8::try_from((i % 250) + 1).unwrap();
            let s = usize::try_from(off).unwrap();
            let l = usize::try_from(len).unwrap();
            expected[s..s + l].fill(fill);
            payload.extend_from_slice(&expected[s..s + l]);
            segs.push(SparseSegment { offset: off, len });
        }
        let map = encode_gnu_sparse_1_0_map(&segs, realsize);
        assert!(map.len() >= 1024, "expected multi-block sparse map");
        let enc_size = u64::try_from(map.len() + payload.len()).unwrap();
        let meta = PaxEntryMeta {
            path: b"dir/sp_\xff_multi.bin".to_vec(),
            kind: PlanKind::Regular,
            mode: 0o640,
            size: realsize,
            mtime: Some(PlanTimestamp { sec: 1_700_000_000, nsec: 250_000_000 }),
            uid: Some(1000),
            uname: Vec::new(),
            gid: Some(1000),
            gname: Vec::new(),
            link_target: None,
            rdev: None,
        };
        let mut stream = encode_sparse_entry_header(&meta, enc_size).unwrap();
        stream.extend_from_slice(&map);
        stream.extend_from_slice(&payload);
        write_block_padding(enc_size, &mut stream).unwrap();

        // Add all-hole sparse file (128 KiB, 0 data segments) + trailing normal file.
        let hole_meta = PaxEntryMeta {
            path: b"all_hole.bin".to_vec(),
            size: 128 * 1024,
            ..meta.clone()
        };
        let hole_map = encode_gnu_sparse_1_0_map(&[], hole_meta.size);
        stream.extend_from_slice(&encode_sparse_entry_header(&hole_meta, 512).unwrap());
        stream.extend_from_slice(&hole_map);
        let after_meta = PaxEntryMeta {
            path: b"after.txt".to_vec(),
            size: 4,
            ..meta
        };
        write_entry_bytes(&after_meta, b"done", &mut stream).unwrap();
        write_eoa_marker(&mut stream).unwrap();

        // Feed 1 byte at a time.
        let mut dec = PaxStreamDecoder::new();
        let mut sink = CollectSink::default();
        for b in &stream {
            dec.feed(std::slice::from_ref(b), &mut sink).unwrap();
        }
        dec.finish().unwrap();
        assert_eq!(sink.entries.len(), 3);
        assert_eq!(sink.entries[0].0.path, b"dir/sp_\xff_multi.bin");
        assert_eq!(sink.entries[0].1, expected);
        assert_eq!(sink.entries[1].0.path, b"all_hole.bin");
        assert_eq!(sink.entries[1].1, vec![0u8; 128 * 1024]);
        assert_eq!(sink.entries[2].1, b"done");

        // Corrupt map bytes in salvage mode must skip and still recover `after.txt`.
        let mut bad = stream;
        let hdr_len = encode_sparse_entry_header(&hole_meta, 512).unwrap().len();
        bad[hdr_len..hdr_len + 16].copy_from_slice(b"NOT_A_SPARSE_MAP");
        let mut bad_normal = PaxStreamDecoder::new();
        assert!(bad_normal.feed(&bad, &mut CollectSink::default()).is_err());
        let mut bad_salv = PaxStreamDecoder::with_salvage(true);
        let mut salv_sink = CollectSink::default();
        bad_salv.feed(&bad, &mut salv_sink).unwrap();
        bad_salv.finish().unwrap();
        assert!(salv_sink.entries.iter().any(|(m, d)| m.path == b"after.txt" && d == b"done"));
    }

    #[test]
    fn salvage_warns_on_gnu_sparse_bare_ustar_placeholder() {
        use crate::pax_codec::{encode_sparse_entry_header, write_block_padding};
        use crate::sparse::encode_gnu_sparse_1_0_map;

        let base_meta = PaxEntryMeta {
            path: b"vm/disk.img".to_vec(),
            kind: PlanKind::Regular,
            mode: 0o640,
            size: 1024 * 1024,
            mtime: Some(PlanTimestamp {
                sec: 1_700_000_000,
                nsec: 0,
            }),
            uid: Some(1000),
            uname: Vec::new(),
            gid: Some(1000),
            gname: Vec::new(),
            link_target: None,
            rdev: None,
        };
        let segs = [SparseSegment { offset: 0, len: 4096 }];
        let map = encode_gnu_sparse_1_0_map(&segs, base_meta.size);
        let data = vec![0x5Au8; 4096];
        let enc_size = u64::try_from(map.len() + data.len()).unwrap();
        let hdr = encode_sparse_entry_header(&base_meta, enc_size).unwrap();

        // Dropped PAX 'x' header leaves bare USTAR `GNUSparseFile.0/disk.img`: keep & warn.
        let mut bare = hdr[hdr.len() - TAR_BLOCK_SIZE..].to_vec();
        bare.extend_from_slice(&map);
        bare.extend_from_slice(&data);
        write_block_padding(enc_size, &mut bare).unwrap();
        write_eoa_marker(&mut bare).unwrap();
        let mut dec_bare = PaxStreamDecoder::with_salvage(true);
        dec_bare.enter_salvage_resync();
        let mut sink_bare = CollectSink::default();
        dec_bare.feed(&bare, &mut sink_bare).unwrap();
        dec_bare.finish().unwrap();
        assert_eq!(sink_bare.entries.len(), 1);
        assert_eq!(sink_bare.entries[0].0.path, b"GNUSparseFile.0/disk.img");
        assert!(sink_bare.warnings.iter().any(|w| {
            w.contains("GNUSparseFile.0/disk.img") && w.contains("raw GNU.sparse map")
        }));

        // Also match bsdtar long-path style `dir/GNUSparseFile.0/disk.img`.
        let mut nested_bare = Vec::new();
        write_entry_bytes(
            &PaxEntryMeta {
                path: b"dir/GNUSparseFile.0/disk.img".to_vec(),
                size: 4,
                ..base_meta
            },
            b"data",
            &mut nested_bare,
        )
        .unwrap();
        write_eoa_marker(&mut nested_bare).unwrap();
        let mut dec_nested = PaxStreamDecoder::with_salvage(true);
        dec_nested.enter_salvage_resync();
        let mut sink_nested = CollectSink::default();
        dec_nested.feed(&nested_bare, &mut sink_nested).unwrap();
        dec_nested.finish().unwrap();
        assert!(sink_nested.warnings.iter().any(|w| {
            w.contains("dir/GNUSparseFile.0/disk.img") && w.contains("raw GNU.sparse map")
        }));
    }

    #[test]
    fn salvage_sparse_map_gap_and_unaligned_corrupt_map_resync() {
        use crate::pax_codec::{encode_sparse_entry_header, write_block_padding};
        use crate::sparse::encode_gnu_sparse_1_0_map;

        let base_meta = PaxEntryMeta {
            path: b"vm/disk.img".to_vec(),
            kind: PlanKind::Regular,
            mode: 0o640,
            size: 1024 * 1024,
            mtime: Some(PlanTimestamp {
                sec: 1_700_000_000,
                nsec: 0,
            }),
            uid: Some(1000),
            uname: Vec::new(),
            gid: Some(1000),
            gname: Vec::new(),
            link_target: None,
            rdev: None,
        };
        let segs = [SparseSegment { offset: 0, len: 4096 }];
        let map = encode_gnu_sparse_1_0_map(&segs, base_meta.size);
        let data = vec![0x5Au8; 4096];
        let enc_size = u64::try_from(map.len() + data.len()).unwrap();
        let hdr = encode_sparse_entry_header(&base_meta, enc_size).unwrap();

        // 1. Salvage gap interrupting SparseMap returns AbortedSparseMap naming the file.
        let mut dec_gap = PaxStreamDecoder::with_salvage(true);
        let mut sink_gap = CollectSink::default();
        dec_gap.feed(&hdr, &mut sink_gap).unwrap();
        dec_gap.feed(&map[..100], &mut sink_gap).unwrap();
        assert_eq!(
            dec_gap.pending_sparse_map_path(),
            Some(b"vm/disk.img".as_slice())
        );
        assert_eq!(
            dec_gap.handle_salvage_gap(Some(4096)),
            SalvageGapOutcome::AbortedSparseMap {
                path: b"vm/disk.img".to_vec()
            }
        );

        // 2. Corrupt sparse map fed in unaligned 73-byte chunks stays 512B-aligned and names path.
        let mut corrupt = hdr;
        let map_off = corrupt.len();
        corrupt.extend_from_slice(&map);
        corrupt.extend_from_slice(&data);
        write_block_padding(enc_size, &mut corrupt).unwrap();
        corrupt[map_off..map_off + 12].copy_from_slice(b"BAD_MAP_DATA");
        write_entry_bytes(
            &PaxEntryMeta {
                path: b"after.txt".to_vec(),
                size: 4,
                ..base_meta
            },
            b"done",
            &mut corrupt,
        )
        .unwrap();
        write_eoa_marker(&mut corrupt).unwrap();
        let mut dec_73 = PaxStreamDecoder::with_salvage(true);
        let mut sink_73 = CollectSink::default();
        for chunk in corrupt.chunks(73) {
            dec_73.feed(chunk, &mut sink_73).unwrap();
        }
        dec_73.finish().unwrap();
        assert!(
            sink_73
                .warnings
                .iter()
                .any(|w| w.contains("vm/disk.img") && w.contains("corrupt GNU.sparse 1.0 map")),
            "expected corrupt map warning naming vm/disk.img, got {:?}",
            sink_73.warnings
        );
        assert!(
            sink_73
                .entries
                .iter()
                .any(|(m, d)| m.path == b"after.txt" && d == b"done"),
            "expected 73-byte unaligned salvage resync to recover after.txt"
        );
    }

    #[test]
    fn rejects_gnu_sparse_realsize_above_i64_max_consistently() {
        use crate::pax_codec::encode_sparse_entry_header;

        let huge_realsize = i64::MAX.cast_unsigned() + 1;
        let huge_meta = PaxEntryMeta {
            path: b"huge.img".to_vec(),
            kind: PlanKind::Regular,
            mode: 0o644,
            size: huge_realsize,
            mtime: Some(PlanTimestamp {
                sec: 1_700_000_000,
                nsec: 0,
            }),
            uid: Some(1000),
            uname: Vec::new(),
            gid: Some(1000),
            gname: Vec::new(),
            link_target: None,
            rdev: None,
        };
        let mut stream = encode_sparse_entry_header(&huge_meta, 512).unwrap();
        let mut map = format!("1\n{huge_realsize}\n0\n").into_bytes();
        map.resize(TAR_BLOCK_SIZE, 0);
        stream.extend_from_slice(&map);
        write_entry_bytes(
            &PaxEntryMeta {
                path: b"after.txt".to_vec(),
                size: 2,
                ..huge_meta
            },
            b"ok",
            &mut stream,
        )
        .unwrap();
        write_eoa_marker(&mut stream).unwrap();

        let mut normal = PaxStreamDecoder::new();
        assert!(matches!(
            normal.feed(&stream, &mut CollectSink::default()),
            Err(PaxDecodeError::InvalidPaxHeader(_))
        ));

        let mut salv = PaxStreamDecoder::with_salvage(true);
        let mut sink = CollectSink::default();
        salv.feed(&stream, &mut sink).unwrap();
        salv.finish().unwrap();
        assert!(sink.entries.iter().any(|(m, d)| m.path == b"after.txt" && d == b"ok"));
    }

    #[test]
    fn salvage_rejected_pax_payload_preserves_512b_alignment() {
        // Build a valid USTAR 'x' header whose payload is NOT a multiple of 512 bytes and gets
        // rejected by parse_pax_records (e.g. legacy GNU.sparse 0.1 `GNU.sparse.map`), followed
        // by a normal file `after.txt`.
        let payload = b"22 GNU.sparse.map=0,4\n";
        assert!(!payload.len().is_multiple_of(TAR_BLOCK_SIZE));

        let mut x_hdr = [0u8; TAR_BLOCK_SIZE];
        x_hdr[..11].copy_from_slice(b"PaxHeader/x");
        x_hdr[100..108].copy_from_slice(b"0000644\0");
        x_hdr[108..116].copy_from_slice(b"0000000\0");
        x_hdr[116..124].copy_from_slice(b"0000000\0");
        let size_oct = format!("{:011o}\0", payload.len());
        x_hdr[124..136].copy_from_slice(size_oct.as_bytes());
        x_hdr[136..148].copy_from_slice(b"00000000000\0");
        x_hdr[148..156].fill(b' ');
        x_hdr[156] = b'x';
        x_hdr[257..263].copy_from_slice(b"ustar\0");
        x_hdr[263..265].copy_from_slice(b"00");
        let chksum: u32 = x_hdr.iter().map(|&b| u32::from(b)).sum();
        x_hdr[148..156].copy_from_slice(format!("{chksum:06o}\0 ").as_bytes());

        let mut stream = Vec::new();
        stream.extend_from_slice(&x_hdr);
        stream.extend_from_slice(payload);
        stream.resize(stream.len() + (TAR_BLOCK_SIZE - (payload.len() % TAR_BLOCK_SIZE)), 0);

        // Following normal file MUST be recovered cleanly in both aligned and unaligned feeds.
        let after_meta = PaxEntryMeta {
            path: b"b/after.txt".to_vec(),
            kind: PlanKind::Regular,
            mode: 0o644,
            size: 9,
            mtime: Some(PlanTimestamp {
                sec: 1_700_000_000,
                nsec: 0,
            }),
            uid: Some(1000),
            uname: Vec::new(),
            gid: Some(1000),
            gname: Vec::new(),
            link_target: None,
            rdev: None,
        };
        write_entry_bytes(&after_meta, b"recovered", &mut stream).unwrap();
        write_eoa_marker(&mut stream).unwrap();

        for chunk_size in [4096usize, 73usize] {
            let mut dec = PaxStreamDecoder::with_salvage(true);
            let mut sink = CollectSink::default();
            for chunk in stream.chunks(chunk_size) {
                dec.feed(chunk, &mut sink).unwrap();
            }
            dec.finish().unwrap();
            assert!(
                sink.warnings
                    .iter()
                    .any(|w| w.contains("corrupt PAX extended header")),
                "expected PAX warning for chunk_size={chunk_size}, got {:?}",
                sink.warnings
            );
            assert!(
                sink.entries
                    .iter()
                    .any(|(m, d)| m.path == b"b/after.txt" && d == b"recovered"),
                "expected b/after.txt recovered after rejected 'x' payload (chunk_size={chunk_size})"
            );
        }
    }
}
