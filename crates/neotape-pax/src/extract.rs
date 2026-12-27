//! Safe POSIX PAX filesystem extractor anchored at a target root directory fd.
//!
//! All path traversal uses `openat(..., O_NOFOLLOW | O_DIRECTORY)` via [`crate::extract_sys`],
//! guaranteeing extraction never escapes the target directory or writes through symlinks.
//! Directory modes (including `0555` / `0000`) and nanosecond `mtime` values are finalized
//! bottom-up in post-order at [`PaxExtractor::finish`].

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
    current_euid, fchmod_fd, fchmodat_special, fchown_fd, fchownat_nofollow, fstat_fd,
    fstatat_nofollow, futimens_fd, linkat_entry, list_dir_fd_names, lookup_gid_by_name,
    lookup_uid_by_name, mkdirat_dir, mkfifoat_entry, mknodat_device, open_dir_nofollow,
    open_new_file_excl, open_root_dir, symlinkat_entry, unlinkat_entry, utimensat_nofollow,
};
use crate::pax_codec::PaxEntryMeta;
use crate::pax_decode::{PaxDecodeError, PaxDecodeSink, PaxStreamDecoder};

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
    /// Reject symlinks whose target is absolute or lexically escapes the extraction root.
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

/// Configuration for [`PaxExtractor`].
#[derive(Debug, Clone)]
pub struct ExtractOptions {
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

/// Check whether a symlink at `symlink_components` pointing to `target` stays lexically
/// within the extraction root (no leading `/` and never ascending above depth 0).
#[must_use]
pub fn is_symlink_target_within_root(symlink_components: &[CString], target: &[u8]) -> bool {
    if target.is_empty() || target[0] == b'/' || target.contains(&0) {
        return false;
    }
    let mut depth = symlink_components.len().saturating_sub(1);
    for seg in target.split(|&b| b == b'/') {
        if seg.is_empty() || seg == b"." {
            continue;
        }
        if seg == b".." {
            if depth == 0 {
                return false;
            }
            depth -= 1;
        } else {
            depth += 1;
        }
    }
    true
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
    opts: ExtractOptions,
    restore_owner: bool,
    mode_mask: u32,
    active_file: Option<ActiveFile>,
    deferred_dirs: HashMap<Vec<CString>, DeferredDirMeta>,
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
    fn new(root_fd: OwnedFd, opts: ExtractOptions) -> Self {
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

    fn ensure_dir_writable(&mut self, fd: RawFd, key: &[CString]) -> Result<(), String> {
        let st = fstat_fd(fd).map_err(|e| format!("fstat directory: {e}"))?;
        let cur_mode = st.st_mode & 0o7777;
        if cur_mode & 0o700 != 0o700 {
            match fchmod_fd(fd, cur_mode | 0o700) {
                Ok(()) => {
                    // Preserve the original mode/mtime if no explicit archive directory entry
                    // overrides it.
                    let orig_mtime = PlanTimestamp {
                        sec: st.st_mtime,
                        nsec: u32::try_from(st.st_mtime_nsec).unwrap_or(0),
                    };
                    self.deferred_dirs
                        .entry(key.to_vec())
                        .or_insert(DeferredDirMeta {
                            mode: cur_mode,
                            mtime: Some(orig_mtime),
                            uid: None,
                            gid: None,
                            explicit: false,
                        });
                }
                Err(e) if e.raw_os_error() == Some(libc::EPERM) => {
                    // Directory may be owned by another user while group/world-writable; let
                    // subsequent child creation determine actual access.
                }
                Err(e) => return Err(format!("chmod directory writable: {e}")),
            }
        }
        Ok(())
    }

    /// Walk `parents` from `root_fd` using `O_NOFOLLOW`, creating missing directories and
    /// ensuring each directory is owner-writable for child creation.
    ///
    /// Returns `Ok(None)` only when `keep_old_files` is enabled and a non-directory blocks
    /// one of the parent components.
    fn ensure_parent_dirs(&mut self, parents: &[CString]) -> Result<Option<OwnedFd>, String> {
        let mut cur_fd: Option<OwnedFd> = None;
        let mut prefix: Vec<CString> = Vec::with_capacity(parents.len());

        // Ensure root itself is writable if needed when creating direct children.
        if !parents.is_empty() {
            self.ensure_dir_writable(self.root_fd.as_raw_fd(), &[])?;
        }

        for seg in parents {
            let parent_raw = cur_fd.as_ref().map_or(self.root_fd.as_raw_fd(), AsRawFd::as_raw_fd);
            prefix.push(seg.clone());
            let next_fd = match open_dir_nofollow(parent_raw, seg) {
                Ok(fd) => fd,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    mkdirat_dir(parent_raw, seg, 0o755)
                        .map_err(|err| format!("mkdir '{}': {err}", format_components(&prefix)))?;
                    open_dir_nofollow(parent_raw, seg)
                        .map_err(|err| format!("open dir '{}': {err}", format_components(&prefix)))?
                }
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::ENOTDIR | libc::ELOOP)
                    ) =>
                {
                    if self.opts.overwrite_policy == OverwritePolicy::KeepOld {
                        return Ok(None);
                    }
                    unlinkat_entry(parent_raw, seg, false).map_err(|err| {
                        format!(
                            "replace non-directory '{}': {err}",
                            format_components(&prefix)
                        )
                    })?;
                    mkdirat_dir(parent_raw, seg, 0o755)
                        .map_err(|err| format!("mkdir '{}': {err}", format_components(&prefix)))?;
                    open_dir_nofollow(parent_raw, seg)
                        .map_err(|err| format!("open dir '{}': {err}", format_components(&prefix)))?
                }
                Err(e) => {
                    return Err(format!("open dir '{}': {e}", format_components(&prefix)));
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
    fn open_existing_dir(&self, parents: &[CString]) -> Result<OwnedFd, String> {
        let mut cur_fd = open_dir_nofollow(self.root_fd.as_raw_fd(), c".")
            .map_err(|e| format!("open extraction root: {e}"))?;
        let mut prefix = Vec::with_capacity(parents.len());
        for seg in parents {
            prefix.push(seg.clone());
            cur_fd = open_dir_nofollow(cur_fd.as_raw_fd(), seg)
                .map_err(|e| format!("open dir '{}': {e}", format_components(&prefix)))?;
        }
        Ok(cur_fd)
    }

    fn purge_deferred_under(&mut self, prefix: &[CString]) {
        self.deferred_dirs
            .retain(|k, _| !(k.len() >= prefix.len() && k[..prefix.len()] == *prefix));
    }

    /// Safely remove an existing non-directory or directory tree at `(parent_fd, leaf)`
    /// without ever following symlinks.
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
                return Err(format!(
                    "stat '{}': {e}",
                    format_components(full_components)
                ));
            }
        };
        if self.opts.overwrite_policy == OverwritePolicy::KeepOld {
            return Ok(true);
        }
        if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
            remove_dir_tree_nofollow(parent_fd, leaf)
                .map_err(|e| format!("remove dir '{}': {e}", format_components(full_components)))?;
            self.purge_deferred_under(full_components);
        } else {
            unlinkat_entry(parent_fd, leaf, false).map_err(|e| {
                format!("unlink '{}': {e}", format_components(full_components))
            })?;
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
            // Explicit `.` entry updates the extraction root's deferred metadata.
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
            self.summary.skipped_entries += 1;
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
                let dir_fd = open_dir_nofollow(parent_fd.as_raw_fd(), leaf)
                    .map_err(|e| format!("open dir '{path_disp}': {e}"))?;
                self.ensure_dir_writable(dir_fd.as_raw_fd(), components)?;
            }
            Ok(_) => {
                if self.opts.overwrite_policy == OverwritePolicy::KeepOld {
                    self.summary.skipped_entries += 1;
                    return Ok(());
                }
                unlinkat_entry(parent_fd.as_raw_fd(), leaf, false)
                    .map_err(|e| format!("unlink '{path_disp}': {e}"))?;
                mkdirat_dir(parent_fd.as_raw_fd(), leaf, 0o700)
                    .map_err(|e| format!("mkdir '{path_disp}': {e}"))?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                mkdirat_dir(parent_fd.as_raw_fd(), leaf, 0o700)
                    .map_err(|err| format!("mkdir '{path_disp}': {err}"))?;
            }
            Err(e) => return Err(format!("stat '{path_disp}': {e}")),
        }

        self.deferred_dirs.insert(
            components.to_vec(),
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
            self.summary.skipped_entries += 1;
            self.active_file = Some(ActiveFile::Skipping);
            return Ok(());
        };
        if parents.is_empty() {
            self.ensure_dir_writable(self.root_fd.as_raw_fd(), &[])?;
        }
        let skipped = self.remove_existing_if_present(parent_fd.as_raw_fd(), leaf, components)?;
        if skipped {
            self.summary.skipped_entries += 1;
            self.active_file = Some(ActiveFile::Skipping);
            return Ok(());
        }
        // Create as 0600 so restricted files are never briefly exposed under a looser umask
        // and read-only files (0444) remain writable until `end_file` applies final mode.
        let file = open_new_file_excl(parent_fd.as_raw_fd(), leaf, 0o600)
            .map_err(|e| format!("create '{path_disp}': {e}"))?;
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
            self.summary.skipped_entries += 1;
            return Ok(());
        };
        if parents.is_empty() {
            self.ensure_dir_writable(self.root_fd.as_raw_fd(), &[])?;
        }
        if self.remove_existing_if_present(parent_fd.as_raw_fd(), leaf, components)? {
            self.summary.skipped_entries += 1;
            return Ok(());
        }
        symlinkat_entry(&ctarget, parent_fd.as_raw_fd(), leaf)
            .map_err(|e| format!("symlink '{path_disp}': {e}"))?;

        let (uid, gid) = self.resolve_owner(meta);
        if let Err(e) = fchownat_nofollow(parent_fd.as_raw_fd(), leaf, uid, gid) {
            return Err(format!("lchown '{path_disp}': {e}"));
        }
        if let Some(mtime) = meta.mtime
            && let Err(e) = utimensat_nofollow(parent_fd.as_raw_fd(), leaf, mtime)
        {
            return Err(format!("lutimens '{path_disp}': {e}"));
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
        let target_dir_fd = self.open_existing_dir(target_parents)?;
        let target_st = fstatat_nofollow(target_dir_fd.as_raw_fd(), target_leaf).map_err(|e| {
            format!(
                "hardlink target '{}' for '{path_disp}': {e}",
                escape_bytes_for_diagnostic(raw_target)
            )
        })?;
        if (target_st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
            return Err(format!(
                "hardlink '{path_disp}' cannot target directory '{}'",
                escape_bytes_for_diagnostic(raw_target)
            ));
        }

        let Some(dest_dir_fd) = self.ensure_parent_dirs(parents)? else {
            self.summary.skipped_entries += 1;
            return Ok(());
        };
        if parents.is_empty() {
            self.ensure_dir_writable(self.root_fd.as_raw_fd(), &[])?;
        }
        if self.remove_existing_if_present(dest_dir_fd.as_raw_fd(), leaf, components)? {
            self.summary.skipped_entries += 1;
            return Ok(());
        }
        linkat_entry(
            target_dir_fd.as_raw_fd(),
            target_leaf,
            dest_dir_fd.as_raw_fd(),
            leaf,
        )
        .map_err(|e| format!("hardlink '{path_disp}': {e}"))?;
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
            self.summary.skipped_entries += 1;
            return Ok(());
        };
        if parents.is_empty() {
            self.ensure_dir_writable(self.root_fd.as_raw_fd(), &[])?;
        }
        if self.remove_existing_if_present(parent_fd.as_raw_fd(), leaf, components)? {
            self.summary.skipped_entries += 1;
            return Ok(());
        }

        let target_mode = u32::from(meta.mode) & self.mode_mask;
        match meta.kind {
            PlanKind::Fifo => {
                mkfifoat_entry(parent_fd.as_raw_fd(), leaf, target_mode)
                    .map_err(|e| format!("mkfifo '{path_disp}': {e}"))?;
            }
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
                .map_err(|e| format!("mknod '{path_disp}': {e}"))?;
            }
            _ => unreachable!("guarded by caller"),
        }

        let (uid, gid) = self.resolve_owner(meta);
        if let Err(e) = fchownat_nofollow(parent_fd.as_raw_fd(), leaf, uid, gid) {
            return Err(format!("chown '{path_disp}': {e}"));
        }
        let st = fstatat_nofollow(parent_fd.as_raw_fd(), leaf)
            .map_err(|e| format!("stat '{path_disp}': {e}"))?;
        let ftype = st.st_mode & libc::S_IFMT;
        if matches!(ftype, libc::S_IFIFO | libc::S_IFCHR | libc::S_IFBLK) {
            fchmodat_special(parent_fd.as_raw_fd(), leaf, target_mode)
                .map_err(|e| format!("chmod '{path_disp}': {e}"))?;
        }
        if let Some(mtime) = meta.mtime
            && let Err(e) = utimensat_nofollow(parent_fd.as_raw_fd(), leaf, mtime)
        {
            return Err(format!("utimens '{path_disp}': {e}"));
        }
        self.log_extracted(meta, path_disp);
        self.bump_entry_count();
        Ok(())
    }

    fn finalize_deferred_dirs(&mut self, lenient_missing: bool) -> Result<(), String> {
        let mut dirs: Vec<(Vec<CString>, DeferredDirMeta)> = self.deferred_dirs.drain().collect();
        // Apply deepest subdirectories first so restrictive parent modes (e.g. 0555 or 0000)
        // never block opening or updating children.
        dirs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| b.0.cmp(&a.0)));

        for (components, meta) in dirs {
            let dir_fd = if components.is_empty() {
                open_dir_nofollow(self.root_fd.as_raw_fd(), c".")
                    .map_err(|e| format!("open extraction root for finalize: {e}"))?
            } else {
                match self.open_existing_dir(&components) {
                    Ok(fd) => fd,
                    Err(_) if lenient_missing => continue,
                    Err(e) => return Err(e),
                }
            };
            let label = if components.is_empty() {
                ".".to_owned()
            } else {
                format_components(&components)
            };
            if meta.explicit {
                fchown_fd(dir_fd.as_raw_fd(), meta.uid, meta.gid)
                    .map_err(|e| format!("fchown dir '{label}': {e}"))?;
            }
            // Apply final mtime BEFORE fchmod in case final mode is 0000/0555, though futimens
            // operates on the open fd either way; fchown MUST precede fchmod so kernel does not
            // clear special bits after fchmod.
            fchmod_fd(dir_fd.as_raw_fd(), meta.mode)
                .map_err(|e| format!("fchmod dir '{label}': {e}"))?;
            if let Some(mtime) = meta.mtime {
                futimens_fd(dir_fd.as_raw_fd(), mtime)
                    .map_err(|e| format!("futimens dir '{label}': {e}"))?;
            }
        }
        Ok(())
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
                file.flush()
                    .map_err(|e| format!("flush '{path_disp}': {e}"))?;
                let (uid, gid) = self.resolve_owner(&meta);
                fchown_fd(file.as_raw_fd(), uid, gid)
                    .map_err(|e| format!("fchown '{path_disp}': {e}"))?;
                let target_mode = u32::from(meta.mode) & self.mode_mask;
                fchmod_fd(file.as_raw_fd(), target_mode)
                    .map_err(|e| format!("fchmod '{path_disp}': {e}"))?;
                if let Some(mtime) = meta.mtime {
                    futimens_fd(file.as_raw_fd(), mtime)
                        .map_err(|e| format!("futimens '{path_disp}': {e}"))?;
                }
                drop(file);
                self.log_extracted(&meta, &path_disp);
                self.bump_entry_count();
                Ok(())
            }
        }
    }
}

