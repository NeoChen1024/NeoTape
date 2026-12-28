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
    Padding {
        remaining: usize,
    },
    /// Salvage mode: scanning 512-byte blocks forward until a valid USTAR/PAX header appears.
    Resyncing {
        buf: [u8; TAR_BLOCK_SIZE],
        filled: usize,
        skipped_blocks: u64,
    },
    /// Reached clean end-of-archive (first all-zero 512-byte block); buffer 512-byte blocks
    /// so salvage resync after trailing non-zero bytes stays block-aligned.
    EndOfArchive {
        buf: [u8; TAR_BLOCK_SIZE],
        filled: usize,
    },
}

/// Outcome of advancing [`PaxStreamDecoder`] across a known-length salvage frame gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SalvageGapOutcome {
    /// Gap lies strictly inside the active regular file; caller should seek forward by
    /// `missing_bytes` (leaving a zero-filled hole) and keep streaming the file's tail.
    SeekActiveFile { missing_bytes: u64 },
    /// Gap covers the remainder of the active regular file (and at most its 512-byte padding);
    /// caller should zero-extend the file to its declared size and finalize it.
    FinishActiveFile {
        missing_file_bytes: u64,
        total_missing: u64,
    },
    /// Gap fell strictly inside trailing block padding or after clean EOA; no file was damaged.
    PreservedAlignment,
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
        self.next_pax = None;
        self.after_salvage_resync = true;
        self.state = DecoderState::Resyncing {
            buf: [0u8; TAR_BLOCK_SIZE],
            filled: 0,
            skipped_blocks: 0,
        };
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
            | DecoderState::Resyncing { .. } => {
                self.enter_salvage_resync();
                SalvageGapOutcome::EnteredResync
            }
            DecoderState::EndOfArchive { .. } => unreachable!("handled above"),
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
                DecoderState::Resyncing {
                    buf,
                    filled,
                    skipped_blocks,
                } => {
                    let take = (TAR_BLOCK_SIZE - *filled).min(input.len());
                    buf[*filled..*filled + take].copy_from_slice(&input[..take]);
                    *filled += take;
                    input = &input[take..];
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
            };
            Ok(())
        }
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
                self.enter_salvage_resync();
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

        let meta = build_entry_meta(blk, is_posix_ustar, kind, ustar_size, ov)?;
        // If salvage resync landed directly on a bare USTAR header whose fields show signs of
        // PAX-override truncation (100-byte full name/linkname or 0-byte regular file that may
        // represent a >8 GiB PAX size), warn with the entry name while avoiding false positives
        // on normal short-name integer-second entries that never had a PAX 'x' header.
        if self.after_salvage_resync {
            self.after_salvage_resync = false;
            let ustar_name_full = c_bytes(&blk[0..100]).len() == 100;
            let ustar_link_full = matches!(kind, PlanKind::Hardlink | PlanKind::Symlink)
                && c_bytes(&blk[157..257]).len() == 100;
            let possible_large_file = kind == PlanKind::Regular && ustar_size == 0;
            if ustar_name_full || ustar_link_full || possible_large_file {
                sink.on_salvage_warning(&format!(
                    "salvage recovered '{}' directly after gap without a preceding PAX extended header; long path, link target, or >8 GiB size may be truncated",
                    escape_bytes_for_diagnostic(&meta.path)
                ));
            }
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
}

fn build_entry_meta(
    blk: &[u8; TAR_BLOCK_SIZE],
    is_posix_ustar: bool,
    kind: PlanKind,
    ustar_size: u64,
    ov: PaxOverrides,
) -> Result<PaxEntryMeta, PaxDecodeError> {
    let path = if let Some(p) = ov.path {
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

    let size = ov.size.unwrap_or(ustar_size);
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
        k if k.starts_with(b"GNU.sparse.") => {
            // Reject GNU sparse PAX entries instead of silently extracting truncated/renamed
            // `GNUSparseFile.*` placeholders.
            return Err(PaxDecodeError::InvalidPaxHeader(
                "GNU sparse PAX files are not supported".to_owned(),
            ));
        }
        _ => {
            // Per POSIX.1-2001, `hdrcharset` (paths/names are always opaque bytes) and any
            // unrecognized PAX extended header keywords are ignored.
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
        active: Option<(PaxEntryMeta, Vec<u8>)>,
        warnings: Vec<String>,
    }

    impl PaxDecodeSink for CollectSink {
        fn begin_entry(&mut self, meta: PaxEntryMeta) -> Result<(), String> {
            if meta.kind == PlanKind::Regular {
                self.active = Some((meta, Vec::new()));
            } else {
                self.entries.push((meta, Vec::new()));
            }
            Ok(())
        }
        fn write_file_data(&mut self, data: &[u8]) -> Result<(), String> {
            self.active
                .as_mut()
                .expect("active regular file")
                .1
                .extend_from_slice(data);
            Ok(())
        }
        fn end_file(&mut self) -> Result<(), String> {
            let done = self.active.take().expect("active regular file");
            self.entries.push(done);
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

        // GNU.sparse.* PAX keywords must fail explicitly.
        let mut sparse_payload = Vec::new();
        sparse_payload.extend_from_slice(&encode_pax_record(b"GNU.sparse.major", b"1"));
        sparse_payload.extend_from_slice(&encode_pax_record(b"GNU.sparse.minor", b"0"));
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
}
