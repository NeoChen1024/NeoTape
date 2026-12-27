//! Parallel streaming Plan v1 generator (`neotape-plan`).
//!
//! Packs source trees into self-contained 1-based slices with bounded metadata memory,
//! intra-slice hardlink grouping, parallel directory `lstat` + optional BLAKE3 hashing,
//! and strict Plan v1 serialization.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use crossbeam_channel::{Receiver, Sender, bounded};
use neotape_core::plan::{
    DEFAULT_METADATA_BUFFER_BYTES, PlanEntry, PlanError, PlanHeader, PlanKind, write_plan_entry,
    write_plan_header,
};
use thiserror::Error;

use crate::source_spec::{
    SourceSpec, SourceSpecError, make_source_spec, require_plan_path_names_source, resolve_base_dir,
};
use crate::walker::{
    InodeKey, NameCache, ScannedEntry, StatOutcome, compute_file_blake3_hex_with_counter,
    display_path, sorted_children, stat_entry_with_progress,
};

/// Default target slice apparent size (64 GiB).
pub const DEFAULT_SLICE_SIZE_BYTES: u64 = 64 * 1024 * 1024 * 1024;
/// Maximum directories held in the BFS frontier before draining.
const DIRECTORY_FRONTIER_CAPACITY: usize = 4096;
/// Fixed per-entry metadata memory accounting floor (strictly exceeds `PlanReader`'s 128B).
const PLANNER_ENTRY_OVERHEAD_BYTES: usize = 256;

/// Shared lock-free progress counters updated during [`generate_plan`].
#[derive(Debug, Default)]
pub struct PlanProgressState {
    pub entries_scanned: AtomicU64,
    pub apparent_bytes: AtomicU64,
    pub hashed_bytes: AtomicU64,
    pub current_slice: AtomicU64,
}

/// Configuration for [`generate_plan`].
#[derive(Debug, Clone)]
pub struct PlannerConfig {
    pub archive_name: Option<String>,
    pub created_utc: Option<i64>,
    pub chdir: Option<Vec<u8>>,
    pub sources: Vec<OsString>,
    pub slice_size: u64,
    pub metadata_buffer_size: usize,
    pub one_file_system: bool,
    pub hash_files: bool,
    pub io_threads: usize,
    /// Verbosity level: `0` = summary only, `1` (`-v`) = per-slice summaries, `2+` (`-vv`) = per-entry listings.
    pub verbose: u8,
    pub progress: Option<Arc<PlanProgressState>>,
}

impl Default for PlannerConfig {
    fn default() -> Self {
        Self {
            archive_name: None,
            created_utc: None,
            chdir: None,
            sources: Vec::new(),
            slice_size: DEFAULT_SLICE_SIZE_BYTES,
            metadata_buffer_size: DEFAULT_METADATA_BUFFER_BYTES,
            one_file_system: false,
            hash_files: false,
            io_threads: 1,
            verbose: 0,
            progress: None,
        }
    }
}

/// Summary statistics emitted by [`generate_plan`].
#[derive(Debug, Clone, Default)]
pub struct PlanSummary {
    pub total_entries: u64,
    pub total_apparent_bytes: u64,
    pub slice_sizes: Vec<u64>,
}

