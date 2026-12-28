//! Multi-threaded ordered PAX pipeline (`docs/implementation/mt-pax-architecture.md`).
//!
//! Coordinates up to five roles:
//! 1. Walker / Plan feeder (caller thread)
//! 2. Worker threads (`io_threads - 1` for files < 4 MiB)
//! 3. Serializer thread (strict FIFO ordering, large-file streaming, skipped hardlink promotion)
//! 4. Output thread (byte-bounded buffer with optional waterline hysteresis + BLAKE3 hashing)
//! 5. Optional live stats reader via shared [`PaxProgressState`] atomics

use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use crossbeam_channel::{Receiver, Sender, bounded};
use neotape_core::common::{escape_bytes_for_diagnostic, hex_encode};
use neotape_core::plan::{
    DEFAULT_METADATA_BUFFER_BYTES, HardlinkBudgetPolicy, PlanEntry, PlanError, PlanKind, PlanReader,
};
use thiserror::Error;

use crate::pax_codec::{
    PaxCodecError, PaxEntryMeta, TAR_BLOCK_SIZE, TAR_EOA_SIZE, encode_entry_header,
    encode_sparse_entry_header,
};
use crate::source_spec::{SourceSpec, SourceSpecError, make_source_spec, resolve_base_dir};
use crate::sparse::{
    SparseDetectMode, SparseOptions, SparseSegment, detect_sparse_segments,
    encode_gnu_sparse_1_0_map,
};
use crate::walker::{
    InodeKey, NameCache, display_path, open_regular_nofollow, sorted_children, stat_entry,
};

/// Files strictly smaller than 4 MiB are serialized in parallel by worker threads when `io_threads > 1`.
const SMALL_FILE_THRESHOLD: u64 = 4 * 1024 * 1024;
/// Streaming chunk flush threshold for large files into the bounded output buffer.
const STREAM_FLUSH_THRESHOLD: usize = 4 * 1024 * 1024;
/// Default bounded output buffer capacity (256 MiB).
pub const DEFAULT_PAX_BUFFER_BYTES: usize = 256 * 1024 * 1024;

/// Configuration for [`write_pax`].
#[derive(Debug, Clone)]
pub struct PaxWriterOptions {
    pub chdir: Option<Vec<u8>>,
    pub plan_path: Option<PathBuf>,
    pub sources: Vec<OsString>,
    pub first_slice: u64,
    pub strict: bool,
    pub one_file_system: bool,
    pub sparse: SparseOptions,
    pub io_threads: usize,
    pub output_buffer_size: usize,
    pub buffer_waterline_pct: u8,
    pub metadata_buffer_size: usize,
    /// Verbosity level (`>= 2` emits per-entry trace lines to stderr).
    pub verbose: u8,
    /// Executable prefix used in `-vv` entry trace lines.
    pub log_label: String,
}

impl Default for PaxWriterOptions {
    fn default() -> Self {
        Self {
            chdir: None,
            plan_path: None,
            sources: Vec::new(),
            first_slice: 1,
            strict: false,
            one_file_system: false,
            sparse: SparseOptions::default(),
            io_threads: 1,
            output_buffer_size: DEFAULT_PAX_BUFFER_BYTES,
            buffer_waterline_pct: 0,
            metadata_buffer_size: DEFAULT_METADATA_BUFFER_BYTES,
            verbose: 0,
            log_label: "neotape-pax".to_owned(),
        }
    }
}

/// Shared atomic counters sampled by an external stats/progress thread.
#[derive(Debug, Default)]
pub struct PaxProgressState {
    /// Encoded PAX stream bytes pushed into the slice output buffer.
    pub input_bytes: AtomicU64,
    /// Apparent source file payload bytes pushed into the slice output buffer (excluding PAX headers/padding).
    pub source_bytes: AtomicU64,
    pub output_bytes: AtomicU64,
    pub walked_entries: AtomicU64,
    pub current_slice: AtomicU64,
    pub buffer_used: AtomicUsize,
    pub buffer_capacity: AtomicUsize,
    pub warning_count: AtomicU64,
    pub skipped_entries: AtomicU64,
}

/// Completion statistics returned by [`write_pax`].
#[derive(Debug, Clone)]
pub struct PaxWriteResult {
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub walked_entries: u64,
    pub slices_emitted: u64,
    pub warning_count: u64,
    pub skipped_entries: u64,
    pub blake3_hex: String,
}

/// Sink callbacks invoked by [`write_pax`] in strict slice and byte order.
pub trait PaxSink: Send {
    fn begin_slice(&mut self, _slice: u64) -> Result<(), String> {
        Ok(())
    }
    fn write_chunk(&mut self, bytes: &[u8]) -> Result<(), String>;
    fn end_slice(&mut self, _slice: u64) -> Result<(), String> {
        Ok(())
    }
    fn warn(&mut self, msg: &str) {
        neotape_core::common::write_diagnostic(&format!("neotape-pax: warning: {msg}"));
    }
}

