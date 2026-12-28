//! Safe POSIX PAX filesystem extractor anchored at a target root directory fd.
//!
//! All path traversal uses `openat(..., O_NOFOLLOW | O_DIRECTORY)` via [`crate::extract_sys`],
//! guaranteeing extraction never escapes the target directory or writes through symlinks.
//! Directory modes (including `0555` / `0000`) and nanosecond `mtime` values are finalized
//! bottom-up in post-order at [`PaxExtractor::finish`] (and unconditionally on drop).

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use neotape_core::common::{escape_bytes_for_diagnostic, write_diagnostic};
use neotape_core::plan::{PlanKind, PlanTimestamp};
use thiserror::Error;

use crate::extract_sys::{
    current_euid, fchmod_fd, fchmodat_nofollow, fchown_fd, fchownat_nofollow, fstat_fd,
    fstatat_nofollow, futimens_fd, linkat_entry, list_dir_fd_names, lookup_gid_by_name,
    lookup_uid_by_name, mkdirat_dir, mkfifoat_entry, mknodat_device, open_dir_nofollow,
    open_new_file_excl, open_root_dir, readlinkat_entry, symlinkat_entry, unlinkat_entry,
    utimensat_nofollow,
};
use crate::pax_codec::PaxEntryMeta;
use crate::pax_decode::{PaxDecodeError, PaxDecodeSink, PaxStreamDecoder, SalvageGapOutcome};
use crate::sparse::is_all_zero_bytes;

/// Maximum simultaneously open directory fds inside [`remove_dir_tree_nofollow`] so deeply
/// nested directory trees never hit `EMFILE` even under tight `RLIMIT_NOFILE`.
const MAX_OPEN_REMOVE_FDS: usize = 64;

/// Policy controlling whether extracted entries restore archived `uid`/`gid` ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OwnerRestorePolicy {
    /// Restore ownership when running as root (`euid == 0`); skip when unprivileged.
    #[default]
    Auto,
    /// Always attempt to restore ownership (even when unprivileged).
    Always,
    /// Never restore ownership (even when running as root).
    Never,
}

/// Policy controlling device node (`c`/`b`) extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DevicePolicy {
    /// Skip `c`/`b` device nodes with a warning (default).
    #[default]
    SkipWithWarning,
    /// Create `c`/`b` device nodes via `mknodat`.
    Allow,
}

/// Policy controlling symbolic link target validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SymlinkPolicy {
    /// Allow arbitrary symlink targets; traversal still strictly enforces `O_NOFOLLOW`.
    #[default]
    AllowAll,
    /// Reject symlinks whose target is absolute, has `..` after a normal segment, or escapes
    /// above the extraction root (also re-checked on hardlinks targeting symlinks).
    RejectUnsafe,
}

/// Policy controlling existing target paths during extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverwritePolicy {
    /// Safely replace existing files/symlinks/directories without following symlinks (default).
    #[default]
    Overwrite,
    /// Skip entries whose target path already exists.
    KeepOld,
}

/// Extraction stream recovery mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExtractMode {
    /// Normal verified archive: any PAX decode corruption is fatal.
    #[default]
    Normal,
    /// Best-effort salvage: resync forward on 512-byte blocks after damaged frames/headers.
    Salvage,
}

/// Policy controlling zero-run sparse hole punching on dense regular files during extraction.
/// (`GNU.sparse` 1.0 entries are always extracted sparsely regardless of this policy.)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SparseExtractPolicy {
    /// Only punch holes for `GNU.sparse` 1.0 entries; write dense regular files straight through.
    #[default]
    SparseEntriesOnly,
    /// Also detect zero-filled runs in dense regular files and punch sparse holes (`-S/--sparse`).
    PunchZeroRuns,
}

/// Configuration for [`PaxExtractor`].
#[derive(Debug, Clone)]
pub struct ExtractOptions {
    pub mode: ExtractMode,
    pub owner_policy: OwnerRestorePolicy,
    pub device_policy: DevicePolicy,
    pub symlink_policy: SymlinkPolicy,
    pub overwrite_policy: OverwritePolicy,
    pub sparse_extract: SparseExtractPolicy,
    pub numeric_owner: bool,
    /// When `false` (default), mode bits are masked to `0o1777` (preserving sticky bit while
    /// stripping `setuid`/`setgid`). When `true`, `0o7777` is restored.
    pub preserve_special_bits: bool,
    /// When `true`, refuse to open a non-empty extraction target directory.
    pub require_empty: bool,
    pub verbose: u8,
    pub log_label: String,
    pub progress_bytes: Option<Arc<AtomicU64>>,
    pub progress_entries: Option<Arc<AtomicU64>>,
}

impl Default for ExtractOptions {
    fn default() -> Self {
        Self {
            mode: ExtractMode::Normal,
            owner_policy: OwnerRestorePolicy::Auto,
            device_policy: DevicePolicy::SkipWithWarning,
            symlink_policy: SymlinkPolicy::AllowAll,
            overwrite_policy: OverwritePolicy::Overwrite,
            sparse_extract: SparseExtractPolicy::SparseEntriesOnly,
            numeric_owner: false,
            preserve_special_bits: false,
            require_empty: false,
            verbose: 0,
            log_label: "neotape-pax".to_owned(),
            progress_bytes: None,
            progress_entries: None,
        }
    }
}

/// Summary returned by [`PaxExtractor::finish`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtractSummary {
    pub entries_extracted: u64,
    pub bytes_written: u64,
    pub warnings: u64,
    pub skipped_entries: u64,
    pub errors: u64,
    pub saw_eoa: bool,
}

/// Errors returned by [`PaxExtractor`].
#[derive(Debug, Error)]
pub enum ExtractError {
    #[error("PAX decode error: {0}")]
    Decode(#[from] PaxDecodeError),
    #[error("unsafe archive path '{path}': {reason}")]
    UnsafePath { path: String, reason: &'static str },
    #[error("extraction target directory is not empty: {0}")]
    TargetNotEmpty(String),
    #[error("{op} '{path}': {source}")]
    Fs {
        op: &'static str,
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("extraction error: {0}")]
    Other(String),
}

/// Normalize and validate an archive pathname into safe single-segment `CString` components.
///
/// Rejects empty paths, NUL bytes, leading `/` (absolute paths), and any `..` segment.
/// Returns an empty `Vec` for `"."` (valid only for directory entries representing the root).
pub fn validate_relative_components(raw: &[u8]) -> Result<Vec<CString>, ExtractError> {
    let disp = || escape_bytes_for_diagnostic(raw);
    if raw.is_empty() {
        return Err(ExtractError::UnsafePath {
            path: disp(),
            reason: "empty path",
        });
    }
    if raw.contains(&0) {
        return Err(ExtractError::UnsafePath {
            path: disp(),
            reason: "path contains NUL byte",
        });
    }
    if raw[0] == b'/' {
        return Err(ExtractError::UnsafePath {
            path: disp(),
            reason: "absolute path is not allowed",
        });
    }
    let mut parts = Vec::new();
    for seg in raw.split(|&b| b == b'/') {
        if seg.is_empty() || seg == b"." {
            continue;
        }
        if seg == b".." {
            return Err(ExtractError::UnsafePath {
                path: disp(),
                reason: "parent directory traversal '..' is not allowed",
            });
        }
        let c = CString::new(seg).map_err(|_| ExtractError::UnsafePath {
            path: disp(),
            reason: "path segment contains NUL byte",
        })?;
        parts.push(c);
    }
    Ok(parts)
}

/// Check whether a symlink at `symlink_components` pointing to `target` stays strictly
/// within the extraction root even in the presence of other symlinks.
///
/// Rejects empty/NUL/absolute targets, any `..` appearing after a non-`..` segment (which
/// could bounce through a symlink like `s -> .` in `s/..`), and more leading `..` segments
/// than `symlink_components` parent depth.
#[must_use]
pub fn is_symlink_target_within_root(symlink_components: &[CString], target: &[u8]) -> bool {
    if target.is_empty() || target[0] == b'/' || target.contains(&0) {
        return false;
    }
    let mut depth = symlink_components.len().saturating_sub(1);
    let mut seen_normal = false;
    for seg in target.split(|&b| b == b'/') {
        if seg.is_empty() || seg == b"." {
            continue;
        }
        if seg == b".." {
            if seen_normal || depth == 0 {
                return false;
            }
            depth -= 1;
        } else {
            seen_normal = true;
        }
    }
    true
}

/// Compact NUL-separated key encoding for `deferred_dirs` (one allocation per directory).
fn encode_dir_key(parts: &[CString]) -> Vec<u8> {
    if parts.is_empty() {
        return Vec::new();
    }
    let cap: usize = parts.iter().map(|c| c.as_bytes().len() + 1).sum();
    let mut out = Vec::with_capacity(cap.saturating_sub(1));
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            out.push(0);
        }
        out.extend_from_slice(part.as_bytes());
    }
    out
}

fn dir_key_depth(key: &[u8]) -> usize {
    if key.is_empty() {
        0
    } else {
        key.split(|&b| b == 0).count()
    }
}

fn dir_key_has_prefix(key: &[u8], prefix: &[u8]) -> bool {
    if prefix.is_empty() {
        return true;
    }
    key == prefix || (key.len() > prefix.len() && key[..prefix.len()] == *prefix && key[prefix.len()] == 0)
}

fn decode_dir_key(key: &[u8]) -> Vec<CString> {
    if key.is_empty() {
        return Vec::new();
    }
    key.split(|&b| b == 0)
        .map(|seg| CString::new(seg).expect("encoded segments contain no interior NUL"))
        .collect()
}

fn is_fatal_io_error(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::ENOSPC | libc::EDQUOT | libc::EIO | libc::EROFS)
    )
}

#[derive(Debug, Clone)]
struct DeferredDirMeta {
    mode: u32,
    mtime: Option<PlanTimestamp>,
    uid: Option<u32>,
    gid: Option<u32>,
    explicit: bool,
}

enum ActiveFile {
    Writing {
        file: File,
        meta: PaxEntryMeta,
        path_disp: String,
        is_sparse_entry: bool,
        pending_hole: u64,
    },
    Skipping,
}

impl fmt::Debug for ActiveFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Writing { path_disp, .. } => f
                .debug_struct("Writing")
                .field("path", path_disp)
                .finish_non_exhaustive(),
            Self::Skipping => f.write_str("Skipping"),
        }
    }
}

struct ExtractSink {
    root_fd: OwnedFd,
    root_existed: bool,
    opts: ExtractOptions,
    restore_owner: bool,
    mode_mask: u32,
    active_file: Option<ActiveFile>,
    deferred_dirs: HashMap<Vec<u8>, DeferredDirMeta>,
    uid_cache: HashMap<Vec<u8>, Option<u32>>,
    gid_cache: HashMap<Vec<u8>, Option<u32>>,
    summary: ExtractSummary,
}

impl fmt::Debug for ExtractSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtractSink")
            .field("restore_owner", &self.restore_owner)
            .field("mode_mask", &self.mode_mask)
            .field("deferred_dirs", &self.deferred_dirs.len())
            .field("summary", &self.summary)
            .finish_non_exhaustive()
    }
}

impl ExtractSink {
    fn new(root_fd: OwnedFd, root_existed: bool, opts: ExtractOptions) -> Self {
        let restore_owner = match opts.owner_policy {
            OwnerRestorePolicy::Auto => current_euid() == 0,
            OwnerRestorePolicy::Always => true,
            OwnerRestorePolicy::Never => false,
        };
        let mode_mask = if opts.preserve_special_bits {
            0o7777
        } else {
            0o1777
        };
        Self {
            root_fd,
            root_existed,
            opts,
            restore_owner,
            mode_mask,
            active_file: None,
            deferred_dirs: HashMap::new(),
            uid_cache: HashMap::new(),
            gid_cache: HashMap::new(),
            summary: ExtractSummary::default(),
        }
    }

    /// Reject an unsafe/invalid archive entry in normal mode, or skip it with a warning in
    /// `--salvage` mode so resynced inner tar fragments never abort recovery.
    fn reject_or_skip_unsafe_entry(
        &mut self,
        is_regular: bool,
        reason: String,
    ) -> Result<(), String> {
        if self.opts.mode == ExtractMode::Salvage {
            self.warn(&format!("salvage skipped unsafe/invalid entry: {reason}"));
            self.summary.skipped_entries += 1;
            if is_regular {
                self.active_file = Some(ActiveFile::Skipping);
            }
            Ok(())
        } else {
            Err(reason)
        }
    }

    fn warn(&mut self, msg: &str) {
        self.summary.warnings += 1;
        write_diagnostic(&format!("{}: warning: {msg}", self.opts.log_label));
    }

    /// Record a per-entry non-fatal OS error and keep extracting remaining entries.
    fn record_entry_error(&mut self, msg: &str) {
        self.summary.errors += 1;
        write_diagnostic(&format!("{}: error: {msg}", self.opts.log_label));
    }