/// Errors returned by [`generate_plan`].
#[derive(Debug, Error)]
pub enum PlannerError {
    #[error("{0}")]
    InvalidConfig(String),
    #[error(transparent)]
    Source(#[from] SourceSpecError),
    #[error(transparent)]
    Plan(#[from] PlanError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Sink for operator diagnostics, warnings, and optional slice/entry listings.
pub trait PlanReporter {
    fn warn(&mut self, msg: &str);
    fn slice_emitted(&mut self, slice_num: u64, entry_count: usize, apparent_bytes: u64);
    fn entry_emitted(&mut self, entry: &ScannedEntry);
}

#[derive(Default)]
struct SlicePlan {
    entries: Vec<ScannedEntry>,
    apparent_bytes: u64,
    allocated_bytes: usize,
    sealed: bool,
    inode_first_path: HashMap<InodeKey, Vec<u8>>,
}

fn entry_allocated_bytes(entry: &ScannedEntry) -> usize {
    PLANNER_ENTRY_OVERHEAD_BYTES
        .saturating_add(entry.source_path.as_os_str().len())
        .saturating_add(entry.archive_path.len())
        .saturating_add(entry.uname.len())
        .saturating_add(entry.gname.len())
        .saturating_add(entry.blake3_hex.len())
        .saturating_add(entry.link_target.as_ref().map_or(0, Vec::len))
}

fn slice_preadd_limit(slice_size: u64) -> u64 {
    slice_size.saturating_add(slice_size / 2)
}

fn should_start_next_slice(slice: &SlicePlan, entry: &ScannedEntry, slice_size: u64) -> bool {
    if slice.entries.is_empty() {
        return false;
    }
    if slice.sealed {
        return true;
    }
    let limit = slice_preadd_limit(slice_size);
    slice.apparent_bytes > limit || entry.size > limit.saturating_sub(slice.apparent_bytes)
}

struct SlicePacker<'a, W: Write, R: PlanReporter> {
    out: &'a mut W,
    reporter: &'a mut R,
    slice_size: u64,
    metadata_buffer_size: usize,
    hash_files: bool,
    verbose: u8,
    next_slice_num: u64,
    pending: VecDeque<SlicePlan>,
    total_allocated_bytes: usize,
    summary: PlanSummary,
    progress: Option<Arc<PlanProgressState>>,
}

impl<'a, W: Write, R: PlanReporter> SlicePacker<'a, W, R> {
    fn new(out: &'a mut W, reporter: &'a mut R, cfg: &PlannerConfig) -> Self {
        Self {
            out,
            reporter,
            slice_size: cfg.slice_size,
            metadata_buffer_size: cfg.metadata_buffer_size,
            hash_files: cfg.hash_files,
            verbose: cfg.verbose,
            next_slice_num: 1,
            pending: VecDeque::new(),
            total_allocated_bytes: 0,
            summary: PlanSummary::default(),
            progress: cfg.progress.clone(),
        }
    }

    fn emit_slice(&mut self, slice: &SlicePlan) -> Result<(), PlannerError> {
        let slice_num = self.next_slice_num;
        self.next_slice_num += 1;
        for (idx, e) in slice.entries.iter().enumerate() {
            let file_num = u64::try_from(idx + 1).expect("usize fits in u64");
            let nlink = if !matches!(e.kind, PlanKind::Directory | PlanKind::Hardlink)
                && e.nlink > 1
            {
                Some(e.nlink)
            } else {
                None
            };
            let plan_entry = PlanEntry {
                slice: slice_num,
                file_num,
                kind: e.kind,
                mode: e.mode,
                size: e.size,
                mtime: e.mtime,
                uid: Some(e.uid),
                uname: e.uname.clone(),
                gid: Some(e.gid),
                gname: e.gname.clone(),
                rdev: e.rdev,
                blake3_hex: e.blake3_hex.clone(),
                path: e.archive_path.clone(),
                link_target: e.link_target.clone(),
                nlink,
            };
            write_plan_entry(self.out, &plan_entry)?;
        }
        if self.verbose >= 1 {
            self.reporter
                .slice_emitted(slice_num, slice.entries.len(), slice.apparent_bytes);
        }
        if self.verbose >= 2 {
            for e in &slice.entries {
                self.reporter.entry_emitted(e);
            }
        }
        self.summary.slice_sizes.push(slice.apparent_bytes);
        Ok(())
    }

    fn evict_if_needed(&mut self) -> Result<(), PlannerError> {
        while let Some(front) = self.pending.front() {
            let over_budget = self.total_allocated_bytes >= self.metadata_buffer_size;
            let can_evict = self.pending.len() > 1
                || front.sealed
                || front.allocated_bytes >= self.metadata_buffer_size;
            if !(over_budget && can_evict) {
                break;
            }
            let slice = self.pending.pop_front().expect("checked front");
            self.total_allocated_bytes = self
                .total_allocated_bytes
                .saturating_sub(slice.allocated_bytes);
            self.emit_slice(&slice)?;
        }
        Ok(())
    }

    fn append_to_slice(&mut self, slice_idx: usize, entry: ScannedEntry) {
        let entry_bytes = entry_allocated_bytes(&entry);
        let entry_size = entry.size;
        let slice = &mut self.pending[slice_idx];
        slice.apparent_bytes = slice.apparent_bytes.saturating_add(entry_size);
        slice.allocated_bytes = slice.allocated_bytes.saturating_add(entry_bytes);
        self.total_allocated_bytes = self.total_allocated_bytes.saturating_add(entry_bytes);
        self.summary.total_entries += 1;
        self.summary.total_apparent_bytes =
            self.summary.total_apparent_bytes.saturating_add(entry_size);
        if let Some(ref prog) = self.progress {
            prog.entries_scanned.fetch_add(1, Ordering::Relaxed);
            prog.apparent_bytes.fetch_add(entry_size, Ordering::Relaxed);
            let active_slice = self
                .next_slice_num
                .saturating_add(u64::try_from(slice_idx).expect("usize fits in u64"));
            prog.current_slice.store(active_slice, Ordering::Relaxed);
        }
        slice.entries.push(entry);
        if slice.apparent_bytes >= self.slice_size {
            slice.sealed = true;
        }
    }

    fn add(&mut self, mut entry: ScannedEntry) -> Result<(), PlannerError> {
        if entry.kind != PlanKind::Directory && entry.nlink > 1 {
            let key = InodeKey {
                dev: entry.dev,
                ino: entry.ino,
            };
            let existing_idx = self
                .pending
                .iter()
                .position(|s| s.inode_first_path.contains_key(&key));
            if let Some(idx) = existing_idx {
                let first_path = self.pending[idx].inode_first_path[&key].clone();
                entry.kind = PlanKind::Hardlink;
                entry.link_target = Some(first_path);
                entry.size = 0;
                entry.rdev = None;
                entry.blake3_hex.clear();
                self.append_to_slice(idx, entry);
                self.evict_if_needed()?;
                return Ok(());
            }
        }

        // Multi-link regular files were skipped during parallel scan so hardlink records
        // do not waste I/O; hash the first link of this inode in the slice now.
        if self.hash_files && entry.kind == PlanKind::Regular && entry.nlink > 1 {
            let hash_counter = self.progress.as_deref().map(|p| &p.hashed_bytes);
            match compute_file_blake3_hex_with_counter(&entry.source_path, hash_counter) {
                Ok(h) => entry.blake3_hex = h,
                Err(err) => {
                    self.reporter
                        .warn(&format!("hash {}: {err}", display_path(&entry.source_path)));
                }
            }
        }

        let start_new = self
            .pending
            .back()
            .is_none_or(|back| should_start_next_slice(back, &entry, self.slice_size));
        if start_new {
            if let Some(back) = self.pending.back_mut() {
                back.sealed = true;
            }
            self.pending.push_back(SlicePlan::default());
        }

        let target_idx = self.pending.len() - 1;
        if !matches!(entry.kind, PlanKind::Directory | PlanKind::Hardlink) && entry.nlink > 1 {
            let key = InodeKey {
                dev: entry.dev,
                ino: entry.ino,
            };
            self.pending[target_idx]
                .inode_first_path
                .entry(key)
                .or_insert_with(|| entry.archive_path.clone());
        }
        self.append_to_slice(target_idx, entry);
        self.evict_if_needed()?;
        Ok(())
    }

    fn flush_all(&mut self) -> Result<(), PlannerError> {
        while let Some(slice) = self.pending.pop_front() {
            self.total_allocated_bytes = self
                .total_allocated_bytes
                .saturating_sub(slice.allocated_bytes);
            self.emit_slice(&slice)?;
        }
        Ok(())
    }
}

struct LstatJob {
    index: usize,
    path: PathBuf,
    spec: Arc<SourceSpec>,
    one_file_system: bool,
    hash_files: bool,
    root_device: Option<u64>,
}

struct LstatWorkerPool {
    job_tx: Option<Sender<LstatJob>>,
    res_rx: Receiver<(usize, StatOutcome)>,
    window: usize,
    workers: Vec<thread::JoinHandle<()>>,
}

impl LstatWorkerPool {
    fn new(worker_count: usize, progress: Option<&Arc<PlanProgressState>>) -> Self {
        let cap = (worker_count * 4).max(4);
        let (job_tx, job_rx) = bounded::<LstatJob>(cap);
        let (res_tx, res_rx) = bounded::<(usize, StatOutcome)>(cap);
        let mut workers = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let rx = job_rx.clone();
            let tx = res_tx.clone();
            let prog = progress.cloned();
            workers.push(thread::spawn(move || {
                let hash_counter = prog.as_deref().map(|p| &p.hashed_bytes);
                while let Ok(job) = rx.recv() {
                    let outcome = stat_entry_with_progress(
                        &job.path,
                        &job.spec,
                        job.one_file_system,
                        job.hash_files,
                        job.root_device,
                        hash_counter,
                    );
                    if tx.send((job.index, outcome)).is_err() {
                        break;
                    }
                }
            }));
        }
        Self {
            job_tx: Some(job_tx),
            res_rx,
            window: cap,
            workers,
        }
    }

    fn collect(
        &self,
        paths: &[PathBuf],
        spec: &Arc<SourceSpec>,
        one_file_system: bool,
        hash_files: bool,
        root_device: Option<u64>,
    ) -> Vec<StatOutcome> {
        let tx = self.job_tx.as_ref().expect("pool active");
        let count = paths.len();
        let mut submitted = 0usize;
        let mut received = 0usize;
        let mut ordered: BTreeMap<usize, StatOutcome> = BTreeMap::new();

        while received < count {
            while submitted < count && submitted - received < self.window {
                let job = LstatJob {
                    index: submitted,
                    path: paths[submitted].clone(),
                    spec: Arc::clone(spec),
                    one_file_system,
                    hash_files,
                    root_device,
                };
                if tx.send(job).is_err() {
                    break;
                }
                submitted += 1;
            }
            if let Ok((idx, outcome)) = self.res_rx.recv() {
                ordered.insert(idx, outcome);
                received += 1;
            } else {
                break;
            }
        }
        ordered.into_values().collect()
    }
}

impl Drop for LstatWorkerPool {
    fn drop(&mut self) {
        self.job_tx = None;
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }
}

struct DirWork {
    path: PathBuf,
    spec: Arc<SourceSpec>,
    root_device: Option<u64>,
}

struct Scanner<'a, W: Write, R: PlanReporter> {
    packer: SlicePacker<'a, W, R>,
    pool: Option<LstatWorkerPool>,
    one_file_system: bool,
    hash_files: bool,
    name_cache: NameCache,
    frontier: VecDeque<DirWork>,
}