/// Errors returned by [`write_pax`].
#[derive(Debug, Error)]
pub enum PaxPipelineError {
    #[error("{0}")]
    InvalidConfig(String),
    #[error(transparent)]
    Source(#[from] SourceSpecError),
    #[error(transparent)]
    Plan(#[from] PlanError),
    #[error(transparent)]
    Codec(#[from] PaxCodecError),
    #[error("pipeline error: {0}")]
    Runtime(String),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

// ---------------------------------------------------------------------------
// Byte-bounded buffer with optional waterline hysteresis (bb1)
// ---------------------------------------------------------------------------

struct BoundedBufferState {
    chunks: VecDeque<Vec<u8>>,
    used_bytes: usize,
    closed: bool,
    draining: bool,
}

struct BoundedBuffer {
    capacity: usize,
    waterline_bytes: usize,
    state: Mutex<BoundedBufferState>,
    not_full: Condvar,
    not_empty: Condvar,
    stats: Arc<PaxProgressState>,
}

impl BoundedBuffer {
    fn new(capacity: usize, waterline_pct: u8, stats: Arc<PaxProgressState>) -> Self {
        let cap = capacity.max(64 * 1024);
        let waterline_bytes = if waterline_pct == 0 {
            0
        } else {
            cap.saturating_mul(usize::from(waterline_pct.min(100))) / 100
        };
        Self {
            capacity: cap,
            waterline_bytes,
            state: Mutex::new(BoundedBufferState {
                chunks: VecDeque::new(),
                used_bytes: 0,
                closed: false,
                draining: waterline_pct == 0,
            }),
            not_full: Condvar::new(),
            not_empty: Condvar::new(),
            stats,
        }
    }

    fn push(&self, mut chunk: Vec<u8>) -> bool {
        if chunk.is_empty() {
            return true;
        }
        // Shrink oversized allocations (> 2x content) so capacity bounds actual heap memory.
        if chunk.capacity() > chunk.len().saturating_mul(2) {
            chunk.shrink_to_fit();
        }
        let len = chunk.len();
        let mut st = self.state.lock().expect("bb lock");
        while !st.closed && st.used_bytes > 0 && st.used_bytes.saturating_add(len) > self.capacity {
            st = self.not_full.wait(st).expect("bb wait");
        }
        if st.closed {
            return false;
        }
        st.used_bytes = st.used_bytes.saturating_add(len);
        if self.waterline_bytes > 0 && st.used_bytes >= self.waterline_bytes {
            st.draining = true;
        }
        st.chunks.push_back(chunk);
        self.stats
            .buffer_used
            .store(st.used_bytes, Ordering::Relaxed);
        self.not_empty.notify_one();
        true
    }

    fn pop(&self) -> Option<Vec<u8>> {
        let mut st = self.state.lock().expect("bb lock");
        loop {
            if st.chunks.front().is_some()
                && (st.draining || st.closed || st.used_bytes >= self.waterline_bytes)
            {
                let c = st.chunks.pop_front().expect("checked front");
                st.used_bytes = st.used_bytes.saturating_sub(c.len());
                if st.chunks.is_empty() && self.waterline_bytes > 0 {
                    st.draining = false;
                }
                self.stats
                    .buffer_used
                    .store(st.used_bytes, Ordering::Relaxed);
                self.not_full.notify_all();
                return Some(c);
            }
            if st.chunks.is_empty() && st.closed {
                self.stats.buffer_used.store(0, Ordering::Relaxed);
                return None;
            }
            st = self.not_empty.wait(st).expect("bb wait");
        }
    }

    fn close(&self) {
        let mut st = self.state.lock().expect("bb lock");
        st.closed = true;
        self.not_full.notify_all();
        self.not_empty.notify_all();
    }
}

// ---------------------------------------------------------------------------
// Bounded seq-indexed ResultStore for small-file worker results
// ---------------------------------------------------------------------------

struct ResultStoreState {
    map: HashMap<u64, WorkerOutput>,
    closed: bool,
}

struct ResultStore {
    capacity: usize,
    state: Mutex<ResultStoreState>,
    can_put: Condvar,
    can_take: Condvar,
}

impl ResultStore {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(4),
            state: Mutex::new(ResultStoreState {
                map: HashMap::new(),
                closed: false,
            }),
            can_put: Condvar::new(),
            can_take: Condvar::new(),
        }
    }

    fn put(&self, seq: u64, output: WorkerOutput) -> bool {
        let mut st = self.state.lock().expect("rs lock");
        while !st.closed && st.map.len() >= self.capacity {
            st = self.can_put.wait(st).expect("rs wait");
        }
        if st.closed {
            return false;
        }
        st.map.insert(seq, output);
        self.can_take.notify_one();
        true
    }

    fn take(&self, seq: u64) -> Option<WorkerOutput> {
        let mut st = self.state.lock().expect("rs lock");
        loop {
            if let Some(val) = st.map.remove(&seq) {
                self.can_put.notify_one();
                return Some(val);
            }
            if st.closed {
                return None;
            }
            st = self.can_take.wait(st).expect("rs wait");
        }
    }

    fn close(&self) {
        let mut st = self.state.lock().expect("rs lock");
        st.closed = true;
        self.can_put.notify_all();
        self.can_take.notify_all();
    }
}

// ---------------------------------------------------------------------------
// Work items, policies, and file serialization
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct FileReadPolicy {
    planned: bool,
    strict: bool,
    expected_blake3_hex: String,
    has_other_links: bool,
    sparse: SparseOptions,
}

#[derive(Debug, Clone)]
struct FileJob {
    open_path: PathBuf,
    meta: PaxEntryMeta,
    policy: FileReadPolicy,
}

#[derive(Debug)]
struct SkippedTarget {
    meta: PaxEntryMeta,
    use_planned_size: bool,
    expected_blake3_hex: String,
}

#[derive(Debug)]
struct WorkerOutput {
    bytes: Vec<u8>,
    apparent_bytes: u64,
    warnings: Vec<String>,
    skipped: bool,
    left_out: Option<SkippedTarget>,
}

struct WorkItem {
    seq: u64,
    job: FileJob,
}

enum OrderItem {
    InlineBytes {
        bytes: Vec<u8>,
        count_input: bool,
    },
    WorkerResult {
        seq: u64,
    },
    LargeEntry {
        job: FileJob,
    },
    PlannedHardlink {
        open_path: PathBuf,
        meta: PaxEntryMeta,
        strict: bool,
        sparse: SparseOptions,
    },
}

fn tar_padding_len(size: u64) -> usize {
    let blk = u64::try_from(TAR_BLOCK_SIZE).expect("512 fits");
    let rem = size % blk;
    if rem == 0 {
        0
    } else {
        usize::try_from(blk - rem).expect("<= 511 fits")
    }
}

fn check_oversized_and_hash(
    file: &mut File,
    job: &FileJob,
    hasher: Option<blake3::Hasher>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let mut probe = [0u8; 1];
    loop {
        match file.read(&mut probe) {
            Ok(0) => break,
            Ok(_) => {
                let msg = format!(
                    "source file {} grew past planned size {} bytes (truncated to planned size)",
                    display_path(&job.open_path),
                    job.meta.size
                );
                if job.policy.strict {
                    return Err(msg);
                }
                warnings.push(msg);
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                let msg = format!("read {} tail probe: {e}", display_path(&job.open_path));
                if job.policy.strict {
                    return Err(msg);
                }
                warnings.push(msg);
                break;
            }
        }
    }

    if let Some(h) = hasher {
        let actual = hex_encode(h.finalize().as_bytes());
        if actual != job.policy.expected_blake3_hex {
            let msg = format!(
                "BLAKE3 mismatch for {} (expected {}, got {actual})",
                display_path(&job.open_path),
                job.policy.expected_blake3_hex
            );
            if job.policy.strict {
                return Err(msg);
            }
            warnings.push(msg);
        }
    }
    Ok(())
}

fn skipped_target_if_linked(job: &FileJob) -> Option<SkippedTarget> {
    job.policy.has_other_links.then(|| SkippedTarget {
        meta: job.meta.clone(),
        use_planned_size: job.policy.planned,
        expected_blake3_hex: job.policy.expected_blake3_hex.clone(),
    })
}

fn hash_zeros(hasher: &mut blake3::Hasher, mut count: u64) {
    static ZEROS: [u8; 64 * 1024] = [0u8; 64 * 1024];
    while count > 0 {
        let take = usize::try_from(count.min(u64::try_from(ZEROS.len()).expect("fits")))
            .expect("<= 64K");
        hasher.update(&ZEROS[..take]);
        count -= u64::try_from(take).expect("fits");
    }
}

struct SparsePlan {
    segments: Vec<SparseSegment>,
    already_shrank: bool,
}

/// Probe `file` for qualifying sparse segments when `job.policy.sparse` is enabled.
fn probe_sparse_for_job(
    file: &mut File,
    opened_len: u64,
    meta: &PaxEntryMeta,
    job: &FileJob,
    warnings: &mut Vec<String>,
) -> Result<Option<SparsePlan>, String> {
    if job.policy.sparse.mode == SparseDetectMode::Disabled
        || meta.size < job.policy.sparse.min_hole_size
    {
        return Ok(None);
    }
    let shrank = job.policy.planned && opened_len < meta.size;
    if shrank && job.policy.strict {
        return Err(format!(
            "source file {} shrank ({} bytes short of {} bytes)",
            display_path(&job.open_path),
            meta.size - opened_len,
            meta.size
        ));
    }
    match detect_sparse_segments(file, opened_len, meta.size, job.policy.sparse) {
        Ok(Some(segments)) => {
            if shrank {
                warnings.push(format!(
                    "source file {} shrank ({} bytes short of {} bytes); zero-padding remainder",
                    display_path(&job.open_path),
                    meta.size - opened_len,
                    meta.size
                ));
            }
            Ok(Some(SparsePlan {
                segments,
                already_shrank: shrank,
            }))
        }
        Ok(None) => Ok(None),
        Err(e) => {
            let msg = format!("scan sparse {}: {e}", display_path(&job.open_path));
            if job.policy.strict {
                return Err(msg);
            }
            warnings.push(format!("{msg}; falling back to dense streaming"));
            let _ = file.seek(SeekFrom::Start(0));
            Ok(None)
        }
    }
}

fn read_small_sparse_segment(
    file: &mut File,
    job: &FileJob,
    seg: SparseSegment,
    out: &mut Vec<u8>,
    mut hasher: Option<&mut blake3::Hasher>,
    warnings: &mut Vec<String>,
) -> Result<bool, String> {
    let seg_len = usize::try_from(seg.len).expect("small file fits usize");
    if let Err(e) = file.seek(SeekFrom::Start(seg.offset)) {
        let msg = format!("seek {}: {e}", display_path(&job.open_path));
        if job.policy.strict {
            return Err(msg);
        }
        warnings.push(format!("{msg}; zero-padding segment"));
        out.resize(out.len() + seg_len, 0);
        if let Some(h) = hasher {
            hash_zeros(h, seg.len);
        }
        return Ok(true);
    }
    let mut buf = vec![0u8; seg_len.min(64 * 1024)];
    let mut remaining = seg_len;
    while remaining > 0 {
        let want = remaining.min(buf.len());
        match file.read(&mut buf[..want]) {
            Ok(0) => {
                let msg = format!(
                    "source file {} shrank ({remaining} bytes short in sparse segment at {})",
                    display_path(&job.open_path),
                    seg.offset
                );
                if job.policy.strict {
                    return Err(msg);
                }
                warnings.push(format!("{msg}; zero-padding remainder"));
                out.resize(out.len() + remaining, 0);
                if let Some(h) = hasher {
                    hash_zeros(h, u64::try_from(remaining).expect("fits"));
                }
                return Ok(true);
            }
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                if let Some(ref mut h) = hasher {
                    h.update(&buf[..n]);
                }
                remaining -= n;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                let msg = format!("read {}: {e}", display_path(&job.open_path));
                if job.policy.strict {
                    return Err(msg);
                }
                warnings.push(format!("{msg}; zero-padding remaining {remaining} bytes"));
                out.resize(out.len() + remaining, 0);
                if let Some(h) = hasher {
                    hash_zeros(h, u64::try_from(remaining).expect("fits"));
                }
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn serialize_small_sparse_file(
    file: &mut File,
    meta: &PaxEntryMeta,
    job: &FileJob,
    plan: &SparsePlan,
    mut warnings: Vec<String>,
) -> Result<WorkerOutput, String> {
    let map_bytes = encode_gnu_sparse_1_0_map(&plan.segments, meta.size);
    let data_bytes: u64 = plan.segments.iter().map(|s| s.len).sum();
    let encoded_payload_size = u64::try_from(map_bytes.len())
        .expect("usize fits u64")
        .saturating_add(data_bytes);
    let header_bytes = encode_sparse_entry_header(meta, encoded_payload_size)
        .map_err(|e| e.to_string())?;
    let pad_len = tar_padding_len(encoded_payload_size);
    let total_cap = header_bytes
        .len()
        .saturating_add(map_bytes.len())
        .saturating_add(usize::try_from(data_bytes).expect("small file fits usize"))
        .saturating_add(pad_len);
    let mut out = Vec::with_capacity(total_cap);
    out.extend_from_slice(&header_bytes);
    out.extend_from_slice(&map_bytes);

    let mut hasher = if job.policy.expected_blake3_hex.is_empty() {
        None
    } else {
        Some(blake3::Hasher::new())
    };
    let mut hashed_pos = 0u64;
    let mut read_short_or_err = false;
    for &seg in &plan.segments {
        if let Some(ref mut h) = hasher
            && seg.offset > hashed_pos
        {
            hash_zeros(h, seg.offset - hashed_pos);
        }
        if read_small_sparse_segment(file, job, seg, &mut out, hasher.as_mut(), &mut warnings)? {
            read_short_or_err = true;
        }
        hashed_pos = seg.offset + seg.len;
    }
    if let Some(ref mut h) = hasher
        && meta.size > hashed_pos
    {
        hash_zeros(h, meta.size - hashed_pos);
    }
    out.resize(out.len() + pad_len, 0);
    if !read_short_or_err && !plan.already_shrank {
        let _ = file.seek(SeekFrom::Start(meta.size));
        check_oversized_and_hash(file, job, hasher, &mut warnings)?;
    }
    Ok(WorkerOutput {
        bytes: out,
        apparent_bytes: meta.size,
        warnings,
        skipped: false,
        left_out: None,
    })
}

/// Serialize one small regular file into a single byte vector (executed on worker threads).
fn serialize_small_file(job: &FileJob) -> Result<WorkerOutput, String> {
    let mut warnings = Vec::new();
    let (mut file, opened_meta) = match open_regular_nofollow(&job.open_path) {
        Ok(pair) => pair,
        Err(err) => {
            let msg = format!("open {}: {err}", display_path(&job.open_path));
            if job.policy.strict {
                return Err(msg);
            }
            warnings.push(format!("{msg} (skipping entry)"));
            return Ok(WorkerOutput {
                bytes: Vec::new(),
                apparent_bytes: 0,
                warnings,
                skipped: true,
                left_out: skipped_target_if_linked(job),
            });
        }
    };

    let mut meta = job.meta.clone();
    if !job.policy.planned {
        meta.size = opened_meta.len();
    }
    if let Some(plan) = probe_sparse_for_job(&mut file, opened_meta.len(), &meta, job, &mut warnings)?
    {
        return serialize_small_sparse_file(&mut file, &meta, job, &plan, warnings);
    }
    serialize_small_dense_file(&mut file, &meta, job, warnings)
}

fn serialize_small_dense_file(
    file: &mut File,
    meta: &PaxEntryMeta,
    job: &FileJob,
    mut warnings: Vec<String>,
) -> Result<WorkerOutput, String> {
    let header_bytes = encode_entry_header(meta).map_err(|e| e.to_string())?;
    let expected_size = usize::try_from(meta.size).expect("small file fits in usize");
    let pad_len = tar_padding_len(meta.size);
    let mut out = Vec::with_capacity(header_bytes.len() + expected_size + pad_len);
    out.extend_from_slice(&header_bytes);

    let mut hasher = if job.policy.expected_blake3_hex.is_empty() {
        None
    } else {
        Some(blake3::Hasher::new())
    };

    let mut remaining = expected_size;
    let mut buf = vec![0u8; 64 * 1024];
    let mut read_short_or_err = false;
    while remaining > 0 {
        let want = remaining.min(buf.len());
        match file.read(&mut buf[..want]) {
            Ok(0) => {
                let msg = format!(
                    "source file {} shrank ({} bytes short of {} bytes)",
                    display_path(&job.open_path),
                    remaining,
                    meta.size
                );
                if job.policy.strict {
                    return Err(msg);
                }
                warnings.push(format!("{msg}; zero-padding remainder"));
                out.resize(out.len() + remaining, 0);
                if let Some(ref mut h) = hasher {
                    h.update(&vec![0u8; remaining]);
                }
                read_short_or_err = true;
                break;
            }
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                if let Some(ref mut h) = hasher {
                    h.update(&buf[..n]);
                }
                remaining -= n;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                let msg = format!("read {}: {e}", display_path(&job.open_path));
                if job.policy.strict {
                    return Err(msg);
                }
                warnings.push(format!("{msg}; zero-padding remaining {remaining} bytes"));
                out.resize(out.len() + remaining, 0);
                if let Some(ref mut h) = hasher {
                    h.update(&vec![0u8; remaining]);
                }
                read_short_or_err = true;
                break;
            }
        }
    }

    out.resize(out.len() + pad_len, 0);
    if !read_short_or_err {
        check_oversized_and_hash(file, job, hasher, &mut warnings)?;
    }

    Ok(WorkerOutput {
        bytes: out,
        apparent_bytes: meta.size,
        warnings,
        skipped: false,
        left_out: None,
    })
}

enum StreamFileOutcome {
    Emitted,
    Skipped(Option<SkippedTarget>),
}

fn flush_stream_accum(
    buf: &mut Vec<u8>,
    pending_source: &mut u64,
    bb: &BoundedBuffer,
    stats: &PaxProgressState,
) -> Result<(), String> {
    if buf.is_empty() {
        return Ok(());
    }
    let len = u64::try_from(buf.len()).expect("usize fits in u64");
    let chunk = std::mem::replace(
        buf,
        Vec::with_capacity(STREAM_FLUSH_THRESHOLD.min(bb.capacity)),
    );
    if !bb.push(chunk) {
        return Err("output pipeline cancelled".to_owned());
    }
    stats.input_bytes.fetch_add(len, Ordering::Relaxed);
    let src_delta = std::mem::take(pending_source);
    if src_delta > 0 {
        stats.source_bytes.fetch_add(src_delta, Ordering::Relaxed);
    }
    Ok(())
}

struct StreamCtx<'a> {
    accum: &'a mut Vec<u8>,
    pending_source: &'a mut u64,
    read_buf: &'a mut [u8],
    bb: &'a BoundedBuffer,
    stats: &'a PaxProgressState,
    warnings: &'a mut Vec<String>,
}

fn stream_one_sparse_segment(
    file: &mut File,
    job: &FileJob,
    seg: SparseSegment,
    mut hasher: Option<&mut blake3::Hasher>,
    ctx: &mut StreamCtx<'_>,
) -> Result<bool, String> {
    if let Err(e) = file.seek(SeekFrom::Start(seg.offset)) {
        let msg = format!("seek {}: {e}", display_path(&job.open_path));
        if job.policy.strict {
            return Err(msg);
        }
        ctx.warnings.push(format!("{msg}; zero-padding segment"));
        zero_pad_into_bb(seg.len, ctx.accum, ctx.pending_source, hasher, ctx.bb, ctx.stats)?;
        return Ok(true);
    }
    let mut remaining = seg.len;
    while remaining > 0 {
        let want = usize::try_from(
            remaining.min(u64::try_from(ctx.read_buf.len()).expect("fits")),
        )
        .expect("fits");
        match file.read(&mut ctx.read_buf[..want]) {
            Ok(0) => {
                let msg = format!(
                    "source file {} shrank ({remaining} bytes short in sparse segment at {})",
                    display_path(&job.open_path),
                    seg.offset
                );
                if job.policy.strict {
                    return Err(msg);
                }
                ctx.warnings.push(format!("{msg}; zero-padding remainder"));
                zero_pad_into_bb(remaining, ctx.accum, ctx.pending_source, hasher, ctx.bb, ctx.stats)?;
                return Ok(true);
            }
            Ok(n) => {
                ctx.accum.extend_from_slice(&ctx.read_buf[..n]);
                if let Some(ref mut h) = hasher {
                    h.update(&ctx.read_buf[..n]);
                }
                let n_u64 = u64::try_from(n).expect("fits");
                remaining -= n_u64;
                *ctx.pending_source = ctx.pending_source.saturating_add(n_u64);
                if ctx.accum.len() >= STREAM_FLUSH_THRESHOLD {
                    flush_stream_accum(ctx.accum, ctx.pending_source, ctx.bb, ctx.stats)?;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                let msg = format!("read {}: {e}", display_path(&job.open_path));
                if job.policy.strict {
                    return Err(msg);
                }
                ctx.warnings
                    .push(format!("{msg}; zero-padding remaining {remaining} bytes"));
                zero_pad_into_bb(remaining, ctx.accum, ctx.pending_source, hasher, ctx.bb, ctx.stats)?;
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn stream_large_sparse_file(
    file: &mut File,
    meta: &PaxEntryMeta,
    job: &FileJob,
    plan: &SparsePlan,
    bb: &BoundedBuffer,
    stats: &PaxProgressState,
    warnings_out: &mut Vec<String>,
) -> Result<StreamFileOutcome, String> {
    let map_bytes = encode_gnu_sparse_1_0_map(&plan.segments, meta.size);
    let data_bytes: u64 = plan.segments.iter().map(|s| s.len).sum();
    let encoded_payload_size = u64::try_from(map_bytes.len())
        .expect("usize fits u64")
        .saturating_add(data_bytes);
    let header_bytes = encode_sparse_entry_header(meta, encoded_payload_size)
        .map_err(|e| e.to_string())?;
    let mut accum = Vec::with_capacity(STREAM_FLUSH_THRESHOLD.min(bb.capacity));
    accum.extend_from_slice(&header_bytes);
    accum.extend_from_slice(&map_bytes);

    let mut hasher = if job.policy.expected_blake3_hex.is_empty() {
        None
    } else {
        Some(blake3::Hasher::new())
    };
    let mut logical_pos = 0u64;
    let mut pending_source = 0u64;
    let mut read_buf = vec![0u8; 256 * 1024];
    let mut read_short_or_err = false;
    let mut ctx = StreamCtx {
        accum: &mut accum,
        pending_source: &mut pending_source,
        read_buf: &mut read_buf,
        bb,
        stats,
        warnings: warnings_out,
    };

    for &seg in &plan.segments {
        if seg.offset > logical_pos {
            let hole = seg.offset - logical_pos;
            if let Some(ref mut h) = hasher {
                hash_zeros(h, hole);
            }
            *ctx.pending_source = ctx.pending_source.saturating_add(hole);
        }
        if stream_one_sparse_segment(file, job, seg, hasher.as_mut(), &mut ctx)? {
            read_short_or_err = true;
        }
        logical_pos = seg.offset + seg.len;
    }

    if meta.size > logical_pos {
        let trailing = meta.size - logical_pos;
        if let Some(ref mut h) = hasher {
            hash_zeros(h, trailing);
        }
        *ctx.pending_source = ctx.pending_source.saturating_add(trailing);
    }

    let pad_len = tar_padding_len(encoded_payload_size);
    if pad_len > 0 {
        ctx.accum.resize(ctx.accum.len() + pad_len, 0);
    }
    flush_stream_accum(ctx.accum, ctx.pending_source, ctx.bb, ctx.stats)?;

    if !read_short_or_err && !plan.already_shrank {
        let _ = file.seek(SeekFrom::Start(meta.size));
        check_oversized_and_hash(file, job, hasher, ctx.warnings)?;
    }
    Ok(StreamFileOutcome::Emitted)
}

/// Stream a large regular file (or serial-mode file) directly into `bb1` without buffering
/// the entire file in memory.
fn stream_large_file(
    job: &FileJob,
    bb: &BoundedBuffer,
    stats: &PaxProgressState,
    warnings_out: &mut Vec<String>,
) -> Result<StreamFileOutcome, String> {
    let (mut file, opened_meta) = match open_regular_nofollow(&job.open_path) {
        Ok(pair) => pair,
        Err(err) => {
            let msg = format!("open {}: {err}", display_path(&job.open_path));
            if job.policy.strict {
                return Err(msg);
            }
            warnings_out.push(format!("{msg} (skipping entry)"));
            return Ok(StreamFileOutcome::Skipped(skipped_target_if_linked(job)));
        }
    };

    let mut meta = job.meta.clone();
    if !job.policy.planned {
        meta.size = opened_meta.len();
    }
    if let Some(plan) =
        probe_sparse_for_job(&mut file, opened_meta.len(), &meta, job, warnings_out)?
    {
        return stream_large_sparse_file(&mut file, &meta, job, &plan, bb, stats, warnings_out);
    }
    stream_large_dense_file(&mut file, &meta, job, bb, stats, warnings_out)
}

fn stream_large_dense_file(
    file: &mut File,
    meta: &PaxEntryMeta,
    job: &FileJob,
    bb: &BoundedBuffer,
    stats: &PaxProgressState,
    warnings_out: &mut Vec<String>,
) -> Result<StreamFileOutcome, String> {
    let header_bytes = encode_entry_header(meta).map_err(|e| e.to_string())?;
    let mut accum = Vec::with_capacity(STREAM_FLUSH_THRESHOLD.min(bb.capacity));
    accum.extend_from_slice(&header_bytes);

    let mut hasher = if job.policy.expected_blake3_hex.is_empty() {
        None
    } else {
        Some(blake3::Hasher::new())
    };

    let mut remaining = meta.size;
    let mut pending_source = 0u64;
    let mut read_buf = vec![0u8; 256 * 1024];
    let mut read_short_or_err = false;
    while remaining > 0 {
        let want = usize::try_from(remaining.min(u64::try_from(read_buf.len()).expect("fits")))
            .expect("fits");
        match file.read(&mut read_buf[..want]) {
            Ok(0) => {
                let msg = format!(
                    "source file {} shrank ({remaining} bytes short of {} bytes)",
                    display_path(&job.open_path),
                    meta.size
                );
                if job.policy.strict {
                    return Err(msg);
                }
                warnings_out.push(format!("{msg}; zero-padding remainder"));
                zero_pad_into_bb(
                    remaining,
                    &mut accum,
                    &mut pending_source,
                    hasher.as_mut(),
                    bb,
                    stats,
                )?;
                read_short_or_err = true;
                break;
            }
            Ok(n) => {
                accum.extend_from_slice(&read_buf[..n]);
                if let Some(ref mut h) = hasher {
                    h.update(&read_buf[..n]);
                }
                let n_u64 = u64::try_from(n).expect("fits");
                remaining -= n_u64;
                pending_source += n_u64;
                if accum.len() >= STREAM_FLUSH_THRESHOLD {
                    flush_stream_accum(&mut accum, &mut pending_source, bb, stats)?;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                let msg = format!("read {}: {e}", display_path(&job.open_path));
                if job.policy.strict {
                    return Err(msg);
                }
                warnings_out.push(format!("{msg}; zero-padding remaining {remaining} bytes"));
                zero_pad_into_bb(
                    remaining,
                    &mut accum,
                    &mut pending_source,
                    hasher.as_mut(),
                    bb,
                    stats,
                )?;
                read_short_or_err = true;
                break;
            }
        }
    }

    let pad_len = tar_padding_len(meta.size);
    if pad_len > 0 {
        accum.resize(accum.len() + pad_len, 0);
    }
    flush_stream_accum(&mut accum, &mut pending_source, bb, stats)?;

    if !read_short_or_err {
        check_oversized_and_hash(file, job, hasher, warnings_out)?;
    }
    Ok(StreamFileOutcome::Emitted)
}

fn zero_pad_into_bb(
    mut remaining: u64,
    accum: &mut Vec<u8>,
    pending_source: &mut u64,
    mut hasher: Option<&mut blake3::Hasher>,
    bb: &BoundedBuffer,
    stats: &PaxProgressState,
) -> Result<(), String> {
    let zeros = vec![0u8; 64 * 1024];
    while remaining > 0 {
        let take = usize::try_from(remaining.min(u64::try_from(zeros.len()).expect("fits")))
            .expect("fits");
        accum.extend_from_slice(&zeros[..take]);
        if let Some(ref mut h) = hasher {
            h.update(&zeros[..take]);
        }
        let take_u64 = u64::try_from(take).expect("fits");
        remaining -= take_u64;
        *pending_source += take_u64;
        if accum.len() >= STREAM_FLUSH_THRESHOLD {
            flush_stream_accum(accum, pending_source, bb, stats)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Per-slice multi-threaded pipeline owner
// ---------------------------------------------------------------------------

struct SharedFailure {
    cancelled: AtomicBool,
    error: Mutex<Option<String>>,
}

impl SharedFailure {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            error: Mutex::new(None),
        }
    }

    fn record(&self, msg: String) {
        self.cancelled.store(true, Ordering::SeqCst);
        let mut guard = self.error.lock().expect("err lock");
        if guard.is_none() {
            *guard = Some(msg);
        }
    }

    fn take_error(&self) -> Option<String> {
        self.error.lock().expect("err lock").take()
    }
}

struct ActiveSlicePipeline {
    slice_num: u64,
    work_tx: Option<Sender<WorkItem>>,
    order_tx: Option<Sender<OrderItem>>,
    result_store: Arc<ResultStore>,
    bb: Arc<BoundedBuffer>,
    failure: Arc<SharedFailure>,
    workers: Vec<thread::JoinHandle<()>>,
    serializer: Option<thread::JoinHandle<Vec<String>>>,
    output: Option<thread::JoinHandle<(Box<dyn PaxSink>, blake3::Hasher)>>,
    next_seq: u64,
}

impl ActiveSlicePipeline {
    fn start(
        slice_num: u64,
        opts: &PaxWriterOptions,
        sink: Box<dyn PaxSink>,
        hasher: blake3::Hasher,
        stats: &Arc<PaxProgressState>,
    ) -> Self {
        let worker_count = opts.io_threads.saturating_sub(1);
        let order_cap = (opts.io_threads * 8).max(64);
        let work_cap = (opts.io_threads * 4).max(1);
        let result_cap = order_cap + worker_count;

        let (work_tx, work_rx) = bounded::<WorkItem>(work_cap);
        let (order_tx, order_rx) = bounded::<OrderItem>(order_cap);
        let result_store = Arc::new(ResultStore::new(result_cap));

        let live_used = Arc::clone(stats);
        let bb = Arc::new(BoundedBuffer::new(
            opts.output_buffer_size,
            opts.buffer_waterline_pct,
            live_used,
        ));
        stats.buffer_capacity.store(bb.capacity, Ordering::Relaxed);
        stats.current_slice.store(slice_num, Ordering::Relaxed);
        let failure = Arc::new(SharedFailure::new());

        let mut workers = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let rx = work_rx.clone();
            let rs = Arc::clone(&result_store);
            let bb_c = Arc::clone(&bb);
            let fail = Arc::clone(&failure);
            workers.push(thread::spawn(move || {
                while let Ok(item) = rx.recv() {
                    if fail.cancelled.load(Ordering::Relaxed) {
                        break;
                    }
                    match serialize_small_file(&item.job) {
                        Ok(out) => {
                            if !rs.put(item.seq, out) {
                                break;
                            }
                        }
                        Err(err) => {
                            fail.record(err);
                            rs.close();
                            bb_c.close();
                            break;
                        }
                    }
                }
            }));
        }

        let ser_rs = Arc::clone(&result_store);
        let ser_bb = Arc::clone(&bb);
        let ser_stats = Arc::clone(stats);
        let ser_fail = Arc::clone(&failure);
        let serializer = thread::spawn(move || {
            run_serializer_loop(&order_rx, &ser_rs, &ser_bb, &ser_stats, &ser_fail)
        });

        let out_bb = Arc::clone(&bb);
        let out_stats = Arc::clone(stats);
        let out_fail = Arc::clone(&failure);
        let out_rs = Arc::clone(&result_store);
        let output = thread::spawn(move || {
            run_output_loop(sink, hasher, &out_bb, &out_stats, &out_fail, &out_rs)
        });

        Self {
            slice_num,
            work_tx: Some(work_tx),
            order_tx: Some(order_tx),
            result_store,
            bb,
            failure,
            workers,
            serializer: Some(serializer),
            output: Some(output),
            next_seq: 0,
        }
    }

    fn enqueue_inline(&mut self, bytes: Vec<u8>, count_input: bool) -> Result<(), PaxPipelineError> {
        let tx = self.order_tx.as_ref().expect("order_tx open");
        tx.send(OrderItem::InlineBytes { bytes, count_input })
            .map_err(|_| self.cancelled_error())
    }

    fn enqueue_regular(&mut self, job: FileJob) -> Result<(), PaxPipelineError> {
        let seq = self.next_seq;
        self.next_seq += 1;
        let use_worker = !self.workers.is_empty() && job.meta.size < SMALL_FILE_THRESHOLD;
        if use_worker {
            let wtx = self.work_tx.as_ref().expect("work_tx open");
            wtx.send(WorkItem { seq, job })
                .map_err(|_| self.cancelled_error())?;
            let otx = self.order_tx.as_ref().expect("order_tx open");
            otx.send(OrderItem::WorkerResult { seq })
                .map_err(|_| self.cancelled_error())?;
        } else {
            let otx = self.order_tx.as_ref().expect("order_tx open");
            otx.send(OrderItem::LargeEntry { job })
                .map_err(|_| self.cancelled_error())?;
        }
        Ok(())
    }

    fn enqueue_planned_hardlink(
        &mut self,
        open_path: PathBuf,
        meta: PaxEntryMeta,
        strict: bool,
        sparse: SparseOptions,
    ) -> Result<(), PaxPipelineError> {
        let otx = self.order_tx.as_ref().expect("order_tx open");
        otx.send(OrderItem::PlannedHardlink {
            open_path,
            meta,
            strict,
            sparse,
        })
        .map_err(|_| self.cancelled_error())
    }

    fn cancelled_error(&self) -> PaxPipelineError {
        if let Some(msg) = self.failure.take_error() {
            PaxPipelineError::Runtime(msg)
        } else {
            PaxPipelineError::Runtime("pax pipeline cancelled unexpectedly".to_owned())
        }
    }

    fn finish(mut self) -> Result<(Box<dyn PaxSink>, blake3::Hasher), PaxPipelineError> {
        self.work_tx = None;
        self.order_tx = None;
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
        let warnings = self
            .serializer
            .take()
            .map_or_default(|h| h.join().unwrap_or_default());
        self.result_store.close();
        self.bb.close();
        let (mut sink, hasher) = self
            .output
            .take()
            .expect("output thread exists")
            .join()
            .expect("output thread join");
        for w in warnings {
            sink.warn(&w);
        }
        if let Some(err) = self.failure.take_error() {
            return Err(PaxPipelineError::Runtime(err));
        }
        sink.end_slice(self.slice_num)
            .map_err(PaxPipelineError::Runtime)?;
        Ok((sink, hasher))
    }

    fn abort(mut self) -> (Box<dyn PaxSink>, blake3::Hasher) {
        self.failure.cancelled.store(true, Ordering::SeqCst);
        self.work_tx = None;
        self.order_tx = None;
        self.result_store.close();
        self.bb.close();
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
        let warnings = self
            .serializer
            .take()
            .map_or_default(|h| h.join().unwrap_or_default());
        let (mut sink, hasher) = self
            .output
            .take()
            .expect("output thread exists")
            .join()
            .expect("output thread join");
        // Emit any warnings collected before cancellation rather than dropping them (M4).
        for w in warnings {
            sink.warn(&w);
        }
        (sink, hasher)
    }
}

fn push_serializer_bytes(
    bb: &BoundedBuffer,
    stats: &PaxProgressState,
    bytes: Vec<u8>,
    count_input: bool,
) -> bool {
    if bytes.is_empty() {
        return true;
    }
    let len = u64::try_from(bytes.len()).expect("usize fits");
    if !bb.push(bytes) {
        return false;
    }
    if count_input {
        stats.input_bytes.fetch_add(len, Ordering::Relaxed);
    }
    true
}

fn run_serializer_loop(
    order_rx: &Receiver<OrderItem>,
    result_store: &ResultStore,
    bb: &BoundedBuffer,
    stats: &PaxProgressState,
    failure: &SharedFailure,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut left_out: HashMap<Vec<u8>, SkippedTarget> = HashMap::new();
    let mut promoted: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();

    while let Ok(item) = order_rx.recv() {
        if failure.cancelled.load(Ordering::Relaxed) {
            break;
        }
        match item {
            OrderItem::InlineBytes { bytes, count_input } => {
                if !push_serializer_bytes(bb, stats, bytes, count_input) {
                    break;
                }
            }
            OrderItem::WorkerResult { seq } => {
                let Some(out) = result_store.take(seq) else {
                    break;
                };
                if !out.warnings.is_empty() {
                    stats.warning_count.fetch_add(
                        u64::try_from(out.warnings.len()).expect("fits"),
                        Ordering::Relaxed,
                    );
                    warnings.extend(out.warnings);
                }
                if out.skipped {
                    stats.skipped_entries.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(skipped) = out.left_out {
                    left_out.insert(skipped.meta.path.clone(), skipped);
                }
                if !push_serializer_bytes(bb, stats, out.bytes, true) {
                    break;
                }
                if out.apparent_bytes > 0 {
                    stats
                        .source_bytes
                        .fetch_add(out.apparent_bytes, Ordering::Relaxed);
                }
            }
            OrderItem::LargeEntry { job } => {
                let warn_before = warnings.len();
                let outcome = stream_large_file(&job, bb, stats, &mut warnings);
                let warn_added = warnings.len().saturating_sub(warn_before);
                if warn_added > 0 {
                    stats.warning_count.fetch_add(
                        u64::try_from(warn_added).expect("fits"),
                        Ordering::Relaxed,
                    );
                }
                match outcome {
                    Ok(StreamFileOutcome::Emitted) => {}
                    Ok(StreamFileOutcome::Skipped(maybe_left_out)) => {
                        stats.skipped_entries.fetch_add(1, Ordering::Relaxed);
                        if let Some(skipped) = maybe_left_out {
                            left_out.insert(skipped.meta.path.clone(), skipped);
                        }
                    }
                    Err(err) => {
                        failure.record(err);
                        result_store.close();
                        bb.close();
                        break;
                    }
                }
            }
            OrderItem::PlannedHardlink {
                open_path,
                mut meta,
                strict,
                sparse,
            } => {
                if !handle_planned_hardlink(
                    &open_path,
                    &mut meta,
                    strict,
                    sparse,
                    &mut left_out,
                    &mut promoted,
                    bb,
                    stats,
                    &mut warnings,
                    failure,
                    result_store,
                ) {
                    break;
                }
            }
        }
    }
    bb.close();
    warnings
}

#[expect(clippy::too_many_arguments)]
fn handle_planned_hardlink(
    open_path: &Path,
    meta: &mut PaxEntryMeta,
    strict: bool,
    sparse: SparseOptions,
    left_out: &mut HashMap<Vec<u8>, SkippedTarget>,
    promoted: &mut HashMap<Vec<u8>, Vec<u8>>,
    bb: &BoundedBuffer,
    stats: &PaxProgressState,
    warnings: &mut Vec<String>,
    failure: &SharedFailure,
    result_store: &ResultStore,
) -> bool {
    let orig_target = meta.link_target.clone().unwrap_or_default();

    if let Some(new_target) = promoted.get(&orig_target) {
        meta.link_target = Some(new_target.clone());
        match encode_entry_header(meta) {
            Ok(bytes) => {
                let len = u64::try_from(bytes.len()).expect("fits");
                if !bb.push(bytes) {
                    return false;
                }
                stats.input_bytes.fetch_add(len, Ordering::Relaxed);
                return true;
            }
            Err(e) => {
                failure.record(e.to_string());
                result_store.close();
                bb.close();
                return false;
            }
        }
    }

    if let Some(skipped) = left_out.get(&orig_target) {
        // Promote first openable hardlink to a regular file using the skipped target's
        // planned metadata, size, and BLAKE3 digest (`09-plan-metadata.md#6`).
        let mut promoted_meta = skipped.meta.clone();
        promoted_meta.path.clone_from(&meta.path);
        promoted_meta.kind = PlanKind::Regular;
        promoted_meta.link_target = None;
        let job = FileJob {
            open_path: open_path.to_path_buf(),
            meta: promoted_meta,
            policy: FileReadPolicy {
                planned: skipped.use_planned_size,
                strict,
                expected_blake3_hex: skipped.expected_blake3_hex.clone(),
                has_other_links: true,
                sparse,
            },
        };
        let warn_before = warnings.len();
        let outcome = stream_large_file(&job, bb, stats, warnings);
        let warn_added = warnings.len().saturating_sub(warn_before);
        if warn_added > 0 {
            stats.warning_count.fetch_add(
                u64::try_from(warn_added).expect("fits"),
                Ordering::Relaxed,
            );
        }
        match outcome {
            Ok(StreamFileOutcome::Emitted) => {
                warnings.push(format!(
                    "promoted hardlink {} to regular file because skipped target {} could not be opened",
                    escape_bytes_for_diagnostic(&meta.path),
                    escape_bytes_for_diagnostic(&orig_target),
                ));
                stats.warning_count.fetch_add(1, Ordering::Relaxed);
                left_out.remove(&orig_target);
                promoted.insert(orig_target, meta.path.clone());
                return true;
            }
            Ok(StreamFileOutcome::Skipped(_)) => {
                stats.skipped_entries.fetch_add(1, Ordering::Relaxed);
                // This hardlink could not be opened either; leave `left_out` intact so a
                // later hardlink in the same slice may still be promoted.
                return true;
            }
            Err(err) => {
                failure.record(err);
                result_store.close();
                bb.close();
                return false;
            }
        }
    }

    match encode_entry_header(meta) {
        Ok(bytes) => {
            let len = u64::try_from(bytes.len()).expect("fits");
            if !bb.push(bytes) {
                return false;
            }
            stats.input_bytes.fetch_add(len, Ordering::Relaxed);
            true
        }
        Err(e) => {
            failure.record(e.to_string());
            result_store.close();
            bb.close();
            false
        }
    }
}

fn run_output_loop(
    mut sink: Box<dyn PaxSink>,
    mut hasher: blake3::Hasher,
    bb: &BoundedBuffer,
    stats: &PaxProgressState,
    failure: &SharedFailure,
    result_store: &ResultStore,
) -> (Box<dyn PaxSink>, blake3::Hasher) {
    while let Some(chunk) = bb.pop() {
        hasher.update(&chunk);
        if let Err(err) = sink.write_chunk(&chunk) {
            failure.record(err);
            result_store.close();
            bb.close();
            break;
        }
        stats
            .output_bytes
            .fetch_add(u64::try_from(chunk.len()).expect("fits"), Ordering::Relaxed);
    }
    stats.buffer_used.store(0, Ordering::Relaxed);
    (sink, hasher)
}

// ---------------------------------------------------------------------------
// High-level SliceDriver (planned & unplanned modes)
// ---------------------------------------------------------------------------

struct SliceDriver<'a> {
    opts: &'a PaxWriterOptions,
    stats: Arc<PaxProgressState>,
    idle: Option<(Box<dyn PaxSink>, blake3::Hasher)>,
    active: Option<ActiveSlicePipeline>,
    slices_emitted: u64,
}

impl<'a> SliceDriver<'a> {
    fn new(opts: &'a PaxWriterOptions, sink: Box<dyn PaxSink>, stats: Arc<PaxProgressState>) -> Self {
        Self {
            opts,
            stats,
            idle: Some((sink, blake3::Hasher::new())),
            active: None,
            slices_emitted: 0,
        }
    }

    fn ensure_slice(&mut self, slice_num: u64) -> Result<(), PaxPipelineError> {
        if let Some(ref act) = self.active {
            if act.slice_num == slice_num {
                return Ok(());
            }
            let finished = self.active.take().expect("active").finish()?;
            self.idle = Some(finished);
        }
        let (mut sink, hasher) = self.idle.take().expect("sink available");
        sink.begin_slice(slice_num)
            .map_err(PaxPipelineError::Runtime)?;
        self.slices_emitted += 1;
        self.active = Some(ActiveSlicePipeline::start(
            slice_num,
            self.opts,
            sink,
            hasher,
            &self.stats,
        ));
        Ok(())
    }

    fn emit_plan_entry(&mut self, base_dir: &Path, entry: &PlanEntry) -> Result<(), PaxPipelineError> {
        self.ensure_slice(entry.slice)?;
        self.stats.walked_entries.fetch_add(1, Ordering::Relaxed);
        if self.opts.verbose >= 2 {
            neotape_core::common::write_diagnostic(&format!(
                "{}: entry: slice={} kind={} size={} path={}",
                self.opts.log_label,
                entry.slice,
                char::from(entry.kind.as_byte()),
                entry.size,
                escape_bytes_for_diagnostic(&entry.path)
            ));
        }
        let open_path = base_dir.join(OsStr::from_bytes(&entry.path));
        let meta = PaxEntryMeta::from(entry);
        let pipe = self.active.as_mut().expect("active slice");

        match entry.kind {
            PlanKind::Hardlink => {
                pipe.enqueue_planned_hardlink(open_path, meta, self.opts.strict, self.opts.sparse)
            }
            PlanKind::Regular => pipe.enqueue_regular(FileJob {
                open_path,
                meta,
                policy: FileReadPolicy {
                    planned: true,
                    strict: self.opts.strict,
                    expected_blake3_hex: entry.blake3_hex.clone(),
                    has_other_links: entry.nlink.is_some_and(|n| n > 1),
                    sparse: self.opts.sparse,
                },
            }),
            _ => {
                let header = encode_entry_header(&meta)?;
                pipe.enqueue_inline(header, true)
            }
        }
    }

    fn emit_unplanned_entry(
        &mut self,
        open_path: PathBuf,
        meta: PaxEntryMeta,
        has_other_links: bool,
    ) -> Result<(), PaxPipelineError> {
        self.ensure_slice(1)?;
        self.stats.walked_entries.fetch_add(1, Ordering::Relaxed);
        if self.opts.verbose >= 2 {
            neotape_core::common::write_diagnostic(&format!(
                "{}: entry: slice=1 kind={} size={} path={}",
                self.opts.log_label,
                char::from(meta.kind.as_byte()),
                meta.size,
                escape_bytes_for_diagnostic(&meta.path)
            ));
        }
        let pipe = self.active.as_mut().expect("active slice");
        match meta.kind {
            PlanKind::Hardlink => {
                pipe.enqueue_planned_hardlink(open_path, meta, false, self.opts.sparse)
            }
            PlanKind::Regular => pipe.enqueue_regular(FileJob {
                open_path,
                meta,
                policy: FileReadPolicy {
                    planned: false,
                    strict: false,
                    expected_blake3_hex: String::new(),
                    has_other_links,
                    sparse: self.opts.sparse,
                },
            }),
            _ => {
                let header = encode_entry_header(&meta)?;
                pipe.enqueue_inline(header, true)
            }
        }
    }

    fn warn(&mut self, msg: &str) {
        self.stats.warning_count.fetch_add(1, Ordering::Relaxed);
        if let Some((ref mut sink, _)) = self.idle {
            sink.warn(msg);
        } else {
            neotape_core::common::write_diagnostic(&format!("neotape-pax: warning: {msg}"));
        }
    }

    fn finish_all(mut self) -> Result<PaxWriteResult, PaxPipelineError> {
        if let Some(mut pipe) = self.active.take() {
            pipe.enqueue_inline(vec![0u8; TAR_EOA_SIZE], false)?;
            let finished = pipe.finish()?;
            self.idle = Some(finished);
        }
        let (_, hasher) = self.idle.take().expect("sink returned");
        Ok(PaxWriteResult {
            input_bytes: self.stats.input_bytes.load(Ordering::Relaxed),
            output_bytes: self.stats.output_bytes.load(Ordering::Relaxed),
            walked_entries: self.stats.walked_entries.load(Ordering::Relaxed),
            slices_emitted: self.slices_emitted,
            warning_count: self.stats.warning_count.load(Ordering::Relaxed),
            skipped_entries: self.stats.skipped_entries.load(Ordering::Relaxed),
            blake3_hex: hex_encode(hasher.finalize().as_bytes()),
        })
    }

    fn abort(mut self) {
        if let Some(pipe) = self.active.take() {
            let _ = pipe.abort();
        }
    }
}

fn drive_planned(
    driver: &mut SliceDriver<'_>,
    base_dir: &Path,
    plan_path: &Path,
) -> Result<(), PaxPipelineError> {
    let file = File::open(plan_path)?;
    let mut reader = PlanReader::open(
        BufReader::with_capacity(256 * 1024, file),
        driver.opts.metadata_buffer_size,
        HardlinkBudgetPolicy::Reject,
    )?;

    let effective_base = match reader.header().chdir.as_deref() {
        Some(dir) => resolve_base_dir(base_dir, dir)?,
        None => base_dir.to_path_buf(),
    };

    let first_slice = driver.opts.first_slice.max(1);
    while let Some(entry) = reader.next_entry()? {
        if entry.slice < first_slice {
            continue;
        }
        driver.emit_plan_entry(&effective_base, &entry)?;
    }

    if first_slice > 1 && driver.slices_emitted == 0 {
        return Err(PaxPipelineError::InvalidConfig(format!(
            "plan {} has no slice {first_slice}",
            display_path(plan_path)
        )));
    }
    Ok(())
}

fn drive_unplanned(
    driver: &mut SliceDriver<'_>,
    base_dir: &Path,
    sources: &[OsString],
) -> Result<(), PaxPipelineError> {
    let mut specs = Vec::with_capacity(sources.len());
    for src in sources {
        specs.push(make_source_spec(base_dir, src.as_os_str())?);
    }

    let mut name_cache = NameCache::new();
    let mut inodes: HashMap<InodeKey, Vec<u8>> = HashMap::new();
    let one_fs = driver.opts.one_file_system;
    driver.ensure_slice(1)?;

    for spec in &specs {
        walk_unplanned_source(driver, spec, one_fs, &mut name_cache, &mut inodes)?;
    }
    Ok(())
}

fn walk_unplanned_source(
    driver: &mut SliceDriver<'_>,
    spec: &SourceSpec,
    one_fs: bool,
    name_cache: &mut NameCache,
    inodes: &mut HashMap<InodeKey, Vec<u8>>,
) -> Result<(), PaxPipelineError> {
    let root = stat_entry(&spec.open_path, spec, false, false, None);
    if let Some(w) = root.warning {
        if root.entry.is_none() {
            return Err(PaxPipelineError::InvalidConfig(w));
        }
        driver.warn(&w);
    }
    let Some(root_entry) = root.entry else {
        return Ok(());
    };
    let root_dev = Some(root_entry.dev);
    let is_root_dir = root_entry.kind == PlanKind::Directory;
    emit_scanned_unplanned(driver, root_entry, name_cache, inodes)?;

    if !is_root_dir {
        return Ok(());
    }

    let mut stack = vec![spec.open_path.clone()];
    while let Some(dir) = stack.pop() {
        let children = match sorted_children(&dir) {
            Ok(c) => c,
            Err(err) => {
                driver.warn(&format!("readdir {}: {err}", display_path(&dir)));
                continue;
            }
        };
        let mut subdirs = Vec::new();
        for child in children {
            let outcome = stat_entry(&child, spec, one_fs, false, root_dev);
            let had_warning = outcome.warning.is_some();
            if let Some(w) = outcome.warning {
                driver.warn(&w);
            }
            let Some(entry) = outcome.entry else {
                if had_warning {
                    driver.stats.skipped_entries.fetch_add(1, Ordering::Relaxed);
                }
                continue;
            };
            if entry.kind == PlanKind::Directory {
                subdirs.push(entry.source_path.clone());
            }
            emit_scanned_unplanned(driver, entry, name_cache, inodes)?;
        }
        // Push subdirectories in reverse so DFS visits sorted lexicographical order.
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }
    Ok(())
}

fn emit_scanned_unplanned(
    driver: &mut SliceDriver<'_>,
    mut entry: crate::walker::ScannedEntry,
    name_cache: &mut NameCache,
    inodes: &mut HashMap<InodeKey, Vec<u8>>,
) -> Result<(), PaxPipelineError> {
    entry.uname = name_cache.resolve_user(entry.uid);
    entry.gname = name_cache.resolve_group(entry.gid);

    let mut kind = entry.kind;
    let mut size = entry.size;
    let mut link_target = entry.link_target;
    let mut rdev = entry.rdev;

    if kind != PlanKind::Directory && entry.nlink > 1 {
        let key = InodeKey {
            dev: entry.dev,
            ino: entry.ino,
        };
        if let Some(first_path) = inodes.get(&key) {
            kind = PlanKind::Hardlink;
            size = 0;
            link_target = Some(first_path.clone());
            rdev = None;
        } else {
            inodes.insert(key, entry.archive_path.clone());
        }
    }

    let has_other_links =
        kind != PlanKind::Directory && kind != PlanKind::Hardlink && entry.nlink > 1;
    let meta = PaxEntryMeta {
        path: entry.archive_path,
        kind,
        mode: entry.mode,
        size,
        mtime: entry.mtime,
        uid: Some(entry.uid),
        uname: entry.uname,
        gid: Some(entry.gid),
        gname: entry.gname,
        link_target,
        rdev,
    };
    driver.emit_unplanned_entry(entry.source_path, meta, has_other_links)
}

/// Run the multi-threaded PAX writer in either planned (`opts.plan_path`) or unplanned
/// (`opts.sources`) mode, delivering ordered chunks to `sink`.
pub fn write_pax(
    opts: &PaxWriterOptions,
    base_cwd: &Path,
    sink: Box<dyn PaxSink>,
    stats: Arc<PaxProgressState>,
) -> Result<PaxWriteResult, PaxPipelineError> {
    if opts.plan_path.is_some() && !opts.sources.is_empty() {
        return Err(PaxPipelineError::InvalidConfig(
            "positional sources cannot be used with --plan".to_owned(),
        ));
    }
    if opts.plan_path.is_none() && opts.sources.is_empty() {
        return Err(PaxPipelineError::InvalidConfig(
            "at least one source path or --plan is required".to_owned(),
        ));
    }
    if opts.buffer_waterline_pct > 100 {
        return Err(PaxPipelineError::InvalidConfig(
            "buffer waterline must be within 0..=100".to_owned(),
        ));
    }

    let effective_base = match opts.chdir.as_deref() {
        Some(dir) => resolve_base_dir(base_cwd, dir)?,
        None => base_cwd.to_path_buf(),
    };

    let mut driver = SliceDriver::new(opts, sink, stats);
    let run_res = if let Some(ref plan_path) = opts.plan_path {
        drive_planned(&mut driver, &effective_base, plan_path)
    } else {
        drive_unplanned(&mut driver, &effective_base, &opts.sources)
    };

    match run_res {
        Ok(()) => driver.finish_all(),
        Err(err) => {
            driver.abort();
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::planner::{PlanReporter, PlannerConfig, generate_plan};
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use tempfile::TempDir;

    struct VecSink {
        slices: Vec<(u64, Vec<u8>)>,
        warnings: Arc<Mutex<Vec<String>>>,
    }

    impl PaxSink for VecSink {
        fn begin_slice(&mut self, slice: u64) -> Result<(), String> {
            self.slices.push((slice, Vec::new()));
            Ok(())
        }
        fn write_chunk(&mut self, bytes: &[u8]) -> Result<(), String> {
            self.slices.last_mut().expect("slice open").1.extend_from_slice(bytes);
            Ok(())
        }
        fn warn(&mut self, msg: &str) {
            self.warnings.lock().unwrap().push(msg.to_owned());
        }
    }

    struct CaptureSink {
        buf: Arc<Mutex<Vec<u8>>>,
        warnings: Arc<Mutex<Vec<String>>>,
    }

    impl PaxSink for CaptureSink {
        fn write_chunk(&mut self, bytes: &[u8]) -> Result<(), String> {
            self.buf.lock().unwrap().extend_from_slice(bytes);
            Ok(())
        }
        fn warn(&mut self, msg: &str) {
            self.warnings.lock().unwrap().push(msg.to_owned());
        }
    }

    struct NullReporter;
    impl PlanReporter for NullReporter {
        fn warn(&mut self, _msg: &str) {}
        fn slice_emitted(&mut self, _s: u64, _c: usize, _b: u64) {}
        fn entry_emitted(&mut self, _e: &crate::walker::ScannedEntry) {}
    }

    #[test]
    fn skipped_hardlink_target_promotes_second_link_and_repoints_third_link() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("data");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("link1.txt"), b"promoted payload bytes").unwrap();
        fs::hard_link(src.join("link1.txt"), src.join("link2.txt")).unwrap();
        fs::hard_link(src.join("link1.txt"), src.join("link3.txt")).unwrap();

        let plan_path = dir.path().join("test.plan");
        let cfg = PlannerConfig {
            chdir: Some(dir.path().as_os_str().as_encoded_bytes().to_vec()),
            sources: vec![OsString::from("data")],
            hash_files: true,
            ..PlannerConfig::default()
        };
        let mut plan_file = File::create(&plan_path).unwrap();
        generate_plan(&cfg, dir.path(), &mut plan_file, &mut NullReporter).unwrap();
        drop(plan_file);

        // Remove link1.txt BEFORE archiving so link2.txt must be promoted to regular file
        // and link3.txt must link to data/link2.txt!
        fs::remove_file(src.join("link1.txt")).unwrap();

        let warnings = Arc::new(Mutex::new(Vec::new()));
        let sink_out = Arc::new(Mutex::new(Vec::<u8>::new()));

        let opts = PaxWriterOptions {
            plan_path: Some(plan_path.clone()),
            io_threads: 4,
            output_buffer_size: 4 * 1024 * 1024,
            ..PaxWriterOptions::default()
        };
        let res = write_pax(
            &opts,
            dir.path(),
            Box::new(CaptureSink {
                buf: Arc::clone(&sink_out),
                warnings: Arc::clone(&warnings),
            }),
            Arc::new(PaxProgressState::default()),
        )
        .unwrap();
        assert_eq!(res.slices_emitted, 1);

        let wlist = warnings.lock().unwrap();
        assert!(
            wlist.iter().any(|w| w.contains("promoted hardlink data/link2.txt")),
            "expected promotion warning, got: {wlist:?}"
        );

        // Extract with bsdtar and verify link2.txt and link3.txt share one inode & exact bytes!
        let tar_path = dir.path().join("out.pax");
        fs::write(&tar_path, sink_out.lock().unwrap().as_slice()).unwrap();
        let restore_dir = dir.path().join("restored");
        fs::create_dir_all(&restore_dir).unwrap();
        let st = std::process::Command::new("bsdtar")
            .env("LC_ALL", "C.UTF-8")
            .args(["-xpf"])
            .arg(&tar_path)
            .args(["-C"])
            .arg(&restore_dir)
            .status()
            .unwrap();
        assert!(st.success());
        assert!(!restore_dir.join("data/link1.txt").exists());
        assert_eq!(
            fs::read(restore_dir.join("data/link2.txt")).unwrap(),
            b"promoted payload bytes"
        );
        assert_eq!(
            fs::read(restore_dir.join("data/link3.txt")).unwrap(),
            b"promoted payload bytes"
        );
        let m2 = fs::symlink_metadata(restore_dir.join("data/link2.txt")).unwrap();
        let m3 = fs::symlink_metadata(restore_dir.join("data/link3.txt")).unwrap();
        assert_eq!(m2.ino(), m3.ino(), "link2 and link3 must remain hardlinked");

        // Strict mode must fail on the missing link1.txt instead of promoting.
        let strict_opts = PaxWriterOptions {
            plan_path: Some(plan_path),
            strict: true,
            ..PaxWriterOptions::default()
        };
        let err = write_pax(
            &strict_opts,
            dir.path(),
            Box::new(VecSink {
                slices: Vec::new(),
                warnings: Arc::new(Mutex::new(Vec::new())),
            }),
            Arc::new(PaxProgressState::default()),
        );
        assert!(err.is_err());
    }

    #[test]
    fn planned_regular_swapped_with_fifo_does_not_hang_and_counts_warnings() {
        // B6 + M4: replacing a planned regular file with a POSIX FIFO must NOT block
        // open_regular_nofollow, stat_entry(--hash), or write_pax (warning or strict).
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src");
        fs::create_dir(&src).unwrap();
        let victim = src.join("victim.bin");
        fs::write(&victim, b"original-regular-file").unwrap();

        let plan_path = dir.path().join("fifo.plan");
        let cfg = PlannerConfig {
            chdir: Some(dir.path().as_os_str().as_encoded_bytes().to_vec()),
            sources: vec![OsString::from("src")],
            hash_files: true,
            ..PlannerConfig::default()
        };
        let mut pf = File::create(&plan_path).unwrap();
        generate_plan(&cfg, dir.path(), &mut pf, &mut NullReporter).unwrap();
        drop(pf);

        // Swap the regular file with a FIFO that has NO writer!
        fs::remove_file(&victim).unwrap();
        let st = std::process::Command::new("mkfifo")
            .arg(&victim)
            .status()
            .unwrap();
        assert!(st.success());

        let warnings = Arc::new(Mutex::new(Vec::new()));
        let res = write_pax(
            &PaxWriterOptions {
                plan_path: Some(plan_path.clone()),
                io_threads: 2,
                ..PaxWriterOptions::default()
            },
            dir.path(),
            Box::new(CaptureSink {
                buf: Arc::new(Mutex::new(Vec::new())),
                warnings: Arc::clone(&warnings),
            }),
            Arc::new(PaxProgressState::default()),
        )
        .unwrap();
        assert_eq!(res.warning_count, 1);
        assert_eq!(res.skipped_entries, 1);
        assert_eq!(warnings.lock().unwrap().len(), 1);

        // Strict mode must fail promptly without hanging.
        let strict_err = write_pax(
            &PaxWriterOptions {
                plan_path: Some(plan_path),
                strict: true,
                io_threads: 2,
                ..PaxWriterOptions::default()
            },
            dir.path(),
            Box::new(CaptureSink {
                buf: Arc::new(Mutex::new(Vec::new())),
                warnings: Arc::new(Mutex::new(Vec::new())),
            }),
            Arc::new(PaxProgressState::default()),
        );
        assert!(strict_err.is_err());
    }

    #[test]
    fn unplanned_hardlink_promotes_second_link_and_repoints_third() {
        // M9: unplanned mode promotes second hardlink and repoints third link when
        // first hardlink disappears between lstat and open.
        let dir = TempDir::new().unwrap();
        let payload = b"unplanned-promoted-data";
        let f2 = dir.path().join("link2.txt");
        fs::write(&f2, payload).unwrap();
        let f3 = dir.path().join("link3.txt");
        fs::hard_link(&f2, &f3).unwrap();

        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let warnings = Arc::new(Mutex::new(Vec::<String>::new()));
        let opts = PaxWriterOptions {
            sources: vec![OsString::from(".")],
            io_threads: 2,
            ..PaxWriterOptions::default()
        };
        let mut driver = SliceDriver::new(
            &opts,
            Box::new(CaptureSink {
                buf: Arc::clone(&buf),
                warnings: Arc::clone(&warnings),
            }),
            Arc::new(PaxProgressState::default()),
        );
        let entry_meta = |path: &[u8], kind, size, target: Option<&[u8]>| PaxEntryMeta {
            path: path.to_vec(),
            kind,
            mode: 0o644,
            size,
            mtime: None,
            uid: None,
            uname: Vec::new(),
            gid: None,
            gname: Vec::new(),
            link_target: target.map(<[u8]>::to_vec),
            rdev: None,
        };
        driver
            .emit_unplanned_entry(
                dir.path().join("missing_link1.txt"),
                entry_meta(b"link1.txt", PlanKind::Regular, payload.len() as u64, None),
                true,
            )
            .unwrap();
        driver
            .emit_unplanned_entry(
                f2,
                entry_meta(b"link2.txt", PlanKind::Hardlink, 0, Some(b"link1.txt")),
                false,
            )
            .unwrap();
        driver
            .emit_unplanned_entry(
                f3,
                entry_meta(b"link3.txt", PlanKind::Hardlink, 0, Some(b"link1.txt")),
                false,
            )
            .unwrap();
        let res = driver.finish_all().unwrap();
        assert_eq!(res.skipped_entries, 1);
        assert!(res.warning_count >= 2);

        let tar_path = dir.path().join("unplanned.pax");
        fs::write(&tar_path, buf.lock().unwrap().as_slice()).unwrap();
        let out_dir = dir.path().join("out");
        fs::create_dir(&out_dir).unwrap();
        let st = std::process::Command::new("bsdtar")
            .env("LC_ALL", "C.UTF-8")
            .args(["-xpf"])
            .arg(&tar_path)
            .args(["-C"])
            .arg(&out_dir)
            .status()
            .unwrap();
        assert!(st.success());
        assert_eq!(fs::read(out_dir.join("link2.txt")).unwrap(), payload);
        assert_eq!(fs::read(out_dir.join("link3.txt")).unwrap(), payload);
        assert_eq!(
            fs::symlink_metadata(out_dir.join("link2.txt")).unwrap().ino(),
            fs::symlink_metadata(out_dir.join("link3.txt")).unwrap().ino()
        );
    }

    #[test]
    fn abort_active_slice_preserves_collected_warnings() {
        struct FailOnWriteSink {
            warnings: Arc<Mutex<Vec<String>>>,
        }
        impl PaxSink for FailOnWriteSink {
            fn write_chunk(&mut self, _bytes: &[u8]) -> Result<(), String> {
                Err("forced sink failure".to_owned())
            }
            fn warn(&mut self, msg: &str) {
                self.warnings.lock().unwrap().push(msg.to_owned());
            }
        }

        // M4: aborting an active slice must flush collected warnings rather than dropping them.
        let dir = TempDir::new().unwrap();
        let opts = PaxWriterOptions {
            sources: vec![OsString::from(".")],
            io_threads: 2,
            ..PaxWriterOptions::default()
        };
        let abort_warnings = Arc::new(Mutex::new(Vec::<String>::new()));
        let mut abort_driver = SliceDriver::new(
            &opts,
            Box::new(FailOnWriteSink {
                warnings: Arc::clone(&abort_warnings),
            }),
            Arc::new(PaxProgressState::default()),
        );
        abort_driver
            .emit_unplanned_entry(
                dir.path().join("does_not_exist.bin"),
                PaxEntryMeta {
                    path: b"does_not_exist.bin".to_vec(),
                    kind: PlanKind::Regular,
                    mode: 0o644,
                    size: 10,
                    mtime: None,
                    uid: None,
                    uname: Vec::new(),
                    gid: None,
                    gname: Vec::new(),
                    link_target: None,
                    rdev: None,
                },
                false,
            )
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        abort_driver.abort();
        assert!(
            !abort_warnings.lock().unwrap().is_empty(),
            "abort() must drain collected warnings to sink"
        );
    }
}