    /// Classify an OS error: fatal storage/mount faults abort immediately; per-entry OS errors
    /// log and allow continuing (returning `Ok(false)` to signal entry failure).
    fn handle_os_err(&mut self, context: &str, err: &io::Error) -> Result<(), String> {
        let msg = format!("{context}: {err}");
        if is_fatal_io_error(err) {
            Err(msg)
        } else {
            self.record_entry_error(&msg);
            Ok(())
        }
    }

    fn log_extracted(&self, meta: &PaxEntryMeta, path_disp: &str) {
        if self.opts.verbose >= 2 {
            write_diagnostic(&format!(
                "{}: extract: kind={} mode={:04o} size={} {path_disp}",
                self.opts.log_label,
                char::from(meta.kind.as_byte()),
                u32::from(meta.mode) & self.mode_mask,
                meta.size,
            ));
        } else if self.opts.verbose == 1 {
            write_diagnostic(&format!("{}: {path_disp}", self.opts.log_label));
        }
    }

    fn bump_entry_count(&mut self) {
        self.summary.entries_extracted += 1;
        if let Some(ref c) = self.opts.progress_entries {
            c.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn resolve_owner(&mut self, meta: &PaxEntryMeta) -> (Option<u32>, Option<u32>) {
        if !self.restore_owner {
            return (None, None);
        }
        if self.opts.numeric_owner {
            return (meta.uid, meta.gid);
        }
        let uid = if meta.uname.is_empty() {
            meta.uid
        } else {
            let cached = *self
                .uid_cache
                .entry(meta.uname.clone())
                .or_insert_with(|| lookup_uid_by_name(&meta.uname));
            cached.or(meta.uid)
        };
        let gid = if meta.gname.is_empty() {
            meta.gid
        } else {
            let cached = *self
                .gid_cache
                .entry(meta.gname.clone())
                .or_insert_with(|| lookup_gid_by_name(&meta.gname));
            cached.or(meta.gid)
        };
        (uid, gid)
    }

    fn record_lifted_dir(&mut self, key: Vec<u8>, st: &libc::stat) {
        let orig_mtime = PlanTimestamp {
            sec: st.st_mtime,
            nsec: u32::try_from(st.st_mtime_nsec).unwrap_or(0),
        };
        self.deferred_dirs.entry(key).or_insert(DeferredDirMeta {
            mode: st.st_mode & 0o7777,
            mtime: Some(orig_mtime),
            uid: None,
            gid: None,
            explicit: false,
        });
    }

    fn ensure_dir_writable(&mut self, fd: RawFd, key: &[CString]) -> Result<(), String> {
        let st = fstat_fd(fd).map_err(|e| format!("fstat directory: {e}"))?;
        let cur_mode = st.st_mode & 0o7777;
        if cur_mode & 0o700 != 0o700 {
            match fchmod_fd(fd, cur_mode | 0o700) {
                Ok(()) => self.record_lifted_dir(encode_dir_key(key), &st),
                Err(e) if e.raw_os_error() == Some(libc::EPERM) => {}
                Err(e) if is_fatal_io_error(&e) => {
                    return Err(format!("chmod directory writable: {e}"));
                }
                Err(_) => {}
            }
        }
        Ok(())
    }

    /// Try opening a child directory via `O_NOFOLLOW`, temporarily lifting restrictive owner
    /// permissions (such as pre-existing `0311` or `0000` directories) on `EACCES`.
    fn open_dir_nofollow_lifting_perms(
        &mut self,
        parent_raw: RawFd,
        seg: &CStr,
        prefix: &[CString],
    ) -> io::Result<OwnedFd> {
        match open_dir_nofollow(parent_raw, seg) {
            Ok(fd) => Ok(fd),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                if let Ok(st) = fstatat_nofollow(parent_raw, seg)
                    && (st.st_mode & libc::S_IFMT) == libc::S_IFDIR
                    && (st.st_mode & 0o700) != 0o700
                    && fchmodat_nofollow(parent_raw, seg, (st.st_mode & 0o7777) | 0o700).is_ok()
                {
                    self.record_lifted_dir(encode_dir_key(prefix), &st);
                    return open_dir_nofollow(parent_raw, seg);
                }
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    /// Walk `parents` from `root_fd` using `O_NOFOLLOW`, creating missing directories and
    /// ensuring each directory is owner-writable for child creation.
    ///
    /// Returns `Ok(None)` when the entry should be skipped (either `KeepOld` hit a non-dir or
    /// a non-fatal per-entry OS error was already recorded).
    fn ensure_parent_dirs(&mut self, parents: &[CString]) -> Result<Option<OwnedFd>, String> {
        let mut cur_fd: Option<OwnedFd> = None;
        let mut prefix: Vec<CString> = Vec::with_capacity(parents.len());

        if !parents.is_empty() {
            self.ensure_dir_writable(self.root_fd.as_raw_fd(), &[])?;
        }

        for seg in parents {
            let parent_raw = cur_fd.as_ref().map_or(self.root_fd.as_raw_fd(), AsRawFd::as_raw_fd);
            prefix.push(seg.clone());
            let next_fd = match self.open_dir_nofollow_lifting_perms(parent_raw, seg, &prefix) {
                Ok(fd) => fd,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    if let Err(err) = mkdirat_dir(parent_raw, seg, 0o755) {
                        self.handle_os_err(&format!("mkdir '{}'", format_components(&prefix)), &err)?;
                        return Ok(None);
                    }
                    match open_dir_nofollow(parent_raw, seg) {
                        Ok(fd) => fd,
                        Err(err) => {
                            self.handle_os_err(
                                &format!("open dir '{}'", format_components(&prefix)),
                                &err,
                            )?;
                            return Ok(None);
                        }
                    }
                }
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP)) => {
                    if self.opts.overwrite_policy == OverwritePolicy::KeepOld {
                        return Ok(None);
                    }
                    if let Err(err) = unlinkat_entry(parent_raw, seg, false) {
                        self.handle_os_err(
                            &format!("replace non-directory '{}'", format_components(&prefix)),
                            &err,
                        )?;
                        return Ok(None);
                    }
                    if let Err(err) = mkdirat_dir(parent_raw, seg, 0o755) {
                        self.handle_os_err(&format!("mkdir '{}'", format_components(&prefix)), &err)?;
                        return Ok(None);
                    }
                    match open_dir_nofollow(parent_raw, seg) {
                        Ok(fd) => fd,
                        Err(err) => {
                            self.handle_os_err(
                                &format!("open dir '{}'", format_components(&prefix)),
                                &err,
                            )?;
                            return Ok(None);
                        }
                    }
                }
                Err(e) => {
                    self.handle_os_err(&format!("open dir '{}'", format_components(&prefix)), &e)?;
                    return Ok(None);
                }
            };
            self.ensure_dir_writable(next_fd.as_raw_fd(), &prefix)?;
            cur_fd = Some(next_fd);
        }
        Ok(Some(match cur_fd {
            Some(fd) => fd,
            None => open_dir_nofollow(self.root_fd.as_raw_fd(), c".")
                .map_err(|e| format!("open extraction root: {e}"))?,
        }))
    }

    /// Open an existing parent directory path strictly via `O_NOFOLLOW` without creating dirs.
    fn open_existing_dir(&self, parents: &[CString]) -> io::Result<OwnedFd> {
        let mut cur_fd = open_dir_nofollow(self.root_fd.as_raw_fd(), c".")?;
        for seg in parents {
            cur_fd = open_dir_nofollow(cur_fd.as_raw_fd(), seg)?;
        }
        Ok(cur_fd)
    }

    fn purge_deferred_under(&mut self, prefix: &[CString]) {
        let encoded = encode_dir_key(prefix);
        self.deferred_dirs
            .retain(|k, _| !dir_key_has_prefix(k, &encoded));
    }

    /// Safely remove an existing non-directory or directory tree at `(parent_fd, leaf)`
    /// without ever following symlinks or crossing mount points (`EXDEV`).
    ///
    /// Returns `Ok(true)` if the entry should be skipped (`KeepOld` or non-fatal OS error).
    fn remove_existing_if_present(
        &mut self,
        parent_fd: RawFd,
        leaf: &CStr,
        full_components: &[CString],
    ) -> Result<bool, String> {
        let st = match fstatat_nofollow(parent_fd, leaf) {
            Ok(st) => st,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                self.handle_os_err(&format!("stat '{}'", format_components(full_components)), &e)?;
                return Ok(true);
            }
        };
        if self.opts.overwrite_policy == OverwritePolicy::KeepOld {
            self.summary.skipped_entries += 1;
            return Ok(true);
        }
        if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
            if let Err(e) = remove_dir_tree_nofollow(parent_fd, leaf) {
                self.handle_os_err(
                    &format!("remove dir '{}'", format_components(full_components)),
                    &e,
                )?;
                return Ok(true);
            }
            self.purge_deferred_under(full_components);
        } else if let Err(e) = unlinkat_entry(parent_fd, leaf, false) {
            self.handle_os_err(
                &format!("unlink '{}'", format_components(full_components)),
                &e,
            )?;
            return Ok(true);
        }
        Ok(false)
    }

    fn handle_directory(
        &mut self,
        meta: &PaxEntryMeta,
        components: &[CString],
        path_disp: &str,
    ) -> Result<(), String> {
        let (uid, gid) = self.resolve_owner(meta);
        let target_mode = u32::from(meta.mode) & self.mode_mask;

        if components.is_empty() {
            // Preserve pre-existing root permissions under --keep-old-files.
            if self.opts.overwrite_policy == OverwritePolicy::KeepOld && self.root_existed {
                self.summary.skipped_entries += 1;
                return Ok(());
            }
            self.ensure_dir_writable(self.root_fd.as_raw_fd(), &[])?;
            self.deferred_dirs.insert(
                Vec::new(),
                DeferredDirMeta {
                    mode: target_mode,
                    mtime: meta.mtime,
                    uid,
                    gid,
                    explicit: true,
                },
            );
            self.log_extracted(meta, path_disp);
            self.bump_entry_count();
            return Ok(());
        }

        let (leaf, parents) = components.split_last().expect("non-empty");
        let Some(parent_fd) = self.ensure_parent_dirs(parents)? else {
            if self.opts.overwrite_policy == OverwritePolicy::KeepOld {
                self.summary.skipped_entries += 1;
            }
            return Ok(());
        };
        if parents.is_empty() {
            self.ensure_dir_writable(self.root_fd.as_raw_fd(), &[])?;
        }

        match fstatat_nofollow(parent_fd.as_raw_fd(), leaf) {
            Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR => {
                if self.opts.overwrite_policy == OverwritePolicy::KeepOld {
                    self.summary.skipped_entries += 1;
                    return Ok(());
                }
                match self.open_dir_nofollow_lifting_perms(parent_fd.as_raw_fd(), leaf, components)
                {
                    Ok(dir_fd) => self.ensure_dir_writable(dir_fd.as_raw_fd(), components)?,
                    Err(e) => {
                        self.handle_os_err(&format!("open dir '{path_disp}'"), &e)?;
                        return Ok(());
                    }
                }
            }
            Ok(_) => {
                if self.opts.overwrite_policy == OverwritePolicy::KeepOld {
                    self.summary.skipped_entries += 1;
                    return Ok(());
                }
                if let Err(e) = unlinkat_entry(parent_fd.as_raw_fd(), leaf, false) {
                    self.handle_os_err(&format!("unlink '{path_disp}'"), &e)?;
                    return Ok(());
                }
                if let Err(e) = mkdirat_dir(parent_fd.as_raw_fd(), leaf, 0o700) {
                    self.handle_os_err(&format!("mkdir '{path_disp}'"), &e)?;
                    return Ok(());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if let Err(err) = mkdirat_dir(parent_fd.as_raw_fd(), leaf, 0o700) {
                    self.handle_os_err(&format!("mkdir '{path_disp}'"), &err)?;
                    return Ok(());
                }
            }
            Err(e) => {
                self.handle_os_err(&format!("stat '{path_disp}'"), &e)?;
                return Ok(());
            }
        }

        self.deferred_dirs.insert(
            encode_dir_key(components),
            DeferredDirMeta {
                mode: target_mode,
                mtime: meta.mtime,
                uid,
                gid,
                explicit: true,
            },
        );
        self.log_extracted(meta, path_disp);
        self.bump_entry_count();
        Ok(())
    }

    fn handle_regular_begin(
        &mut self,
        meta: PaxEntryMeta,
        components: &[CString],
        path_disp: String,
    ) -> Result<(), String> {
        let Some((leaf, parents)) = components.split_last() else {
            return self.reject_or_skip_unsafe_entry(
                true,
                format!("cannot extract regular file onto root '{path_disp}'"),
            );
        };
        let Some(parent_fd) = self.ensure_parent_dirs(parents)? else {
            if self.opts.overwrite_policy == OverwritePolicy::KeepOld {
                self.summary.skipped_entries += 1;
            }
            self.active_file = Some(ActiveFile::Skipping);
            return Ok(());
        };
        if parents.is_empty() {
            self.ensure_dir_writable(self.root_fd.as_raw_fd(), &[])?;
        }
        if self.remove_existing_if_present(parent_fd.as_raw_fd(), leaf, components)? {
            self.active_file = Some(ActiveFile::Skipping);
            return Ok(());
        }
        // Create as 0600 so restricted files are never briefly exposed under a looser umask
        // and read-only files (0444) remain writable until `end_file` applies final mode.
        let file = match open_new_file_excl(parent_fd.as_raw_fd(), leaf, 0o600) {
            Ok(f) => f,
            Err(e) => {
                self.handle_os_err(&format!("create '{path_disp}'"), &e)?;
                self.active_file = Some(ActiveFile::Skipping);
                return Ok(());
            }
        };
        self.active_file = Some(ActiveFile::Writing {
            file,
            meta,
            path_disp,
            is_sparse_entry: false,
            pending_hole: 0,
        });
        Ok(())
    }

    fn handle_symlink(
        &mut self,
        meta: &PaxEntryMeta,
        components: &[CString],
        path_disp: &str,
    ) -> Result<(), String> {
        let Some((leaf, parents)) = components.split_last() else {
            return self.reject_or_skip_unsafe_entry(
                false,
                format!("cannot extract symlink onto root '{path_disp}'"),
            );
        };
        let Some(target) = meta.link_target.as_deref() else {
            return self.reject_or_skip_unsafe_entry(
                false,
                format!("symlink '{path_disp}' missing target"),
            );
        };
        if self.opts.symlink_policy == SymlinkPolicy::RejectUnsafe
            && !is_symlink_target_within_root(components, target)
        {
            return self.reject_or_skip_unsafe_entry(
                false,
                format!(
                    "unsafe symlink '{path_disp}' -> '{}': target escapes extraction root",
                    escape_bytes_for_diagnostic(target)
                ),
            );
        }
        let Ok(ctarget) = CString::new(target) else {
            return self.reject_or_skip_unsafe_entry(
                false,
                format!("symlink '{path_disp}' target contains NUL byte"),
            );
        };

        let Some(parent_fd) = self.ensure_parent_dirs(parents)? else {
            if self.opts.overwrite_policy == OverwritePolicy::KeepOld {
                self.summary.skipped_entries += 1;
            }
            return Ok(());
        };
        if parents.is_empty() {
            self.ensure_dir_writable(self.root_fd.as_raw_fd(), &[])?;
        }
        if self.remove_existing_if_present(parent_fd.as_raw_fd(), leaf, components)? {
            return Ok(());
        }
        if let Err(e) = symlinkat_entry(&ctarget, parent_fd.as_raw_fd(), leaf) {
            self.handle_os_err(&format!("symlink '{path_disp}'"), &e)?;
            return Ok(());
        }

        let (uid, gid) = self.resolve_owner(meta);
        if let Err(e) = fchownat_nofollow(parent_fd.as_raw_fd(), leaf, uid, gid) {
            self.handle_os_err(&format!("lchown '{path_disp}'"), &e)?;
        }
        if let Some(mtime) = meta.mtime
            && let Err(e) = utimensat_nofollow(parent_fd.as_raw_fd(), leaf, mtime)
        {
            self.handle_os_err(&format!("lutimens '{path_disp}'"), &e)?;
        }
        self.log_extracted(meta, path_disp);
        self.bump_entry_count();
        Ok(())
    }

    /// Returns `true` when `--keep-old-files` should skip creating `(parents, leaf)` because the
    /// destination leaf already exists or one of its own parent directories is blocked by a
    /// non-directory or symlink.
    fn should_skip_keep_old_dest(&self, parents: &[CString], leaf: &CStr) -> bool {
        if self.opts.overwrite_policy != OverwritePolicy::KeepOld {
            return false;
        }
        let mut cur_fd: Option<OwnedFd> = None;
        for seg in parents {
            let parent_raw = cur_fd
                .as_ref()
                .map_or(self.root_fd.as_raw_fd(), AsRawFd::as_raw_fd);
            match open_dir_nofollow(parent_raw, seg) {
                Ok(fd) => cur_fd = Some(fd),
                Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
                    return true;
                }
                Err(_) => return false,
            }
        }
        let parent_raw = cur_fd
            .as_ref()
            .map_or(self.root_fd.as_raw_fd(), AsRawFd::as_raw_fd);
        fstatat_nofollow(parent_raw, leaf).is_ok()
    }

    fn open_and_validate_hardlink_target(
        &mut self,
        components: &[CString],
        path_disp: &str,
        raw_target: &[u8],
        target_parts: &[CString],
    ) -> Result<Option<OwnedFd>, String> {
        let (target_leaf, target_parents) = target_parts.split_last().expect("validated non-empty");
        let target_disp = escape_bytes_for_diagnostic(raw_target);
        let target_dir_fd = match self.open_existing_dir(target_parents) {
            Ok(fd) => fd,
            Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
                self.record_entry_error(&format!(
                    "unsafe hardlink target '{target_disp}' for '{path_disp}': {e}"
                ));
                return Ok(None);
            }
            Err(e) => {
                self.handle_os_err(
                    &format!("hardlink target dir '{target_disp}' for '{path_disp}'"),
                    &e,
                )?;
                return Ok(None);
            }
        };
        let target_st = match fstatat_nofollow(target_dir_fd.as_raw_fd(), target_leaf) {
            Ok(st) => st,
            Err(e) => {
                self.handle_os_err(
                    &format!("hardlink target '{target_disp}' for '{path_disp}'"),
                    &e,
                )?;
                return Ok(None);
            }
        };
        if (target_st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
            self.reject_or_skip_unsafe_entry(
                false,
                format!("hardlink '{path_disp}' cannot target directory '{target_disp}'"),
            )?;
            return Ok(None);
        }
        // Re-check symlink target safety from the new hardlink's depth when targeting a symlink.
        if self.opts.symlink_policy == SymlinkPolicy::RejectUnsafe
            && (target_st.st_mode & libc::S_IFMT) == libc::S_IFLNK
        {
            let link_bytes = match readlinkat_entry(target_dir_fd.as_raw_fd(), target_leaf) {
                Ok(b) => b,
                Err(e) => {
                    self.handle_os_err(&format!("readlink '{target_disp}'"), &e)?;
                    return Ok(None);
                }
            };
            if !is_symlink_target_within_root(components, &link_bytes) {
                self.reject_or_skip_unsafe_entry(
                    false,
                    format!(
                        "unsafe hardlink '{path_disp}' to symlink '{target_disp}': target '{}' escapes extraction root from new location",
                        escape_bytes_for_diagnostic(&link_bytes)
                    ),
                )?;
                return Ok(None);
            }
        }
        Ok(Some(target_dir_fd))
    }

    fn handle_hardlink(
        &mut self,
        meta: &PaxEntryMeta,
        components: &[CString],
        path_disp: &str,
    ) -> Result<(), String> {
        let Some((leaf, parents)) = components.split_last() else {
            return self.reject_or_skip_unsafe_entry(
                false,
                format!("cannot extract hardlink onto root '{path_disp}'"),
            );
        };
        let Some(raw_target) = meta.link_target.as_deref() else {
            return self.reject_or_skip_unsafe_entry(
                false,
                format!("hardlink '{path_disp}' missing target"),
            );
        };
        // Validate archive target path syntax before --keep-old-files skip so absolute or `..`
        // targets are still rejected even if the destination already exists.
        let target_parts = match validate_relative_components(raw_target) {
            Ok(p) => p,
            Err(e) => return self.reject_or_skip_unsafe_entry(false, e.to_string()),
        };
        if target_parts.is_empty() {
            return self.reject_or_skip_unsafe_entry(
                false,
                format!("hardlink '{path_disp}' target cannot be root directory"),
            );
        }
        // Under --keep-old-files, skip only when the hardlink's own destination path already
        // exists or its own parent directory is blocked; if the destination can be created and
        // only the link target is unreachable/blocked, report a per-entry error.
        if self.should_skip_keep_old_dest(parents, leaf) {
            self.summary.skipped_entries += 1;
            return Ok(());
        }
        let Some(target_dir_fd) =
            self.open_and_validate_hardlink_target(components, path_disp, raw_target, &target_parts)?
        else {
            return Ok(());
        };
        let target_leaf = target_parts.last().expect("validated non-empty");

        // Hardlink pointing to itself preserves the existing file (matching GNU tar).
        if target_parts == components {
            self.log_extracted(meta, path_disp);
            self.bump_entry_count();
            return Ok(());
        }

        let Some(dest_dir_fd) = self.ensure_parent_dirs(parents)? else {
            if self.opts.overwrite_policy == OverwritePolicy::KeepOld {
                self.summary.skipped_entries += 1;
            }
            return Ok(());
        };
        if parents.is_empty() {
            self.ensure_dir_writable(self.root_fd.as_raw_fd(), &[])?;
        }
        if self.remove_existing_if_present(dest_dir_fd.as_raw_fd(), leaf, components)? {
            return Ok(());
        }
        if let Err(e) = linkat_entry(
            target_dir_fd.as_raw_fd(),
            target_leaf,
            dest_dir_fd.as_raw_fd(),
            leaf,
        ) {
            self.handle_os_err(&format!("hardlink '{path_disp}'"), &e)?;
            return Ok(());
        }
        self.log_extracted(meta, path_disp);
        self.bump_entry_count();
        Ok(())
    }

    fn handle_fifo_or_device(
        &mut self,
        meta: &PaxEntryMeta,
        components: &[CString],
        path_disp: &str,
    ) -> Result<(), String> {
        let is_device = matches!(meta.kind, PlanKind::CharDevice | PlanKind::BlockDevice);
        if is_device && self.opts.device_policy == DevicePolicy::SkipWithWarning {
            self.warn(&format!(
                "skipping device node '{path_disp}' (pass --allow-devices to create device nodes)"
            ));
            self.summary.skipped_entries += 1;
            return Ok(());
        }
        let Some((leaf, parents)) = components.split_last() else {
            return self.reject_or_skip_unsafe_entry(
                false,
                format!("cannot extract special file onto root '{path_disp}'"),
            );
        };
        let Some(parent_fd) = self.ensure_parent_dirs(parents)? else {
            if self.opts.overwrite_policy == OverwritePolicy::KeepOld {
                self.summary.skipped_entries += 1;
            }
            return Ok(());
        };
        if parents.is_empty() {
            self.ensure_dir_writable(self.root_fd.as_raw_fd(), &[])?;
        }
        if self.remove_existing_if_present(parent_fd.as_raw_fd(), leaf, components)? {
            return Ok(());
        }

        let mut target_mode = u32::from(meta.mode) & self.mode_mask;
        let create_res = match meta.kind {
            PlanKind::Fifo => mkfifoat_entry(parent_fd.as_raw_fd(), leaf, 0o600),
            PlanKind::CharDevice | PlanKind::BlockDevice => {
                let Some(rdev) = meta.rdev else {
                    return self.reject_or_skip_unsafe_entry(
                        false,
                        format!("device '{path_disp}' missing major/minor"),
                    );
                };
                mknodat_device(
                    parent_fd.as_raw_fd(),
                    leaf,
                    meta.kind == PlanKind::BlockDevice,
                    0o600,
                    rdev.major,
                    rdev.minor,
                )
            }
            _ => unreachable!("guarded by caller"),
        };
        if let Err(e) = create_res {
            self.handle_os_err(&format!("create special file '{path_disp}'"), &e)?;
            return Ok(());
        }

        let (uid, gid) = self.resolve_owner(meta);
        if let Err(e) = fchownat_nofollow(parent_fd.as_raw_fd(), leaf, uid, gid) {
            self.handle_os_err(&format!("chown '{path_disp}'"), &e)?;
            if (target_mode & 0o6000) != 0 {
                target_mode &= !0o6000;
                self.warn(&format!(
                    "stripped setuid/setgid bits on '{path_disp}' because chown failed"
                ));
            }
        }
        // fchmodat(..., AT_SYMLINK_NOFOLLOW) prevents any symlink-swap TOCTOU race.
        if let Err(e) = fchmodat_nofollow(parent_fd.as_raw_fd(), leaf, target_mode) {
            self.handle_os_err(&format!("chmod '{path_disp}'"), &e)?;
        }
        if let Some(mtime) = meta.mtime
            && let Err(e) = utimensat_nofollow(parent_fd.as_raw_fd(), leaf, mtime)
        {
            self.handle_os_err(&format!("utimens '{path_disp}'"), &e)?;
        }
        self.log_extracted(meta, path_disp);
        self.bump_entry_count();
        Ok(())
    }

    /// Best-effort post-order finalization of all deferred directories (deepest first).
    /// Never stops on the first directory error so every remaining directory's mode
    /// and `mtime` are still restored.
    fn finalize_deferred_dirs(&mut self, lenient_missing: bool) {
        let mut dirs: Vec<(Vec<u8>, DeferredDirMeta)> = self.deferred_dirs.drain().collect();
        dirs.sort_by(|a, b| {
            dir_key_depth(&b.0)
                .cmp(&dir_key_depth(&a.0))
                .then_with(|| b.0.cmp(&a.0))
        });

        for (key, meta) in dirs {
            let components = decode_dir_key(&key);
            let label = if components.is_empty() {
                ".".to_owned()
            } else {
                format_components(&components)
            };
            let dir_fd = if components.is_empty() {
                match open_dir_nofollow(self.root_fd.as_raw_fd(), c".") {
                    Ok(fd) => fd,
                    Err(e) => {
                        self.record_entry_error(&format!(
                            "open extraction root for finalize: {e}"
                        ));
                        continue;
                    }
                }
            } else {
                match self.open_existing_dir(&components) {
                    Ok(fd) => fd,
                    Err(_) if lenient_missing => continue,
                    Err(e) => {
                        self.record_entry_error(&format!("open dir '{label}' for finalize: {e}"));
                        continue;
                    }
                }
            };
            let mut mode = meta.mode;
            if meta.explicit
                && let Err(e) = fchown_fd(dir_fd.as_raw_fd(), meta.uid, meta.gid)
            {
                self.record_entry_error(&format!("fchown dir '{label}': {e}"));
                if (mode & 0o6000) != 0 {
                    mode &= !0o6000;
                    self.warn(&format!(
                        "stripped setuid/setgid bits on dir '{label}' because chown failed"
                    ));
                }
            }
            if let Err(e) = fchmod_fd(dir_fd.as_raw_fd(), mode) {
                self.record_entry_error(&format!("fchmod dir '{label}': {e}"));
            }
            if let Some(mtime) = meta.mtime
                && let Err(e) = futimens_fd(dir_fd.as_raw_fd(), mtime)
            {
                self.record_entry_error(&format!("futimens dir '{label}': {e}"));
            }
        }
    }
}