impl<W: Write, R: PlanReporter> Scanner<'_, W, R> {
    fn resolve_names(&mut self, entry: &mut ScannedEntry) {
        entry.uname = self.name_cache.resolve_user(entry.uid);
        entry.gname = self.name_cache.resolve_group(entry.gid);
    }

    fn process_dir(&mut self, dir: &DirWork) -> Result<(), PlannerError> {
        let children = match sorted_children(&dir.path) {
            Ok(c) => c,
            Err(err) => {
                self.packer
                    .reporter
                    .warn(&format!("readdir {}: {err}", display_path(&dir.path)));
                return Ok(());
            }
        };
        if children.is_empty() {
            return Ok(());
        }

        let outcomes = if let Some(ref pool) = self.pool {
            pool.collect(
                &children,
                &dir.spec,
                self.one_file_system,
                self.hash_files,
                dir.root_device,
            )
        } else {
            let hash_counter = self.packer.progress.as_deref().map(|p| &p.hashed_bytes);
            children
                .iter()
                .map(|p| {
                    stat_entry_with_progress(
                        p,
                        &dir.spec,
                        self.one_file_system,
                        self.hash_files,
                        dir.root_device,
                        hash_counter,
                    )
                })
                .collect()
        };

        let mut child_dirs = Vec::new();
        for outcome in outcomes {
            if let Some(w) = outcome.warning {
                self.packer.reporter.warn(&w);
            }
            let Some(mut entry) = outcome.entry else {
                continue;
            };
            self.resolve_names(&mut entry);
            if entry.kind == PlanKind::Directory {
                child_dirs.push(entry.source_path.clone());
            }
            self.packer.add(entry)?;
        }

        // Push child directories iteratively (no mutual recursion -> O(1) call stack on
        // arbitrarily wide trees, fixing B5). When the frontier is at or above the soft
        // BFS cap, the main loop switches to DFS (`pop_back`), so push in reverse order to
        // preserve deterministic lexicographical traversal.
        if self.frontier.len().saturating_add(child_dirs.len()) >= DIRECTORY_FRONTIER_CAPACITY {
            for path in child_dirs.into_iter().rev() {
                self.frontier.push_back(DirWork {
                    path,
                    spec: Arc::clone(&dir.spec),
                    root_device: dir.root_device,
                });
            }
        } else {
            for path in child_dirs {
                self.frontier.push_back(DirWork {
                    path,
                    spec: Arc::clone(&dir.spec),
                    root_device: dir.root_device,
                });
            }
        }
        Ok(())
    }

    fn scan_source(&mut self, spec: Arc<SourceSpec>) -> Result<(), PlannerError> {
        let hash_counter = self.packer.progress.as_deref().map(|p| &p.hashed_bytes);
        let root = stat_entry_with_progress(
            &spec.open_path,
            &spec,
            false,
            self.hash_files,
            None,
            hash_counter,
        );
        if let Some(w) = root.warning {
            if root.entry.is_none() {
                return Err(PlannerError::InvalidConfig(w));
            }
            self.packer.reporter.warn(&w);
        }
        let Some(mut entry) = root.entry else {
            return Err(PlannerError::InvalidConfig(format!(
                "source {} could not be scanned",
                display_path(&spec.open_path)
            )));
        };
        let root_device = Some(entry.dev);
        self.resolve_names(&mut entry);
        let is_dir = entry.kind == PlanKind::Directory;
        self.packer.add(entry)?;
        if is_dir {
            self.frontier.push_back(DirWork {
                path: spec.open_path.clone(),
                spec,
                root_device,
            });
            while !self.frontier.is_empty() {
                let dir = if self.frontier.len() >= DIRECTORY_FRONTIER_CAPACITY {
                    self.frontier.pop_back()
                } else {
                    self.frontier.pop_front()
                }
                .expect("frontier non-empty");
                self.process_dir(&dir)?;
            }
        }
        Ok(())
    }
}