/// Iteratively remove a directory tree under `(parent_fd, name)` using `O_NOFOLLOW` fds only
/// (bounded call stack regardless of directory nesting depth).
fn remove_dir_tree_nofollow(parent_fd: RawFd, name: &CStr) -> io::Result<()> {
    struct Frame {
        fd: OwnedFd,
        name: CString,
        children: Vec<CString>,
    }

    let first_fd = open_dir_nofollow(parent_fd, name)?;
    make_fd_owner_rwx(first_fd.as_raw_fd())?;
    let first_children = list_dir_fd_names(first_fd.as_raw_fd())?;
    let mut stack = vec![Frame {
        fd: first_fd,
        name: name.to_owned(),
        children: first_children,
    }];

    while let Some(top) = stack.last_mut() {
        if let Some(child) = top.children.pop() {
            let st = fstatat_nofollow(top.fd.as_raw_fd(), &child)?;
            if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
                let child_fd = open_dir_nofollow(top.fd.as_raw_fd(), &child)?;
                make_fd_owner_rwx(child_fd.as_raw_fd())?;
                let grand = list_dir_fd_names(child_fd.as_raw_fd())?;
                stack.push(Frame {
                    fd: child_fd,
                    name: child,
                    children: grand,
                });
            } else {
                unlinkat_entry(top.fd.as_raw_fd(), &child, false)?;
            }
        } else {
            let finished = stack.pop().expect("non-empty");
            drop(finished.fd);
            let dir_parent = stack.last().map_or(parent_fd, |f| f.fd.as_raw_fd());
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
/// and timestamps in bottom-up order.
#[derive(Debug)]
pub struct PaxExtractor {
    decoder: PaxStreamDecoder,
    sink: ExtractSink,
    fatal_error: Option<String>,
}

impl PaxExtractor {
    /// Open or create `target_dir` and prepare a sandboxed extractor anchored at its fd.
    pub fn open(target_dir: &Path, opts: ExtractOptions) -> Result<Self, ExtractError> {
        let disp = escape_bytes_for_diagnostic(target_dir.as_os_str().as_bytes_unix());
        if !target_dir.exists() {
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
        Ok(Self {
            decoder: PaxStreamDecoder::new(),
            sink: ExtractSink::new(root_fd, opts),
            fatal_error: None,
        })
    }

    /// Finalize the PAX stream and apply deferred bottom-up directory permissions and timestamps.
    ///
    /// Pass `allow_truncated_eof = true` only for interrupted `--salvage` runs so already-extracted
    /// directories still have their modes and timestamps restored cleanly.
    pub fn finish(mut self, allow_truncated_eof: bool) -> Result<ExtractSummary, ExtractError> {
        if let Some(err) = self.fatal_error {
            return Err(ExtractError::Other(err));
        }
        if allow_truncated_eof {
            if let Err(err) = self.decoder.finish() {
                self.sink
                    .warn(&format!("incomplete PAX stream on salvage stop: {err}"));
            }
            if let Some(ActiveFile::Writing { mut file, .. }) = self.sink.active_file.take() {
                let _ = file.flush();
            }
        } else {
            self.decoder.finish()?;
        }
        self.sink
            .finalize_deferred_dirs(allow_truncated_eof)
            .map_err(ExtractError::Other)?;
        self.sink.summary.saw_eoa = self.decoder.saw_eoa();
        Ok(self.sink.summary)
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
        // Read-only 0555 dir containing a 0444 file and a hardlink + opaque filename + symlink + FIFO.
        let mut ro_dir = make_meta(b"ro_dir", PlanKind::Directory, 0o1555, 0);
        ro_dir.mtime = Some(PlanTimestamp {
            sec: 1_700_000_123,
            nsec: 250_000_000,
        });
        write_entry_bytes(&ro_dir, &[], &mut stream).unwrap();

        let mut f1 = make_meta(b"ro_dir/secret.bin", PlanKind::Regular, 0o4444, 11);
        // Setuid 04000 must be stripped by default -> 0444.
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
        // Feed in odd 73-byte slices to stress chunking.
        for chunk in stream.chunks(73) {
            ext.write_all(chunk).unwrap();
        }
        let sum = ext.finish(false).unwrap();
        assert!(sum.saw_eoa);
        assert_eq!(sum.entries_extracted, 6);
        assert_eq!(sum.skipped_entries, 1); // device node skipped by default
        assert_eq!(sum.warnings, 1);
        assert_eq!(sum.bytes_written, 14);

        // Verify read-only sticky dir mode (0o1555) and exact mtime were restored post-order!
        let ro_path = target.join("ro_dir");
        let ro_meta = fs::symlink_metadata(&ro_path).unwrap();
        assert_eq!(ro_meta.permissions().mode() & 0o7777, 0o1555);
        assert_eq!(ro_meta.mtime(), 1_700_000_123);
        assert_eq!(ro_meta.mtime_nsec(), 250_000_000);

        // Restore write bit temporarily only for cleanup at end of test; verify children first.
        let s_meta = fs::symlink_metadata(ro_path.join("secret.bin")).unwrap();
        assert_eq!(s_meta.permissions().mode() & 0o7777, 0o0444); // setuid stripped!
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

        // Restore writable dir before TempDir drop.
        fs::set_permissions(&ro_path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn blocks_symlink_traversal_parent_escape_absolute_and_unsafe_symlinks() {
        let tmp = TempDir::new().unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let outside_victim = outside.join("victim.txt");
        fs::write(&outside_victim, b"untouched").unwrap();

        // 1. Symlink in archive followed by child entry through that symlink MUST NOT write outside:
        //    our O_NOFOLLOW replaces the symlink with a real directory inside target!
        let target1 = tmp.path().join("t1");
        let mut s1 = Vec::new();
        let mut sym = make_meta(b"escape", PlanKind::Symlink, 0o777, 0);
        sym.link_target = Some(outside.as_os_str().as_bytes().to_vec());
        write_entry_bytes(&sym, &[], &mut s1).unwrap();
        let payload = make_meta(b"escape/victim.txt", PlanKind::Regular, 0o644, 6);
        write_entry_bytes(&payload, b"pwned!", &mut s1).unwrap();
        write_eoa_marker(&mut s1).unwrap();

        let mut ext1 = PaxExtractor::open(&target1, ExtractOptions::default()).unwrap();
        ext1.write_all(&s1).unwrap();
        ext1.finish(false).unwrap();
        assert_eq!(fs::read(&outside_victim).unwrap(), b"untouched");
        assert!(fs::symlink_metadata(target1.join("escape")).unwrap().is_dir());
        assert_eq!(fs::read(target1.join("escape/victim.txt")).unwrap(), b"pwned!");

        // 2. --reject-unsafe-symlinks rejects absolute and root-escaping symlinks while allowing
        //    safe internal relative symlinks.
        assert!(is_symlink_target_within_root(
            &[CString::new("a").unwrap(), CString::new("l").unwrap()],
            b"../b"
        ));
        assert!(!is_symlink_target_within_root(
            &[CString::new("a").unwrap(), CString::new("l").unwrap()],
            b"../../outside"
        ));
        assert!(!is_symlink_target_within_root(
            &[CString::new("a").unwrap()],
            b"/etc/passwd"
        ));

        let target2 = tmp.path().join("t2");
        let mut s2 = Vec::new();
        let mut bad_sym = make_meta(b"a/escape", PlanKind::Symlink, 0o777, 0);
        bad_sym.link_target = Some(b"../../etc/passwd".to_vec());
        write_entry_bytes(&bad_sym, &[], &mut s2).unwrap();
        let mut ext2 = PaxExtractor::open(
            &target2,
            ExtractOptions {
                symlink_policy: SymlinkPolicy::RejectUnsafe,
                ..ExtractOptions::default()
            },
        )
        .unwrap();
        assert!(ext2.write_all(&s2).is_err());

        // 3. Path traversal `..` and absolute paths are rejected outright.
        assert!(validate_relative_components(b"../escape").is_err());
        assert!(validate_relative_components(b"a/../../escape").is_err());
        assert!(validate_relative_components(b"/etc/passwd").is_err());

        // 4. --require-empty and --keep-old-files work as specified.
        let target3 = tmp.path().join("t3");
        fs::create_dir(&target3).unwrap();
        fs::write(target3.join("existing.txt"), b"keep-me").unwrap();
        assert!(matches!(
            PaxExtractor::open(
                &target3,
                ExtractOptions {
                    require_empty: true,
                    ..ExtractOptions::default()
                }
            ),
            Err(ExtractError::TargetNotEmpty(_))
        ));

        let mut s3 = Vec::new();
        write_entry_bytes(
            &make_meta(b"existing.txt", PlanKind::Regular, 0o644, 9),
            b"overwrite",
            &mut s3,
        )
        .unwrap();
        write_entry_bytes(
            &make_meta(b"new.txt", PlanKind::Regular, 0o644, 5),
            b"fresh",
            &mut s3,
        )
        .unwrap();
        write_eoa_marker(&mut s3).unwrap();
        let mut ext3 = PaxExtractor::open(
            &target3,
            ExtractOptions {
                overwrite_policy: OverwritePolicy::KeepOld,
                ..ExtractOptions::default()
            },
        )
        .unwrap();
        ext3.write_all(&s3).unwrap();
        let sum3 = ext3.finish(false).unwrap();
        assert_eq!(sum3.skipped_entries, 1);
        assert_eq!(sum3.entries_extracted, 1);
        assert_eq!(fs::read(target3.join("existing.txt")).unwrap(), b"keep-me");
        assert_eq!(fs::read(target3.join("new.txt")).unwrap(), b"fresh");
    }
}