impl PaxDecodeSink for ExtractSink {
    fn begin_entry(&mut self, meta: PaxEntryMeta) -> Result<(), String> {
        let is_regular = meta.kind == PlanKind::Regular;
        if meta.kind != PlanKind::Directory && meta.path.ends_with(b"/") {
            return self.reject_or_skip_unsafe_entry(
                is_regular,
                ExtractError::UnsafePath {
                    path: escape_bytes_for_diagnostic(&meta.path),
                    reason: "non-directory path cannot end with '/'",
                }
                .to_string(),
            );
        }
        let components = match validate_relative_components(&meta.path) {
            Ok(c) => c,
            Err(e) => return self.reject_or_skip_unsafe_entry(is_regular, e.to_string()),
        };
        let path_disp = escape_bytes_for_diagnostic(&meta.path);
        match meta.kind {
            PlanKind::Directory => self.handle_directory(&meta, &components, &path_disp),
            PlanKind::Regular => self.handle_regular_begin(meta, &components, path_disp),
            PlanKind::Symlink => self.handle_symlink(&meta, &components, &path_disp),
            PlanKind::Hardlink => self.handle_hardlink(&meta, &components, &path_disp),
            PlanKind::Fifo | PlanKind::CharDevice | PlanKind::BlockDevice => {
                self.handle_fifo_or_device(&meta, &components, &path_disp)
            }
        }
    }

