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
use std::io::{self, Write};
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
use crate::pax_decode::{PaxDecodeError, PaxDecodeSink, PaxStreamDecoder};

/// Maximum simultaneously open directory fds inside [`remove_dir_tree_nofollow`] so deeply
/// nested directory trees never hit `EMFILE` even under tight `RLIMIT_NOFILE` (n1).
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

/// Configuration for [`PaxExtractor`].
#[derive(Debug, Clone)]
pub struct ExtractOptions {
    pub mode: ExtractMode,
    pub owner_policy: OwnerRestorePolicy,
    pub device_policy: DevicePolicy,
    pub symlink_policy: SymlinkPolicy,
    pub overwrite_policy: OverwritePolicy,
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
/// within the extraction root even in the presence of other symlinks (M2).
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

/// Compact NUL-separated key encoding for `deferred_dirs` (m5: one allocation per directory).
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
        Some(libc::ENOSPC | libc::EDQUOT | libc::EIO | libc::EROFS | libc::EXDEV)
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
    root_dev: u64,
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
    fn new(root_fd: OwnedFd, root_dev: u64, root_existed: bool, opts: ExtractOptions) -> Self {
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
            root_dev,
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

    fn warn(&mut self, msg: &str) {
        self.summary.warnings += 1;
        write_diagnostic(&format!("{}: warning: {msg}", self.opts.log_label));
    }

    /// Record a per-entry non-fatal OS error and keep extracting remaining entries (M4(b) option 1).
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
    /// permissions (such as pre-existing `0311` or `0000` directories — m4) on `EACCES`.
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
            if let Err(e) = remove_dir_tree_nofollow(parent_fd, leaf, self.root_dev) {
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
            // Preserve pre-existing root permissions under --keep-old-files (n3).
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
            return Err(format!("cannot extract regular file onto root '{path_disp}'"));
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
            return Err(format!("cannot extract symlink onto root '{path_disp}'"));
        };
        let target = meta
            .link_target
            .as_deref()
            .ok_or_else(|| format!("symlink '{path_disp}' missing target"))?;
        if self.opts.symlink_policy == SymlinkPolicy::RejectUnsafe
            && !is_symlink_target_within_root(components, target)
        {
            return Err(format!(
                "unsafe symlink '{path_disp}' -> '{}': target escapes extraction root",
                escape_bytes_for_diagnostic(target)
            ));
        }
        let ctarget = CString::new(target)
            .map_err(|_| format!("symlink '{path_disp}' target contains NUL byte"))?;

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

    fn handle_hardlink(
        &mut self,
        meta: &PaxEntryMeta,
        components: &[CString],
        path_disp: &str,
    ) -> Result<(), String> {
        let Some((leaf, parents)) = components.split_last() else {
            return Err(format!("cannot extract hardlink onto root '{path_disp}'"));
        };
        let raw_target = meta
            .link_target
            .as_deref()
            .ok_or_else(|| format!("hardlink '{path_disp}' missing target"))?;
        let target_parts = validate_relative_components(raw_target).map_err(|e| e.to_string())?;
        let Some((target_leaf, target_parents)) = target_parts.split_last() else {
            return Err(format!(
                "hardlink '{path_disp}' target cannot be root directory"
            ));
        };
        let target_disp = escape_bytes_for_diagnostic(raw_target);
        let target_dir_fd = match self.open_existing_dir(target_parents) {
            Ok(fd) => fd,
            Err(e) => {
                // ELOOP / ENOTDIR on target path indicates a symlink traversal attempt -> fatal!
                if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
                    return Err(format!(
                        "unsafe hardlink target '{target_disp}' for '{path_disp}': {e}"
                    ));
                }
                self.handle_os_err(
                    &format!("hardlink target dir '{target_disp}' for '{path_disp}'"),
                    &e,
                )?;
                return Ok(());
            }
        };
        let target_st = match fstatat_nofollow(target_dir_fd.as_raw_fd(), target_leaf) {
            Ok(st) => st,
            Err(e) => {
                self.handle_os_err(
                    &format!("hardlink target '{target_disp}' for '{path_disp}'"),
                    &e,
                )?;
                return Ok(());
            }
        };
        if (target_st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
            return Err(format!(
                "hardlink '{path_disp}' cannot target directory '{target_disp}'"
            ));
        }

        // M2: re-check symlink target safety from the new hardlink's depth when targeting a symlink.
        if self.opts.symlink_policy == SymlinkPolicy::RejectUnsafe
            && (target_st.st_mode & libc::S_IFMT) == libc::S_IFLNK
        {
            let link_bytes = readlinkat_entry(target_dir_fd.as_raw_fd(), target_leaf)
                .map_err(|e| format!("readlink '{target_disp}': {e}"))?;
            if !is_symlink_target_within_root(components, &link_bytes) {
                return Err(format!(
                    "unsafe hardlink '{path_disp}' to symlink '{target_disp}': target '{}' escapes extraction root from new location",
                    escape_bytes_for_diagnostic(&link_bytes)
                ));
            }
        }

        // n2: hardlink pointing to itself preserves the existing file (matching GNU tar).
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
            return Err(format!("cannot extract special file onto root '{path_disp}'"));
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

        let target_mode = u32::from(meta.mode) & self.mode_mask;
        let create_res = match meta.kind {
            PlanKind::Fifo => mkfifoat_entry(parent_fd.as_raw_fd(), leaf, target_mode),
            PlanKind::CharDevice | PlanKind::BlockDevice => {
                let rdev = meta
                    .rdev
                    .ok_or_else(|| format!("device '{path_disp}' missing major/minor"))?;
                mknodat_device(
                    parent_fd.as_raw_fd(),
                    leaf,
                    meta.kind == PlanKind::BlockDevice,
                    target_mode,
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
        }
        // m3: fchmodat(..., AT_SYMLINK_NOFOLLOW) prevents any symlink-swap TOCTOU race.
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
    /// Never stops on the first directory error (M4(a)) so every remaining directory's mode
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
            if meta.explicit
                && let Err(e) = fchown_fd(dir_fd.as_raw_fd(), meta.uid, meta.gid)
            {
                self.record_entry_error(&format!("fchown dir '{label}': {e}"));
            }
            if let Err(e) = fchmod_fd(dir_fd.as_raw_fd(), meta.mode) {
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
        if meta.kind != PlanKind::Directory && meta.path.ends_with(b"/") {
            return Err(ExtractError::UnsafePath {
                path: escape_bytes_for_diagnostic(&meta.path),
                reason: "non-directory path cannot end with '/'",
            }
            .to_string());
        }
        let components = validate_relative_components(&meta.path).map_err(|e| e.to_string())?;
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
                file, path_disp, ..
            } => {
                file.write_all(data)
                    .map_err(|e| format!("write '{path_disp}': {e}"))?;
                let n = u64::try_from(data.len()).expect("usize fits in u64");
                self.summary.bytes_written = self.summary.bytes_written.saturating_add(n);
                if let Some(ref c) = self.opts.progress_bytes {
                    c.fetch_add(n, Ordering::Relaxed);
                }
                Ok(())
            }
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
            } => {
                if let Err(e) = file.flush() {
                    return Err(format!("flush '{path_disp}': {e}"));
                }
                let (uid, gid) = self.resolve_owner(&meta);
                if let Err(e) = fchown_fd(file.as_raw_fd(), uid, gid) {
                    self.handle_os_err(&format!("fchown '{path_disp}'"), &e)?;
                }
                let target_mode = u32::from(meta.mode) & self.mode_mask;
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
/// - Bounded open fd count (`<= MAX_OPEN_REMOVE_FDS`, preventing `EMFILE` on 1500+ deep trees — n1).
/// - Refuses to cross filesystem mount points (`st_dev != expected_dev` -> `EXDEV` — m2).
fn remove_dir_tree_nofollow(parent_fd: RawFd, name: &CStr, expected_dev: u64) -> io::Result<()> {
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
        let root_dev = fstat_fd(root_fd.as_raw_fd())
            .map_err(|source| ExtractError::Fs {
                op: "stat target directory",
                path: disp.clone(),
                source,
            })?
            .st_dev;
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
            sink: ExtractSink::new(root_fd, root_dev, root_existed, opts),
            fatal_error: None,
            finalized: false,
        })
    }

    /// Notify the extractor that a damaged frame was skipped in `--salvage` mode (M3).
    ///
    /// Closes any active partially-written regular file (naming it on stderr) and instructs
    /// the decoder to scan forward in 512-byte steps for the next valid tar header.
    pub fn notify_salvage_gap(&mut self) {
        if let Some(ActiveFile::Writing {
            mut file,
            path_disp,
            ..
        }) = self.sink.active_file.take()
        {
            let _ = file.flush();
            drop(file);
            self.sink.warn(&format!(
                "salvage gap interrupted '{path_disp}' (file is incomplete/corrupt); resyncing to next tar header"
            ));
        } else {
            self.sink.active_file = None;
            self.sink
                .warn("salvage gap in PAX stream; resyncing to next tar header");
        }
        self.decoder.enter_salvage_resync();
    }

    /// Finalize the PAX stream and apply deferred bottom-up directory permissions and timestamps.
    ///
    /// Always runs best-effort directory finalization even if an earlier fatal error occurred
    /// (M4(a)). Pass `allow_truncated_eof = true` only for interrupted `--salvage` runs.
    pub fn finish(mut self, allow_truncated_eof: bool) -> Result<ExtractSummary, ExtractError> {
        let mut decode_err = None;
        if self.fatal_error.is_none() {
            if allow_truncated_eof {
                if let Err(err) = self.decoder.finish() {
                    self.sink
                        .warn(&format!("incomplete PAX stream on salvage stop: {err}"));
                }
                if let Some(ActiveFile::Writing {
                    mut file,
                    path_disp,
                    ..
                }) = self.sink.active_file.take()
                {
                    let _ = file.flush();
                    self.sink.warn(&format!(
                        "salvage stopped mid-file '{path_disp}' (file is truncated)"
                    ));
                }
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
    fn blocks_symlink_traversal_parent_escape_m2_bypasses_and_unsafe_symlinks() {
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

        // 2. M2 bypass 1: `s -> .` + `t -> s/..` MUST be rejected under RejectUnsafe.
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

        // 3. M2 bypass 2: hardlink at root targeting `a/b/l -> ../../x` MUST be rejected.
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

        // 1. m7: bottom-up finalize order (`0000` outer dir wrapping `0555` inner dir + `0444` file).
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

        // 2. m7: purge_deferred_under when directory `sub` is later replaced by regular file `sub`.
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

        // 3. m7: non-zero trailing garbage after EOA MUST fail.
        let mut s_garbage = s_purge;
        s_garbage.extend_from_slice(b"GARBAGE");
        let mut ext_g = PaxExtractor::open(&tmp.path().join("garb"), ExtractOptions::default())
            .unwrap();
        assert!(ext_g.write_all(&s_garbage).is_err());

        // 4. M4(a): pre-existing 0555 dir is STILL restored to 0555 even when extraction aborts!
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

        // m4 (0311 pre-existing dir), n2 (self-hardlink), n3 (--keep-old-files on `.`).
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

        // n3: --keep-old-files must NOT modify existing root `.` permissions (stays 0755, not 0711).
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

        // M4(b): non-fatal per-entry error (missing hardlink target) records error and continues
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
}