/// Generate a complete Plan v1 stream from `cfg` into `out`.
pub fn generate_plan<W: Write, R: PlanReporter>(
    cfg: &PlannerConfig,
    base_cwd: &Path,
    out: &mut W,
    reporter: &mut R,
) -> Result<PlanSummary, PlannerError> {
    if cfg.sources.is_empty() {
        return Err(PlannerError::InvalidConfig(
            "at least one source path is required".to_owned(),
        ));
    }
    if cfg.slice_size == 0 {
        return Err(PlannerError::InvalidConfig(
            "slice size must be > 0".to_owned(),
        ));
    }
    if cfg.metadata_buffer_size == 0 {
        return Err(PlannerError::InvalidConfig(
            "metadata buffer size must be > 0".to_owned(),
        ));
    }

    let effective_base = match cfg.chdir.as_deref() {
        Some(dir) => resolve_base_dir(base_cwd, dir)?,
        None => base_cwd.to_path_buf(),
    };

    let mut specs = Vec::with_capacity(cfg.sources.len());
    for src in &cfg.sources {
        let spec = make_source_spec(&effective_base, src.as_os_str())?;
        require_plan_path_names_source(&spec, &effective_base)?;
        specs.push(Arc::new(spec));
    }

    let header = PlanHeader {
        archive_name: cfg.archive_name.clone(),
        created_utc: cfg.created_utc,
        chdir: cfg.chdir.clone(),
    };
    write_plan_header(out, &header)?;

    let worker_count = cfg.io_threads.saturating_sub(1);
    let pool = if worker_count > 0 {
        Some(LstatWorkerPool::new(worker_count, cfg.progress.as_ref()))
    } else {
        None
    };

    let mut scanner = Scanner {
        packer: SlicePacker::new(out, reporter, cfg),
        pool,
        one_file_system: cfg.one_file_system,
        hash_files: cfg.hash_files,
        name_cache: NameCache::new(),
        frontier: VecDeque::new(),
    };

    for spec in specs {
        scanner.scan_source(spec)?;
    }
    drop(scanner.pool.take());
    scanner.packer.flush_all()?;
    let summary = scanner.packer.summary;
    out.flush()?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use neotape_core::plan::{HardlinkBudgetPolicy, PlanReader};
    use std::fs;
    use std::io::Cursor;
    use tempfile::TempDir;

    struct SilentReporter;
    impl PlanReporter for SilentReporter {
        fn warn(&mut self, _msg: &str) {}
        fn slice_emitted(&mut self, _slice: u64, _count: usize, _bytes: u64) {}
        fn entry_emitted(&mut self, _entry: &ScannedEntry) {}
    }

    #[test]
    fn generates_1based_multi_slice_plan_with_intra_slice_hardlinks_and_hashes() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("tree");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.bin"), vec![0x11u8; 4096]).unwrap();
        fs::hard_link(src.join("a.bin"), src.join("a_link.bin")).unwrap();
        fs::write(src.join("b.bin"), vec![0x22u8; 4096]).unwrap();
        std::os::unix::fs::symlink("a.bin", src.join("sym")).unwrap();

        let cfg = PlannerConfig {
            archive_name: Some("plan-unit".to_owned()),
            created_utc: Some(1_700_000_000),
            chdir: Some(dir.path().as_os_str().as_encoded_bytes().to_vec()),
            sources: vec![OsString::from("tree")],
            slice_size: 4096,
            metadata_buffer_size: 1024 * 1024,
            one_file_system: false,
            hash_files: true,
            io_threads: 3,
            verbose: 0,
            progress: None,
        };
        let mut plan_bytes = Vec::new();
        let mut reporter = SilentReporter;
        let summary = generate_plan(&cfg, dir.path(), &mut plan_bytes, &mut reporter).unwrap();
        assert!(summary.slice_sizes.len() >= 2);

        let mut reader = PlanReader::open(
            Cursor::new(&plan_bytes),
            1024 * 1024,
            HardlinkBudgetPolicy::Reject,
        )
        .unwrap();
        assert_eq!(reader.header().archive_name.as_deref(), Some("plan-unit"));
        assert_eq!(reader.header().created_utc, Some(1_700_000_000));

        let mut saw_hardlink = false;
        let mut saw_hash = false;
        let mut first_slice = None;
        while let Some(e) = reader.next_entry().unwrap() {
            if first_slice.is_none() {
                first_slice = Some(e.slice);
            }
            if e.kind == PlanKind::Hardlink {
                saw_hardlink = true;
                assert_eq!(e.link_target.as_deref(), Some(b"tree/a.bin".as_slice()));
                assert_eq!(e.size, 0);
            }
            if e.path == b"tree/a.bin" {
                saw_hash = !e.blake3_hex.is_empty();
                assert_eq!(e.nlink, Some(2));
            }
        }
        assert_eq!(first_slice, Some(1));
        assert!(saw_hardlink);
        assert!(saw_hash);
    }

    #[test]
    fn wide_directory_tree_exceeding_frontier_cap_does_not_overflow_small_stack() {
        // B5: create 4,300 sibling directories (> DIRECTORY_FRONTIER_CAPACITY = 4096)
        // and run generate_plan inside a 512 KiB stack thread to prove O(1) call-stack usage.
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("wide");
        fs::create_dir(&root).unwrap();
        for i in 0..4_300u32 {
            fs::create_dir(root.join(format!("d{i:04}"))).unwrap();
        }

        let base = dir.path().to_path_buf();
        let handle = std::thread::Builder::new()
            .name("b5-small-stack".to_owned())
            .stack_size(512 * 1024)
            .spawn(move || {
                let cfg = PlannerConfig {
                    chdir: Some(base.as_os_str().as_encoded_bytes().to_vec()),
                    sources: vec![OsString::from("wide")],
                    io_threads: 1,
                    ..PlannerConfig::default()
                };
                let mut out = Vec::new();
                let mut rep = SilentReporter;
                generate_plan(&cfg, &base, &mut out, &mut rep).unwrap()
            })
            .unwrap();
        let summary = handle.join().unwrap();
        // Root + 4,300 child directories = 4,301 entries.
        assert_eq!(summary.total_entries, 4_301);
    }
}