    fn write_file_data(&mut self, data: &[u8]) -> Result<(), String> {
        let Some(active) = self.active_file.as_mut() else {
            return Err("internal error: file data without active file".to_owned());
        };
        match active {
            ActiveFile::Skipping => Ok(()),
            ActiveFile::Writing {
                file,
                path_disp,
                pending_hole,
                ..
            } => {
                if self.opts.sparse_extract == SparseExtractPolicy::PunchZeroRuns {
                    write_with_sparse_hole_punching(file, pending_hole, data, path_disp)?;
                } else {
                    file.write_all(data)
                        .map_err(|e| format!("write '{path_disp}': {e}"))?;
                }
                let n = u64::try_from(data.len()).expect("usize fits in u64");
                self.summary.bytes_written = self.summary.bytes_written.saturating_add(n);
                if let Some(ref c) = self.opts.progress_bytes {
                    c.fetch_add(n, Ordering::Relaxed);
                }
                Ok(())
            }
        }
    }

    fn seek_file_to(&mut self, offset: u64) -> Result<(), String> {
        let Some(active) = self.active_file.as_mut() else {
            return Err("internal error: seek_file_to without active file".to_owned());
        };
        match active {
            ActiveFile::Skipping => Ok(()),
            ActiveFile::Writing {
                file,
                path_disp,
                pending_hole,
                ..
            } => {
                *pending_hole = 0;
                file.seek(SeekFrom::Start(offset))
                    .map_err(|e| format!("seek '{path_disp}' to {offset}: {e}"))?;
                Ok(())
            }
        }
    }

    fn mark_active_file_sparse(&mut self) {
        if let Some(ActiveFile::Writing {
            is_sparse_entry, ..
        }) = self.active_file.as_mut()
        {
            *is_sparse_entry = true;
        }
    }

    fn end_file(&mut self) -> Result<(), String> {
        let Some(active) = self.active_file.take() else {
            return Err("internal error: end_file without active file".to_owned());
        };
        match active {
            ActiveFile::Skipping => Ok(()),
            ActiveFile::Writing {
                mut file,
                meta,
                path_disp,
                is_sparse_entry,
                pending_hole,
            } => {
                if (is_sparse_entry || pending_hole > 0)
                    && let Err(e) = file.set_len(meta.size)
                {
                    if is_fatal_io_error(&e) {
                        return Err(format!("extend '{path_disp}': {e}"));
                    }
                    self.record_entry_error(&format!("extend '{path_disp}': {e}"));
                }
                if let Err(e) = file.flush() {
                    return Err(format!("flush '{path_disp}': {e}"));
                }
                let (uid, gid) = self.resolve_owner(&meta);
                let mut target_mode = u32::from(meta.mode) & self.mode_mask;
                if let Err(e) = fchown_fd(file.as_raw_fd(), uid, gid) {
                    self.handle_os_err(&format!("fchown '{path_disp}'"), &e)?;
                    if (target_mode & 0o6000) != 0 {
                        target_mode &= !0o6000;
                        self.warn(&format!(
                            "stripped setuid/setgid bits on '{path_disp}' because chown failed"
                        ));
                    }
                }
                if let Err(e) = fchmod_fd(file.as_raw_fd(), target_mode) {
                    self.handle_os_err(&format!("fchmod '{path_disp}'"), &e)?;
                }
                if let Some(mtime) = meta.mtime
                    && let Err(e) = futimens_fd(file.as_raw_fd(), mtime)
                {
                    self.handle_os_err(&format!("futimens '{path_disp}'"), &e)?;
                }
                drop(file);
                self.log_extracted(&meta, &path_disp);
                self.bump_entry_count();
                Ok(())
            }
        }
    }

    fn on_salvage_warning(&mut self, msg: &str) {
        self.warn(msg);
    }
}

struct RemoveFrame {
    name: CString,
    fd: Option<OwnedFd>,
    children: Vec<CString>,
}

fn ensure_remove_frame_fd(
    parent_fd: RawFd,
    stack: &mut [RemoveFrame],
    idx: usize,
    open_count: &mut usize,
) -> io::Result<RawFd> {
    if let Some(ref fd) = stack[idx].fd {
        return Ok(fd.as_raw_fd());
    }
    // Walk down from the deepest ancestor that still holds an open fd (or `parent_fd`).
    let mut start = idx;
    while start > 0 && stack[start - 1].fd.is_none() {
        start -= 1;
    }
    let mut cur = if start == 0 {
        parent_fd
    } else {
        stack[start - 1].fd.as_ref().expect("open").as_raw_fd()
    };
    let mut owned_walk: Option<OwnedFd> = None;
    for frame in &stack[start..=idx] {
        let base = owned_walk.as_ref().map_or(cur, AsRawFd::as_raw_fd);
        let next = open_dir_nofollow(base, &frame.name)?;
        cur = next.as_raw_fd();
        owned_walk = Some(next);
    }
    let reopened = owned_walk.expect("reopened");
    let raw = reopened.as_raw_fd();
    stack[idx].fd = Some(reopened);
    *open_count += 1;
    Ok(raw)
}

fn evict_oldest_open_fd(stack: &mut [RemoveFrame], open_count: &mut usize) {
    if *open_count < MAX_OPEN_REMOVE_FDS {
        return;
    }
    if let Some(frame) = stack.iter_mut().find(|f| f.fd.is_some()) {
        frame.fd = None;
        *open_count = open_count.saturating_sub(1);
    }
}

/// Iteratively remove a directory tree under `(parent_fd, name)` using `O_NOFOLLOW` fds only:
/// - Bounded call stack (iterative).
/// - Bounded open fd count (`<= MAX_OPEN_REMOVE_FDS`, preventing `EMFILE` on 1500+ deep trees).
/// - Refuses to cross filesystem mount points relative to `parent_fd`'s device (`st_dev != parent_dev` -> `EXDEV`).
fn remove_dir_tree_nofollow(parent_fd: RawFd, name: &CStr) -> io::Result<()> {
    let expected_dev = fstat_fd(parent_fd)?.st_dev;
    let top_st = fstatat_nofollow(parent_fd, name)?;
    if top_st.st_dev != expected_dev {
        return Err(io::Error::from_raw_os_error(libc::EXDEV));
    }
    let first_fd = open_dir_nofollow(parent_fd, name)?;
    make_fd_owner_rwx(first_fd.as_raw_fd())?;
    let first_children = list_dir_fd_names(first_fd.as_raw_fd())?;
    let mut stack = vec![RemoveFrame {
        name: name.to_owned(),
        fd: Some(first_fd),
        children: first_children,
    }];
    let mut open_count = 1usize;

    while !stack.is_empty() {
        let top_idx = stack.len() - 1;
        let top_fd = ensure_remove_frame_fd(parent_fd, &mut stack, top_idx, &mut open_count)?;
        if let Some(child) = stack[top_idx].children.pop() {
            let st = fstatat_nofollow(top_fd, &child)?;
            if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
                if st.st_dev != expected_dev {
                    return Err(io::Error::from_raw_os_error(libc::EXDEV));
                }
                if (st.st_mode & 0o700) != 0o700 {
                    let _ = fchmodat_nofollow(top_fd, &child, (st.st_mode & 0o7777) | 0o700);
                }
                evict_oldest_open_fd(&mut stack, &mut open_count);
                let child_fd = open_dir_nofollow(top_fd, &child)?;
                make_fd_owner_rwx(child_fd.as_raw_fd())?;
                let grand = list_dir_fd_names(child_fd.as_raw_fd())?;
                stack.push(RemoveFrame {
                    name: child,
                    fd: Some(child_fd),
                    children: grand,
                });
                open_count += 1;
            } else {
                unlinkat_entry(top_fd, &child, false)?;
            }
        } else {
            let finished = stack.pop().expect("non-empty");
            if finished.fd.is_some() {
                open_count = open_count.saturating_sub(1);
                drop(finished.fd);
            }
            let dir_parent = if stack.is_empty() {
                parent_fd
            } else {
                let p_idx = stack.len() - 1;
                ensure_remove_frame_fd(parent_fd, &mut stack, p_idx, &mut open_count)?
            };
            unlinkat_entry(dir_parent, &finished.name, true)?;
        }
    }
    Ok(())
}

fn make_fd_owner_rwx(fd: RawFd) -> io::Result<()> {
    let st = fstat_fd(fd)?;
    let mode = st.st_mode & 0o7777;
    if mode & 0o700 != 0o700 {
        fchmod_fd(fd, mode | 0o700)?;
    }
    Ok(())
}

fn format_components(parts: &[CString]) -> String {
    let mut joined = Vec::new();
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            joined.push(b'/');
        }
        joined.extend_from_slice(part.as_bytes());
    }
    escape_bytes_for_diagnostic(&joined)
}

/// Push-based POSIX PAX extractor implementing [`Write`].
///
/// Feed verified PAX stream bytes via [`Write::write`] / [`Write::write_all`], then call
/// [`Self::finish`] to validate stream termination and apply deferred directory permissions
/// and timestamps in bottom-up order. If dropped before [`Self::finish`], deferred directories
/// are still finalized best-effort so no directory is left stuck at `0700`.
#[derive(Debug)]
pub struct PaxExtractor {
    decoder: PaxStreamDecoder,
    sink: ExtractSink,
    fatal_error: Option<String>,
    finalized: bool,
}

impl PaxExtractor {
    /// Open or create `target_dir` and prepare a sandboxed extractor anchored at its fd.
    pub fn open(target_dir: &Path, opts: ExtractOptions) -> Result<Self, ExtractError> {
        let disp = escape_bytes_for_diagnostic(target_dir.as_os_str().as_bytes_unix());
        let root_existed = target_dir.exists();
        if !root_existed {
            fs::create_dir_all(target_dir).map_err(|source| ExtractError::Fs {
                op: "create directory",
                path: disp.clone(),
                source,
            })?;
        }
        let root_fd = open_root_dir(target_dir).map_err(|source| ExtractError::Fs {
            op: "open target directory",
            path: disp.clone(),
            source,
        })?;
        if opts.require_empty {
            let entries = list_dir_fd_names(root_fd.as_raw_fd()).map_err(|source| {
                ExtractError::Fs {
                    op: "read target directory",
                    path: disp.clone(),
                    source,
                }
            })?;
            if !entries.is_empty() {
                return Err(ExtractError::TargetNotEmpty(disp));
            }
        }
        let salvage = opts.mode == ExtractMode::Salvage;
        Ok(Self {
            decoder: PaxStreamDecoder::with_salvage(salvage),
            sink: ExtractSink::new(root_fd, root_existed, opts),
            fatal_error: None,
            finalized: false,
        })
    }

    /// Notify the extractor of missing/damaged `ch_content` frame(s) in `--salvage` mode.
    ///
    /// When `exact_missing_bytes` is known (intra-slice missing full frames) and falls within an
    /// active regular file, advances the file offset to leave a zero-filled hole and preserves
    /// stream alignment for the remainder of the file and archive. Otherwise closes any active
    /// truncated file (naming it on stderr) and resyncs forward in 512-byte steps.
    pub fn notify_salvage_gap(&mut self, exact_missing_bytes: Option<u64>) {
        match self.decoder.handle_salvage_gap(exact_missing_bytes) {
            SalvageGapOutcome::SeekActiveFile { missing_bytes } => {
                self.apply_salvage_file_hole(missing_bytes);
            }
            SalvageGapOutcome::SeekActiveFileTo {
                offset,
                missing_bytes,
            } => {
                self.apply_salvage_file_seek_to(offset, missing_bytes);
            }
            SalvageGapOutcome::FinishActiveFile {
                missing_file_bytes,
                total_missing,
            } => {
                self.finalize_salvage_truncated_file(
                    &format!(
                        "salvage gap of {total_missing} bytes truncated tail of '{{path}}' ({missing_file_bytes} trailing bytes sparse zero-filled); stream remains aligned"
                    ),
                    &format!(
                        "salvage gap of {total_missing} bytes crossed end of skipped file; stream remains aligned"
                    ),
                    None,
                );
            }
            SalvageGapOutcome::PreservedAlignment => {
                self.sink
                    .warn("salvage gap fell inside padding or after EOA; stream remains aligned");
            }
            SalvageGapOutcome::AbortedSparseMap { path } => {
                let disp = escape_bytes_for_diagnostic(&path);
                self.sink.warn(&format!(
                    "salvage gap interrupted GNU.sparse 1.0 map for '{disp}' (file cannot be recovered); resyncing to next tar header"
                ));
            }
            SalvageGapOutcome::EnteredResync => {
                // Sparse-extend any active truncated regular file to its declared size and
                // finalize mode/mtime/owner consistently before resyncing.
                self.finalize_salvage_truncated_file(
                    "salvage gap interrupted '{path}' (missing tail sparse zero-filled); resyncing to next tar header",
                    "salvage gap interrupted skipped file; resyncing to next tar header",
                    Some("salvage gap in PAX stream; resyncing to next tar header"),
                );
            }
        }
    }

    fn apply_salvage_file_hole(&mut self, missing_bytes: u64) {
        let seek_outcome = match self.sink.active_file.as_mut() {
            Some(ActiveFile::Writing {
                file,
                path_disp,
                pending_hole,
                ..
            }) => {
                let total_skip = pending_hole.saturating_add(missing_bytes);
                *pending_hole = 0;
                let res = seek_forward_u64(file, total_skip);
                Some((path_disp.clone(), res))
            }
            Some(ActiveFile::Skipping) => {
                self.sink.warn(&format!(
                    "salvage gap of {missing_bytes} bytes inside skipped file; preserved stream alignment"
                ));
                return;
            }
            None => {
                self.decoder.enter_salvage_resync();
                return;
            }
        };
        if let Some((path, res)) = seek_outcome {
            match res {
                Ok(()) => self.sink.warn(&format!(
                    "salvage gap of {missing_bytes} bytes inside '{path}' (left sparse zero-filled hole; preserved remaining file data)"
                )),
                Err(e) => {
                    let _ = self.sink.active_file.take();
                    if is_fatal_io_error(&e) {
                        self.fatal_error = Some(format!("seek '{path}': {e}"));
                    } else {
                        self.sink.record_entry_error(&format!("seek '{path}': {e}"));
                        self.decoder.enter_salvage_resync();
                    }
                }
            }
        }
    }

    fn apply_salvage_file_seek_to(&mut self, offset: u64, missing_bytes: u64) {
        let seek_outcome = match self.sink.active_file.as_mut() {
            Some(ActiveFile::Writing {
                file,
                path_disp,
                pending_hole,
                ..
            }) => {
                *pending_hole = 0;
                Some((path_disp.clone(), file.seek(SeekFrom::Start(offset))))
            }
            Some(ActiveFile::Skipping) => {
                self.sink.warn(&format!(
                    "salvage gap of {missing_bytes} bytes inside skipped sparse file; preserved stream alignment"
                ));
                return;
            }
            None => {
                self.decoder.enter_salvage_resync();
                return;
            }
        };
        if let Some((path, res)) = seek_outcome {
            match res {
                Ok(_) => self.sink.warn(&format!(
                    "salvage gap of {missing_bytes} bytes inside sparse file '{path}' (left sparse zero-filled hole; preserved remaining segments)"
                )),
                Err(e) => {
                    let _ = self.sink.active_file.take();
                    if is_fatal_io_error(&e) {
                        self.fatal_error = Some(format!("seek '{path}': {e}"));
                    } else {
                        self.sink.record_entry_error(&format!("seek '{path}': {e}"));
                        self.decoder.enter_salvage_resync();
                    }
                }
            }
        }
    }

    fn finalize_salvage_truncated_file(
        &mut self,
        writing_msg_tpl: &str,
        skipping_msg: &str,
        none_msg: Option<&str>,
    ) {
        let extend_outcome = match self.sink.active_file.as_mut() {
            Some(ActiveFile::Writing {
                file,
                meta,
                path_disp,
                ..
            }) => Some((path_disp.clone(), file.set_len(meta.size))),
            Some(ActiveFile::Skipping) => {
                let _ = self.sink.active_file.take();
                self.sink.warn(skipping_msg);
                return;
            }
            None => {
                if let Some(msg) = none_msg {
                    self.sink.warn(msg);
                }
                return;
            }
        };
        if let Some((path, res)) = extend_outcome {
            match res {
                Ok(()) => {
                    self.sink.warn(&writing_msg_tpl.replace("{path}", &path));
                    if let Err(err) = self.sink.end_file() {
                        self.fatal_error = Some(err);
                    }
                }
                Err(e) => {
                    let _ = self.sink.active_file.take();
                    if is_fatal_io_error(&e) {
                        self.fatal_error = Some(format!("extend '{path}': {e}"));
                    } else {
                        self.sink
                            .record_entry_error(&format!("extend '{path}': {e}"));
                    }
                }
            }
        }
    }

    /// Finalize the PAX stream and apply deferred bottom-up directory permissions and timestamps.
    ///
    /// Always runs best-effort directory finalization even if an earlier fatal error occurred.
    /// Pass `allow_truncated_eof = true` only for interrupted `--salvage` runs.
    pub fn finish(mut self, allow_truncated_eof: bool) -> Result<ExtractSummary, ExtractError> {
        let mut decode_err = None;
        if self.fatal_error.is_none() {
            if allow_truncated_eof {
                if let Some(map_path) = self.decoder.pending_sparse_map_path().map(<[u8]>::to_vec) {
                    let disp = escape_bytes_for_diagnostic(&map_path);
                    self.sink.warn(&format!(
                        "salvage stopped mid-map for GNU.sparse 1.0 file '{disp}' (file cannot be recovered)"
                    ));
                }
                if let Err(err) = self.decoder.finish() {
                    self.sink
                        .warn(&format!("incomplete PAX stream on salvage stop: {err}"));
                }
                self.finalize_salvage_truncated_file(
                    "salvage stopped mid-file '{path}' (missing tail sparse zero-filled)",
                    "salvage stopped mid-skipped-file",
                    None,
                );
            } else if let Err(err) = self.decoder.finish() {
                decode_err = Some(err);
            }
        } else if let Some(ActiveFile::Writing { mut file, .. }) = self.sink.active_file.take() {
            let _ = file.flush();
        }

        let lenient = allow_truncated_eof || self.fatal_error.is_some() || decode_err.is_some();
        self.sink.finalize_deferred_dirs(lenient);
        self.finalized = true;

        if let Some(err) = self.fatal_error.take() {
            return Err(ExtractError::Other(err));
        }
        if let Some(err) = decode_err {
            return Err(ExtractError::Decode(err));
        }
        self.sink.summary.saw_eoa = self.decoder.saw_eoa();
        Ok(self.sink.summary.clone())
    }
}

impl Drop for PaxExtractor {
    fn drop(&mut self) {
        if !self.finalized {
            if let Some(ActiveFile::Writing { mut file, .. }) = self.sink.active_file.take() {
                let _ = file.flush();
            }
            self.sink.finalize_deferred_dirs(true);
            self.finalized = true;
        }
    }
}

fn seek_forward_u64(file: &mut File, mut delta: u64) -> io::Result<()> {
    while delta > 0 {
        let step = delta.min(i64::MAX.cast_unsigned());
        file.seek(SeekFrom::Current(i64::try_from(step).expect("<= i64::MAX")))?;
        delta -= step;
    }
    Ok(())
}

fn flush_pending_hole(file: &mut File, pending_hole: &mut u64, path_disp: &str) -> Result<(), String> {
    const SMALL_ZEROS: [u8; 4096] = [0u8; 4096];
    let hole = *pending_hole;
    if hole == 0 {
        return Ok(());
    }
    *pending_hole = 0;
    if hole < 4096 {
        let n = usize::try_from(hole).expect("< 4096 fits usize");
        file.write_all(&SMALL_ZEROS[..n])
            .map_err(|e| format!("write '{path_disp}': {e}"))?;
    } else {
        seek_forward_u64(file, hole).map_err(|e| format!("seek '{path_disp}': {e}"))?;
    }
    Ok(())
}

fn write_with_sparse_hole_punching(
    file: &mut File,
    pending_hole: &mut u64,
    data: &[u8],
    path_disp: &str,
) -> Result<(), String> {
    let mut offset = 0usize;
    let mut run_start: Option<usize> = None;
    while offset < data.len() {
        let end = (offset + 4096).min(data.len());
        let chunk = &data[offset..end];
        if is_all_zero_bytes(chunk) {
            if let Some(start) = run_start.take() {
                flush_pending_hole(file, pending_hole, path_disp)?;
                file.write_all(&data[start..offset])
                    .map_err(|e| format!("write '{path_disp}': {e}"))?;
            }
            *pending_hole = pending_hole.saturating_add(u64::try_from(chunk.len()).expect("fits"));
        } else if run_start.is_none() {
            run_start = Some(offset);
        }
        offset = end;
    }
    if let Some(start) = run_start {
        flush_pending_hole(file, pending_hole, path_disp)?;
        file.write_all(&data[start..])
            .map_err(|e| format!("write '{path_disp}': {e}"))?;
    }
    Ok(())
}

trait OsStrBytesExt {
    fn as_bytes_unix(&self) -> &[u8];
}

impl OsStrBytesExt for std::ffi::OsStr {
    fn as_bytes_unix(&self) -> &[u8] {
        std::os::unix::ffi::OsStrExt::as_bytes(self)
    }
}

impl Write for PaxExtractor {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(ref err) = self.fatal_error {
            return Err(io::Error::other(err.clone()));
        }
        if let Err(err) = self.decoder.feed(buf, &mut self.sink) {
            let msg = err.to_string();
            self.fatal_error = Some(msg.clone());
            return Err(io::Error::other(msg));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(ref err) = self.fatal_error {
            return Err(io::Error::other(err.clone()));
        }
        if let Some(ActiveFile::Writing { ref mut file, .. }) = self.sink.active_file {
            file.flush()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use tempfile::TempDir;

    use crate::pax_codec::{write_entry_bytes, write_eoa_marker};
    use neotape_core::plan::PlanDeviceNumber;

    fn make_meta(path: &[u8], kind: PlanKind, mode: u16, size: u64) -> PaxEntryMeta {
        PaxEntryMeta {
            path: path.to_vec(),
            kind,
            mode,
            size,
            mtime: Some(PlanTimestamp {
                sec: 1_718_400_000,
                nsec: 500_000_000,
            }),
            uid: Some(1000),
            uname: Vec::new(),
            gid: Some(1000),
            gname: Vec::new(),
            link_target: None,
            rdev: None,
        }
    }

    #[test]
    fn extracts_files_dirs_ro_dirs_symlinks_hardlinks_fifos_negative_mtime_and_opaque_paths() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("out");

        let mut stream = Vec::new();
        let mut ro_dir = make_meta(b"ro_dir", PlanKind::Directory, 0o1555, 0);
        ro_dir.mtime = Some(PlanTimestamp {
            sec: 1_700_000_123,
            nsec: 250_000_000,
        });
        write_entry_bytes(&ro_dir, &[], &mut stream).unwrap();

        let mut f1 = make_meta(b"ro_dir/secret.bin", PlanKind::Regular, 0o4444, 11);
        f1.mtime = Some(PlanTimestamp {
            sec: -1,
            nsec: 250_000_000,
        });
        write_entry_bytes(&f1, b"hello-world", &mut stream).unwrap();

        let mut hl = make_meta(b"ro_dir/hardlink.bin", PlanKind::Hardlink, 0o444, 0);
        hl.link_target = Some(b"ro_dir/secret.bin".to_vec());
        write_entry_bytes(&hl, &[], &mut stream).unwrap();

        let opaque_name = b"ro_dir/bad-\xff-name\nline";
        let f_opaque = make_meta(opaque_name, PlanKind::Regular, 0o600, 3);
        write_entry_bytes(&f_opaque, b"abc", &mut stream).unwrap();

        let mut sym = make_meta(b"ro_dir/link", PlanKind::Symlink, 0o777, 0);
        sym.link_target = Some(b"secret.bin".to_vec());
        write_entry_bytes(&sym, &[], &mut stream).unwrap();

        let fifo = make_meta(b"ro_dir/pipe", PlanKind::Fifo, 0o640, 0);
        write_entry_bytes(&fifo, &[], &mut stream).unwrap();

        let mut dev = make_meta(b"ro_dir/devnull", PlanKind::CharDevice, 0o666, 0);
        dev.rdev = Some(PlanDeviceNumber { major: 1, minor: 3 });
        write_entry_bytes(&dev, &[], &mut stream).unwrap();

        write_eoa_marker(&mut stream).unwrap();

        let mut ext = PaxExtractor::open(&target, ExtractOptions::default()).unwrap();
        for chunk in stream.chunks(73) {
            ext.write_all(chunk).unwrap();
        }
        let sum = ext.finish(false).unwrap();
        assert!(sum.saw_eoa);
        assert_eq!(sum.entries_extracted, 6);
        assert_eq!(sum.skipped_entries, 1);
        assert_eq!(sum.warnings, 1);
        assert_eq!(sum.errors, 0);
        assert_eq!(sum.bytes_written, 14);

        let ro_path = target.join("ro_dir");
        let ro_meta = fs::symlink_metadata(&ro_path).unwrap();
        assert_eq!(ro_meta.permissions().mode() & 0o7777, 0o1555);
        assert_eq!(ro_meta.mtime(), 1_700_000_123);
        assert_eq!(ro_meta.mtime_nsec(), 250_000_000);

        let s_meta = fs::symlink_metadata(ro_path.join("secret.bin")).unwrap();
        assert_eq!(s_meta.permissions().mode() & 0o7777, 0o0444);
        assert_eq!(s_meta.mtime(), -1);
        assert_eq!(s_meta.mtime_nsec(), 250_000_000);
        assert_eq!(fs::read(ro_path.join("secret.bin")).unwrap(), b"hello-world");

        let hl_meta = fs::symlink_metadata(ro_path.join("hardlink.bin")).unwrap();
        assert_eq!(hl_meta.ino(), s_meta.ino());
        assert_eq!(hl_meta.nlink(), 2);

        let opaque_path = target.join(std::ffi::OsStr::from_bytes(opaque_name));
        assert_eq!(fs::read(&opaque_path).unwrap(), b"abc");
        assert_eq!(
            fs::symlink_metadata(&opaque_path).unwrap().permissions().mode() & 0o7777,
            0o600
        );
        assert_eq!(
            fs::read_link(ro_path.join("link")).unwrap().as_os_str().as_bytes(),
            b"secret.bin"
        );
        let fifo_meta = fs::symlink_metadata(ro_path.join("pipe")).unwrap();
        assert_eq!(fifo_meta.mode() & libc::S_IFMT, libc::S_IFIFO);
        assert_eq!(fifo_meta.mode() & 0o7777, 0o640);
        assert!(!ro_path.join("devnull").exists());

        fs::set_permissions(&ro_path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn blocks_symlink_traversal_parent_escape_symlink_bypasses_and_unsafe_symlinks() {
        let tmp = TempDir::new().unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let outside_victim = outside.join("victim.txt");
        fs::write(&outside_victim, b"untouched").unwrap();

        // 1. Symlink followed by child entry replaces symlink with real dir inside target.
        let target1 = tmp.path().join("t1");
        let mut s1 = Vec::new();
        let mut sym = make_meta(b"escape", PlanKind::Symlink, 0o777, 0);
        sym.link_target = Some(outside.as_os_str().as_bytes().to_vec());
        write_entry_bytes(&sym, &[], &mut s1).unwrap();
        write_entry_bytes(
            &make_meta(b"escape/victim.txt", PlanKind::Regular, 0o644, 6),
            b"pwned!",
            &mut s1,
        )
        .unwrap();
        write_eoa_marker(&mut s1).unwrap();

        let mut ext1 = PaxExtractor::open(&target1, ExtractOptions::default()).unwrap();
        ext1.write_all(&s1).unwrap();
        ext1.finish(false).unwrap();
        assert_eq!(fs::read(&outside_victim).unwrap(), b"untouched");
        assert!(fs::symlink_metadata(target1.join("escape")).unwrap().is_dir());

        // 2. Symlink chain bypass: `s -> .` + `t -> s/..` MUST be rejected under RejectUnsafe.
        assert!(is_symlink_target_within_root(
            &[CString::new("a").unwrap(), CString::new("l").unwrap()],
            b"../b"
        ));
        assert!(!is_symlink_target_within_root(
            &[CString::new("t").unwrap()],
            b"s/.."
        ));
        assert!(!is_symlink_target_within_root(
            &[CString::new("a").unwrap(), CString::new("l").unwrap()],
            b"s/.."
        ));
        assert!(!is_symlink_target_within_root(
            &[CString::new("a").unwrap(), CString::new("l").unwrap()],
            b"../../outside"
        ));

        // 3. Hardlink-to-symlink bypass: hardlink at root targeting `a/b/l -> ../../x` MUST be rejected.
        let target2 = tmp.path().join("t2");
        let mut s2 = Vec::new();
        let mut ok_sym = make_meta(b"a/b/l", PlanKind::Symlink, 0o777, 0);
        ok_sym.link_target = Some(b"../../x".to_vec());
        write_entry_bytes(&ok_sym, &[], &mut s2).unwrap();
        let mut bad_hl = make_meta(b"h", PlanKind::Hardlink, 0o777, 0);
        bad_hl.link_target = Some(b"a/b/l".to_vec());
        write_entry_bytes(&bad_hl, &[], &mut s2).unwrap();
        let mut ext2 = PaxExtractor::open(
            &target2,
            ExtractOptions {
                symlink_policy: SymlinkPolicy::RejectUnsafe,
                ..ExtractOptions::default()
            },
        )
        .unwrap();
        assert!(ext2.write_all(&s2).is_err());
        assert!(!target2.join("h").exists());

        // 4. Path traversal `..` and absolute paths are rejected outright.
        assert!(validate_relative_components(b"../escape").is_err());
        assert!(validate_relative_components(b"a/../../escape").is_err());
        assert!(validate_relative_components(b"/etc/passwd").is_err());
    }

    #[test]
    fn finalize_order_purge_eoa_and_abort_cleanup() {
        let tmp = TempDir::new().unwrap();

        // 1. Bottom-up finalize order (`0000` outer dir wrapping `0555` inner dir + `0444` file).
        let t_order = tmp.path().join("order");
        let mut s_order = Vec::new();
        write_entry_bytes(&make_meta(b"outer", PlanKind::Directory, 0o000, 0), &[], &mut s_order)
            .unwrap();
        write_entry_bytes(
            &make_meta(b"outer/inner", PlanKind::Directory, 0o555, 0),
            &[],
            &mut s_order,
        )
        .unwrap();
        write_entry_bytes(
            &make_meta(b"outer/inner/f.txt", PlanKind::Regular, 0o444, 2),
            b"ok",
            &mut s_order,
        )
        .unwrap();
        write_eoa_marker(&mut s_order).unwrap();
        let mut ext_order = PaxExtractor::open(&t_order, ExtractOptions::default()).unwrap();
        ext_order.write_all(&s_order).unwrap();
        let sum_order = ext_order.finish(false).unwrap();
        assert_eq!(sum_order.errors, 0);
        assert_eq!(
            fs::symlink_metadata(t_order.join("outer")).unwrap().permissions().mode() & 0o7777,
            0o000
        );
        fs::set_permissions(t_order.join("outer"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            fs::symlink_metadata(t_order.join("outer/inner"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o555
        );
        fs::set_permissions(t_order.join("outer/inner"), fs::Permissions::from_mode(0o755))
            .unwrap();

        // 2. purge_deferred_under when directory `sub` is later replaced by regular file `sub`.
        let t_purge = tmp.path().join("purge");
        let mut s_purge = Vec::new();
        write_entry_bytes(&make_meta(b"sub", PlanKind::Directory, 0o555, 0), &[], &mut s_purge)
            .unwrap();
        write_entry_bytes(
            &make_meta(b"sub", PlanKind::Regular, 0o644, 4),
            b"file",
            &mut s_purge,
        )
        .unwrap();
        write_eoa_marker(&mut s_purge).unwrap();
        let mut ext_purge = PaxExtractor::open(&t_purge, ExtractOptions::default()).unwrap();
        ext_purge.write_all(&s_purge).unwrap();
        let sum_purge = ext_purge.finish(false).unwrap();
        assert_eq!(sum_purge.errors, 0);
        assert_eq!(fs::read(t_purge.join("sub")).unwrap(), b"file");

        // 3. Non-zero trailing garbage after EOA MUST fail.
        let mut s_garbage = s_purge;
        s_garbage.extend_from_slice(b"GARBAGE");
        let mut ext_g = PaxExtractor::open(&tmp.path().join("garb"), ExtractOptions::default())
            .unwrap();
        assert!(ext_g.write_all(&s_garbage).is_err());

        // 4. Pre-existing 0555 dir is STILL restored to 0555 even when extraction aborts.
        let t_abort = tmp.path().join("abort");
        fs::create_dir_all(t_abort.join("user_ro")).unwrap();
        fs::set_permissions(t_abort.join("user_ro"), fs::Permissions::from_mode(0o555)).unwrap();
        let mut s_abort = Vec::new();
        write_entry_bytes(
            &make_meta(b"user_ro/ok.txt", PlanKind::Regular, 0o644, 2),
            b"hi",
            &mut s_abort,
        )
        .unwrap();
        s_abort.extend_from_slice(&[0x55u8; 512]);
        {
            let mut ext_a = PaxExtractor::open(&t_abort, ExtractOptions::default()).unwrap();
            assert!(ext_a.write_all(&s_abort).is_err());
            assert!(ext_a.finish(false).is_err());
        }
        assert_eq!(
            fs::symlink_metadata(t_abort.join("user_ro"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o555
        );
        fs::set_permissions(t_abort.join("user_ro"), fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn handles_0311_dir_self_hardlink_keep_old_root_and_per_entry_continuation() {
        let tmp = TempDir::new().unwrap();

        // Pre-existing 0311 dir, self-hardlink, and --keep-old-files on `.`.
        let t_misc = tmp.path().join("misc");
        fs::create_dir_all(t_misc.join("d0311")).unwrap();
        fs::set_permissions(&t_misc, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(t_misc.join("d0311"), fs::Permissions::from_mode(0o311)).unwrap();

        let mut s_misc = Vec::new();
        write_entry_bytes(
            &make_meta(b"d0311/x.txt", PlanKind::Regular, 0o644, 4),
            b"keep",
            &mut s_misc,
        )
        .unwrap();
        let mut self_hl = make_meta(b"d0311/x.txt", PlanKind::Hardlink, 0o644, 0);
        self_hl.link_target = Some(b"d0311/x.txt".to_vec());
        write_entry_bytes(&self_hl, &[], &mut s_misc).unwrap();
        write_eoa_marker(&mut s_misc).unwrap();
        let mut ext_m = PaxExtractor::open(&t_misc, ExtractOptions::default()).unwrap();
        ext_m.write_all(&s_misc).unwrap();
        let sum_m = ext_m.finish(false).unwrap();
        assert_eq!(sum_m.errors, 0);
        assert_eq!(
            fs::symlink_metadata(t_misc.join("d0311"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o311
        );
        fs::set_permissions(t_misc.join("d0311"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(fs::read(t_misc.join("d0311/x.txt")).unwrap(), b"keep");

        // --keep-old-files must NOT modify existing root `.` permissions (stays 0755, not 0711).
        let mut s_dot = Vec::new();
        write_entry_bytes(&make_meta(b".", PlanKind::Directory, 0o711, 0), &[], &mut s_dot)
            .unwrap();
        write_eoa_marker(&mut s_dot).unwrap();
        let mut ext_dot = PaxExtractor::open(
            &t_misc,
            ExtractOptions {
                overwrite_policy: OverwritePolicy::KeepOld,
                ..ExtractOptions::default()
            },
        )
        .unwrap();
        ext_dot.write_all(&s_dot).unwrap();
        ext_dot.finish(false).unwrap();
        assert_eq!(
            fs::symlink_metadata(&t_misc).unwrap().permissions().mode() & 0o7777,
            0o755
        );

        // Non-fatal per-entry error (missing hardlink target) records error and continues
        // extracting subsequent valid entries.
        let t_cont = tmp.path().join("continue_err");
        let mut s_cont = Vec::new();
        let mut missing_hl = make_meta(b"broken_hl", PlanKind::Hardlink, 0o644, 0);
        missing_hl.link_target = Some(b"does_not_exist".to_vec());
        write_entry_bytes(&missing_hl, &[], &mut s_cont).unwrap();
        write_entry_bytes(
            &make_meta(b"after.txt", PlanKind::Regular, 0o644, 5),
            b"alive",
            &mut s_cont,
        )
        .unwrap();
        write_eoa_marker(&mut s_cont).unwrap();
        let mut ext_c = PaxExtractor::open(&t_cont, ExtractOptions::default()).unwrap();
        ext_c.write_all(&s_cont).unwrap();
        let sum_c = ext_c.finish(false).unwrap();
        assert_eq!(sum_c.errors, 1);
        assert_eq!(sum_c.entries_extracted, 1);
        assert_eq!(fs::read(t_cont.join("after.txt")).unwrap(), b"alive");
    }

    #[test]
    fn chown_failure_strips_special_bits_keep_old_skips_blocked_hardlink_and_exdev_is_nonfatal() {
        let tmp = TempDir::new().unwrap();

        // EXDEV must be treated as a per-entry non-fatal OS error, not a fatal storage fault.
        assert!(!is_fatal_io_error(&io::Error::from_raw_os_error(libc::EXDEV)));

        // When chown fails under --preserve-special-bits, setuid/setgid (0o6000) MUST be
        // stripped on regular files, FIFOs, and directories (sticky 0o1000 remains intact).
        if current_euid() != 0 {
            let t_suid = tmp.path().join("suid");
            let mut s_suid = Vec::new();
            let mut d = make_meta(b"sdir", PlanKind::Directory, 0o7755, 0);
            d.uid = Some(0);
            d.gid = Some(0);
            write_entry_bytes(&d, &[], &mut s_suid).unwrap();
            let mut f = make_meta(b"sdir/suid.bin", PlanKind::Regular, 0o6755, 2);
            f.uid = Some(0);
            f.gid = Some(0);
            write_entry_bytes(&f, b"ok", &mut s_suid).unwrap();
            let mut p = make_meta(b"sdir/suid.fifo", PlanKind::Fifo, 0o6640, 0);
            p.uid = Some(0);
            p.gid = Some(0);
            write_entry_bytes(&p, &[], &mut s_suid).unwrap();
            write_eoa_marker(&mut s_suid).unwrap();

            let mut ext = PaxExtractor::open(
                &t_suid,
                ExtractOptions {
                    owner_policy: OwnerRestorePolicy::Always,
                    numeric_owner: true,
                    preserve_special_bits: true,
                    ..ExtractOptions::default()
                },
            )
            .unwrap();
            ext.write_all(&s_suid).unwrap();
            let sum = ext.finish(false).unwrap();
            assert_eq!(sum.errors, 3);
            assert!(sum.warnings >= 3);
            assert_eq!(
                fs::symlink_metadata(t_suid.join("sdir/suid.bin")).unwrap().permissions().mode()
                    & 0o7777,
                0o0755
            );
            assert_eq!(
                fs::symlink_metadata(t_suid.join("sdir/suid.fifo")).unwrap().permissions().mode()
                    & 0o7777,
                0o0640
            );
            assert_eq!(
                fs::symlink_metadata(t_suid.join("sdir")).unwrap().permissions().mode() & 0o7777,
                0o1755
            );
        }

        // --keep-old-files skips hardlinks whose own parent is blocked by an existing symlink/file
        // and continues extracting subsequent entries without error.
        let t_ko = tmp.path().join("keep_old_hl");
        fs::create_dir(&t_ko).unwrap();
        std::os::unix::fs::symlink("elsewhere", t_ko.join("d")).unwrap();
        fs::write(t_ko.join("r"), b"file").unwrap();
        let mut s_ko = Vec::new();
        write_entry_bytes(&make_meta(b"d/f", PlanKind::Regular, 0o644, 1), b"a", &mut s_ko)
            .unwrap();
        let mut hl_d = make_meta(b"d/h", PlanKind::Hardlink, 0o644, 0);
        hl_d.link_target = Some(b"d/f".to_vec());
        write_entry_bytes(&hl_d, &[], &mut s_ko).unwrap();
        write_entry_bytes(&make_meta(b"r/f", PlanKind::Regular, 0o644, 1), b"b", &mut s_ko)
            .unwrap();
        let mut hl_r = make_meta(b"r/h", PlanKind::Hardlink, 0o644, 0);
        hl_r.link_target = Some(b"r/f".to_vec());
        write_entry_bytes(&hl_r, &[], &mut s_ko).unwrap();
        write_entry_bytes(
            &make_meta(b"after.txt", PlanKind::Regular, 0o644, 4),
            b"good",
            &mut s_ko,
        )
        .unwrap();
        write_eoa_marker(&mut s_ko).unwrap();

        let mut ext_ko = PaxExtractor::open(
            &t_ko,
            ExtractOptions {
                overwrite_policy: OverwritePolicy::KeepOld,
                ..ExtractOptions::default()
            },
        )
        .unwrap();
        ext_ko.write_all(&s_ko).unwrap();
        let sum_ko = ext_ko.finish(false).unwrap();
        assert_eq!(sum_ko.errors, 0);
        assert_eq!(sum_ko.skipped_entries, 4);
        assert_eq!(fs::read(t_ko.join("after.txt")).unwrap(), b"good");
    }

    fn append_raw_ustar_file(out: &mut Vec<u8>, path: &[u8], payload: &[u8]) {
        let mut blk = [0u8; 512];
        blk[..path.len()].copy_from_slice(path);
        blk[100..108].copy_from_slice(b"0000644\0");
        blk[108..116].copy_from_slice(b"0001750\0");
        blk[116..124].copy_from_slice(b"0001750\0");
        blk[124..136].copy_from_slice(format!("{:011o}\0", payload.len()).as_bytes());
        blk[136..148].copy_from_slice(b"14567012345\0");
        blk[148..156].fill(b' ');
        blk[156] = b'0';
        blk[257..263].copy_from_slice(b"ustar\0");
        blk[263..265].copy_from_slice(b"00");
        let sum: u32 = blk.iter().map(|&b| u32::from(b)).sum();
        blk[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        out.extend_from_slice(&blk);
        out.extend_from_slice(payload);
        let rem = payload.len() % 512;
        if rem != 0 {
            out.resize(out.len() + (512 - rem), 0);
        }
    }

    #[test]
    fn salvage_gap_seeks_hole_in_nested_tar_handles_tail_gap_and_skips_unsafe_paths() {
        let tmp = TempDir::new().unwrap();

        // Build an inner tar with a conflicting path `d0/keep.txt` and an absolute path `/etc/pwn`.
        let mut inner_tar = Vec::new();
        write_entry_bytes(
            &make_meta(b"d0/keep.txt", PlanKind::Regular, 0o644, 9),
            b"CLOBBERED",
            &mut inner_tar,
        )
        .unwrap();
        append_raw_ustar_file(&mut inner_tar, b"/etc/pwn", b"evil");
        write_entry_bytes(
            &make_meta(b"inner_leak.txt", PlanKind::Regular, 0o644, 4),
            b"leak",
            &mut inner_tar,
        )
        .unwrap();
        write_eoa_marker(&mut inner_tar).unwrap();
        inner_tar.resize(16_384, 0xA5);

        let mut outer = Vec::new();
        write_entry_bytes(
            &make_meta(b"d0/keep.txt", PlanKind::Regular, 0o644, 8),
            b"ORIGINAL",
            &mut outer,
        )
        .unwrap();
        let before_backup_len = outer.len();
        write_entry_bytes(
            &make_meta(
                b"backup.tar",
                PlanKind::Regular,
                0o644,
                u64::try_from(inner_tar.len()).unwrap(),
            ),
            &inner_tar,
            &mut outer,
        )
        .unwrap();
        let backup_payload_start = outer.len() - inner_tar.len();
        assert!(backup_payload_start > before_backup_len);
        // Second file whose tail+padding gap tests `FinishActiveFile` (including mode/mtime).
        let tail_data = vec![0x55u8; 7000];
        let before_tail_len = outer.len();
        write_entry_bytes(&make_meta(b"tail_gap.bin", PlanKind::Regular, 0o640, 7000), &tail_data, &mut outer)
            .unwrap();
        let tail_padded_len = 7168usize; // 7000 bytes + 168 bytes padding to 512B block
        let tail_payload_start = outer.len() - tail_padded_len;
        assert!(tail_payload_start > before_tail_len);
        write_entry_bytes(
            &make_meta(b"survivor.txt", PlanKind::Regular, 0o644, 8),
            b"SURVIVED",
            &mut outer,
        )
        .unwrap();
        write_eoa_marker(&mut outer).unwrap();

        // Gap 1: 3584 bytes strictly inside `backup.tar` (starting 2048 bytes into payload).
        // Gap 2: exact remainder (3416 file bytes + 168 pad = 3584 bytes) at end of `tail_gap.bin`.
        let gap_len = 3584usize;
        let hole_off = 2048usize;
        let gap1_start = backup_payload_start + hole_off;
        let gap2_start = tail_payload_start + (7000 - 3416);

        let dst = tmp.path().join("salv_unit");
        let mut ext = PaxExtractor::open(
            &dst,
            ExtractOptions {
                mode: ExtractMode::Salvage,
                ..ExtractOptions::default()
            },
        )
        .unwrap();
        ext.write_all(&outer[..gap1_start]).unwrap();
        ext.notify_salvage_gap(Some(gap_len as u64));
        ext.write_all(&outer[gap1_start + gap_len..gap2_start]).unwrap();
        ext.notify_salvage_gap(Some(gap_len as u64));
        ext.write_all(&outer[gap2_start + gap_len..]).unwrap();
        let sum = ext.finish(false).unwrap();
        assert_eq!(sum.errors, 0);
        assert!(sum.warnings >= 2);
        assert_eq!(fs::read(dst.join("d0/keep.txt")).unwrap(), b"ORIGINAL");
        assert!(!dst.join("inner_leak.txt").exists());
        let got_tar = fs::read(dst.join("backup.tar")).unwrap();
        assert_eq!(got_tar.len(), inner_tar.len());
        assert_eq!(&got_tar[..hole_off], &inner_tar[..hole_off]);
        assert!(got_tar[hole_off..hole_off + gap_len].iter().all(|&b| b == 0));
        assert_eq!(&got_tar[hole_off + gap_len..], &inner_tar[hole_off + gap_len..]);
        let got_tail = fs::read(dst.join("tail_gap.bin")).unwrap();
        assert_eq!(got_tail.len(), 7000);
        assert!(got_tail[..3584].iter().all(|&b| b == 0x55));
        assert!(got_tail[3584..].iter().all(|&b| b == 0));
        let tail_md = fs::symlink_metadata(dst.join("tail_gap.bin")).unwrap();
        assert_eq!(tail_md.permissions().mode() & 0o7777, 0o640);
        assert_eq!(tail_md.mtime(), 1_718_400_000);
        assert_eq!(fs::read(dst.join("survivor.txt")).unwrap(), b"SURVIVED");
    }

    #[test]
    fn salvage_resync_sparse_extends_interrupted_file_and_restores_mode_mtime() {
        let tmp = TempDir::new().unwrap();
        let mut stream = Vec::new();
        let data_a = vec![0x41u8; 10_000];
        write_entry_bytes(
            &make_meta(b"file_a.bin", PlanKind::Regular, 0o640, 10_000),
            &data_a,
            &mut stream,
        )
        .unwrap();
        let a_payload_start = stream.len() - 10_240;
        write_entry_bytes(
            &make_meta(b"victim.bin", PlanKind::Regular, 0o644, 1024),
            &vec![0x42u8; 1024],
            &mut stream,
        )
        .unwrap();
        let survivor_start = stream.len();
        write_entry_bytes(
            &make_meta(b"after_gap.txt", PlanKind::Regular, 0o644, 7),
            b"intact!",
            &mut stream,
        )
        .unwrap();
        write_eoa_marker(&mut stream).unwrap();

        // Gap starts at byte 5120 inside `file_a.bin` and crosses past `file_a.bin`'s padding
        // into `victim.bin` (`missing > total_left` -> EnteredResync).
        let cut = a_payload_start + 5120;
        let missing = u64::try_from(survivor_start - cut).unwrap();
        let dst = tmp.path().join("minor2");
        let mut ext = PaxExtractor::open(
            &dst,
            ExtractOptions {
                mode: ExtractMode::Salvage,
                ..ExtractOptions::default()
            },
        )
        .unwrap();
        ext.write_all(&stream[..cut]).unwrap();
        ext.notify_salvage_gap(Some(missing));
        ext.write_all(&stream[survivor_start..]).unwrap();
        let sum = ext.finish(false).unwrap();
        assert_eq!(sum.errors, 0);
        assert_eq!(fs::read(dst.join("after_gap.txt")).unwrap(), b"intact!");

        let got_a = fs::read(dst.join("file_a.bin")).unwrap();
        assert_eq!(got_a.len(), 10_000);
        assert!(got_a[..5120].iter().all(|&b| b == 0x41));
        assert!(got_a[5120..].iter().all(|&b| b == 0));
        let md_a = fs::symlink_metadata(dst.join("file_a.bin")).unwrap();
        assert_eq!(md_a.permissions().mode() & 0o7777, 0o640);
        assert_eq!(md_a.mtime(), 1_718_400_000);
    }

    #[test]
    fn keep_old_errors_when_only_hardlink_target_parent_is_blocked() {
        let tmp = TempDir::new().unwrap();
        let dst = tmp.path().join("minor1");
        fs::create_dir(&dst).unwrap();
        std::os::unix::fs::symlink("/nonexistent", dst.join("data")).unwrap();

        let mut stream = Vec::new();
        write_entry_bytes(&make_meta(b"data/f", PlanKind::Regular, 0o644, 1), b"x", &mut stream)
            .unwrap();
        let mut hl = make_meta(b"other/h", PlanKind::Hardlink, 0o644, 0);
        hl.link_target = Some(b"data/f".to_vec());
        write_entry_bytes(&hl, &[], &mut stream).unwrap();
        write_entry_bytes(
            &make_meta(b"after.txt", PlanKind::Regular, 0o644, 2),
            b"ok",
            &mut stream,
        )
        .unwrap();
        write_eoa_marker(&mut stream).unwrap();

        let mut ext = PaxExtractor::open(
            &dst,
            ExtractOptions {
                overwrite_policy: OverwritePolicy::KeepOld,
                ..ExtractOptions::default()
            },
        )
        .unwrap();
        ext.write_all(&stream).unwrap();
        let sum = ext.finish(false).unwrap();
        assert_eq!(sum.skipped_entries, 1);
        assert_eq!(sum.errors, 1);
        assert!(!dst.join("other/h").exists());
        assert_eq!(fs::read(dst.join("after.txt")).unwrap(), b"ok");
    }

    #[test]
    fn salvage_skips_unsafe_paths_without_aborting() {
        let tmp = TempDir::new().unwrap();
        let dst_unsafe = tmp.path().join("salv_unsafe");
        let mut s_unsafe = Vec::new();
        append_raw_ustar_file(&mut s_unsafe, b"/etc/abs", b"ignore");
        write_entry_bytes(&make_meta(b"good.txt", PlanKind::Regular, 0o644, 2), b"ok", &mut s_unsafe)
            .unwrap();
        write_eoa_marker(&mut s_unsafe).unwrap();
        let mut ext_u = PaxExtractor::open(
            &dst_unsafe,
            ExtractOptions {
                mode: ExtractMode::Salvage,
                ..ExtractOptions::default()
            },
        )
        .unwrap();
        ext_u.write_all(&s_unsafe).unwrap();
        let sum_u = ext_u.finish(false).unwrap();
        assert_eq!(sum_u.errors, 0);
        assert_eq!(sum_u.skipped_entries, 1);
        assert_eq!(fs::read(dst_unsafe.join("good.txt")).unwrap(), b"ok");
    }

    #[test]
    fn extracts_gnu_sparse_1_0_sparsely_punches_dense_zeros_and_handles_salvage_gap() {
        use crate::pax_codec::{encode_sparse_entry_header, write_block_padding};
        use crate::sparse::{SparseSegment, encode_gnu_sparse_1_0_map};

        let tmp = TempDir::new().unwrap();
        let realsize = 1024 * 1024u64;
        let segs = [
            SparseSegment { offset: 0, len: 4096 },
            SparseSegment { offset: 256 * 1024, len: 8192 },
            SparseSegment { offset: 768 * 1024, len: 4096 },
        ];
        let map = encode_gnu_sparse_1_0_map(&segs, realsize);
        let data0 = vec![0x11u8; 4096];
        let data1 = vec![0x22u8; 8192];
        let data2 = vec![0x33u8; 4096];
        let enc_size = u64::try_from(map.len() + 16_384).unwrap();
        let mut sp_stream = encode_sparse_entry_header(
            &make_meta(b"sp.bin", PlanKind::Regular, 0o640, realsize),
            enc_size,
        )
        .unwrap();
        let data_start = sp_stream.len() + map.len();
        sp_stream.extend_from_slice(&map);
        sp_stream.extend_from_slice(&data0);
        sp_stream.extend_from_slice(&data1);
        sp_stream.extend_from_slice(&data2);
        write_block_padding(enc_size, &mut sp_stream).unwrap();
        write_entry_bytes(&make_meta(b"next.txt", PlanKind::Regular, 0o644, 2), b"ok", &mut sp_stream)
            .unwrap();
        write_eoa_marker(&mut sp_stream).unwrap();

        // 1. Clean GNU.sparse 1.0 extraction produces exact logical bytes and sparse blocks.
        let dst1 = tmp.path().join("sp1");
        let mut ext1 = PaxExtractor::open(&dst1, ExtractOptions::default()).unwrap();
        ext1.write_all(&sp_stream).unwrap();
        ext1.finish(false).unwrap();
        let got = fs::read(dst1.join("sp.bin")).unwrap();
        assert_eq!(got.len(), usize::try_from(realsize).unwrap());
        assert_eq!(&got[..4096], &data0[..]);
        assert!(got[4096..256 * 1024].iter().all(|&b| b == 0));
        assert_eq!(&got[256 * 1024..264 * 1024], &data1[..]);
        assert_eq!(&got[768 * 1024..772 * 1024], &data2[..]);
        let md = fs::symlink_metadata(dst1.join("sp.bin")).unwrap();
        assert!(md.blocks() * 512 < realsize);

        // 2. Salvage gap spanning seg0->seg1 boundary preserves seg1 tail, seg2, and next.txt!
        let dst2 = tmp.path().join("sp_salv");
        let mut ext2 = PaxExtractor::open(
            &dst2,
            ExtractOptions {
                mode: ExtractMode::Salvage,
                ..ExtractOptions::default()
            },
        )
        .unwrap();
        let cut = data_start + 2048; // mid-seg0
        let gap = 4096usize; // drops rest of seg0 (2048) + first 2048 of seg1
        ext2.write_all(&sp_stream[..cut]).unwrap();
        ext2.notify_salvage_gap(Some(gap as u64));
        ext2.write_all(&sp_stream[cut + gap..]).unwrap();
        let sum2 = ext2.finish(false).unwrap();
        assert_eq!(sum2.errors, 0);
        let got2 = fs::read(dst2.join("sp.bin")).unwrap();
        assert_eq!(got2.len(), usize::try_from(realsize).unwrap());
        assert!(got2[..2048].iter().all(|&b| b == 0x11));
        assert!(got2[2048..258 * 1024].iter().all(|&b| b == 0));
        assert!(got2[258 * 1024..264 * 1024].iter().all(|&b| b == 0x22));
        assert_eq!(&got2[768 * 1024..772 * 1024], &data2[..]);
        assert_eq!(fs::read(dst2.join("next.txt")).unwrap(), b"ok");

        // 3. Extract-side PunchZeroRuns turns a dense 1 MiB zero-filled file sparse across 3584B chunks.
        let mut dense_buf = vec![0u8; 1024 * 1024];
        dense_buf[0..4096].fill(0x7A);
        dense_buf[512 * 1024..516 * 1024].fill(0x8B);
        let mut dense_tar = Vec::new();
        write_entry_bytes(
            &make_meta(b"dense.bin", PlanKind::Regular, 0o644, 1024 * 1024),
            &dense_buf,
            &mut dense_tar,
        )
        .unwrap();
        write_eoa_marker(&mut dense_tar).unwrap();
        let dst3 = tmp.path().join("punch");
        let mut ext3 = PaxExtractor::open(
            &dst3,
            ExtractOptions {
                sparse_extract: SparseExtractPolicy::PunchZeroRuns,
                ..ExtractOptions::default()
            },
        )
        .unwrap();
        for chunk in dense_tar.chunks(3584) {
            ext3.write_all(chunk).unwrap();
        }
        ext3.finish(false).unwrap();
        assert_eq!(fs::read(dst3.join("dense.bin")).unwrap(), dense_buf);
        assert!(fs::symlink_metadata(dst3.join("dense.bin")).unwrap().blocks() * 512 < 1024 * 1024);
    }

    #[test]
    fn extract_salvage_sparse_map_gap_and_coalesced_hole_punching() {
        use crate::pax_codec::{encode_sparse_entry_header, write_block_padding};
        use crate::sparse::{SparseSegment, encode_gnu_sparse_1_0_map};

        let tmp = TempDir::new().unwrap();
        let realsize = 512 * 1024u64;
        let segs = [SparseSegment { offset: 0, len: 4096 }];
        let map = encode_gnu_sparse_1_0_map(&segs, realsize);
        let data = vec![0x42u8; 4096];
        let enc_size = u64::try_from(map.len() + data.len()).unwrap();
        let hdr = encode_sparse_entry_header(
            &make_meta(b"vm/lost_map.img", PlanKind::Regular, 0o640, realsize),
            enc_size,
        )
        .unwrap();
        let mut tail = Vec::new();
        write_entry_bytes(&make_meta(b"after.txt", PlanKind::Regular, 0o644, 2), b"ok", &mut tail)
            .unwrap();
        write_eoa_marker(&mut tail).unwrap();

        // 1. Gap during SparseMap skips vm/lost_map.img cleanly and recovers after.txt.
        let dst1 = tmp.path().join("map_gap");
        let mut ext1 = PaxExtractor::open(
            &dst1,
            ExtractOptions {
                mode: ExtractMode::Salvage,
                ..ExtractOptions::default()
            },
        )
        .unwrap();
        ext1.write_all(&hdr).unwrap();
        ext1.write_all(&map[..100]).unwrap();
        ext1.notify_salvage_gap(Some(4096));
        ext1.write_all(&tail).unwrap();
        let sum1 = ext1.finish(false).unwrap();
        assert_eq!(sum1.errors, 0);
        assert!(!dst1.join("vm/lost_map.img").exists());
        assert_eq!(fs::read(dst1.join("after.txt")).unwrap(), b"ok");

        // 2. Salvage stop mid-map finishes cleanly without creating partial file.
        let dst2 = tmp.path().join("map_eof");
        let mut ext2 = PaxExtractor::open(
            &dst2,
            ExtractOptions {
                mode: ExtractMode::Salvage,
                ..ExtractOptions::default()
            },
        )
        .unwrap();
        ext2.write_all(&hdr).unwrap();
        ext2.write_all(&map[..64]).unwrap();
        let sum2 = ext2.finish(true).unwrap();
        assert_eq!(sum2.errors, 0);
        assert!(!dst2.join("vm/lost_map.img").exists());

        // 3. Coalesced non-zero runs + mixed holes in PunchZeroRuns across odd 13,000B chunks.
        let mut mixed = vec![0u8; 224 * 1024];
        for (i, b) in mixed[0..20 * 1024].iter_mut().enumerate() {
            *b = u8::try_from((i % 251) + 1).unwrap();
        }
        // [20 KiB .. 148 KiB]: 128 KiB hole
        for (i, b) in mixed[148 * 1024..160 * 1024].iter_mut().enumerate() {
            *b = u8::try_from((i % 199) + 1).unwrap();
        }
        // [160 KiB .. 224 KiB]: 64 KiB trailing hole
        let mut tar_buf = Vec::new();
        write_entry_bytes(
            &make_meta(
                b"mixed.bin",
                PlanKind::Regular,
                0o644,
                u64::try_from(mixed.len()).unwrap(),
            ),
            &mixed,
            &mut tar_buf,
        )
        .unwrap();
        write_block_padding(0, &mut tar_buf).unwrap();
        write_eoa_marker(&mut tar_buf).unwrap();

        let dst3 = tmp.path().join("coalesced");
        let mut ext3 = PaxExtractor::open(
            &dst3,
            ExtractOptions {
                sparse_extract: SparseExtractPolicy::PunchZeroRuns,
                ..ExtractOptions::default()
            },
        )
        .unwrap();
        for chunk in tar_buf.chunks(13_000) {
            ext3.write_all(chunk).unwrap();
        }
        ext3.finish(false).unwrap();
        assert_eq!(fs::read(dst3.join("mixed.bin")).unwrap(), mixed);
        assert!(
            fs::symlink_metadata(dst3.join("mixed.bin")).unwrap().blocks() * 512
                < u64::try_from(mixed.len()).unwrap()
        );
    }
}
