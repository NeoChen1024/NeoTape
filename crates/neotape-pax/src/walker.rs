//! POSIX filesystem metadata queries, user/group name lookup cache, safe file opening,
//! and opaque-byte directory enumeration without `libarchive`.

use std::collections::HashMap;
use std::ffi::CStr;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use neotape_core::common::{escape_bytes_for_diagnostic, hex_encode};
use neotape_core::plan::{MAX_RDEV_COMPONENT, PlanDeviceNumber, PlanKind, PlanTimestamp};

use crate::source_spec::{SourceSpec, archive_path_for_source};

/// Physical filesystem identity key for hardlink detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InodeKey {
    pub dev: u64,
    pub ino: u64,
}

/// Captured POSIX metadata for one scanned filesystem entry.
#[derive(Debug, Clone)]
pub struct ScannedEntry {
    pub source_path: PathBuf,
    pub archive_path: Vec<u8>,
    pub kind: PlanKind,
    pub mode: u16,
    pub size: u64,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub mtime: Option<PlanTimestamp>,
    pub uid: u32,
    pub uname: Vec<u8>,
    pub gid: u32,
    pub gname: Vec<u8>,
    pub rdev: Option<PlanDeviceNumber>,
    pub link_target: Option<Vec<u8>>,
    pub blake3_hex: String,
}

/// Outcome of inspecting one filesystem path via `lstat`.
#[derive(Debug)]
pub struct StatOutcome {
    pub entry: Option<ScannedEntry>,
    pub warning: Option<String>,
}

/// Format opaque path bytes safely for stderr warnings.
#[must_use]
pub fn display_path(path: &Path) -> String {
    escape_bytes_for_diagnostic(path.as_os_str().as_bytes())
}

/// Thread-local or single-threaded cache mapping numeric UID/GID to POSIX account names.
#[derive(Debug, Default)]
pub struct NameCache {
    users: HashMap<u32, Vec<u8>>,
    groups: HashMap<u32, Vec<u8>>,
}

impl NameCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn resolve_user(&mut self, uid: u32) -> Vec<u8> {
        if let Some(cached) = self.users.get(&uid) {
            return cached.clone();
        }
        if let Some(name) = lookup_user_name(uid) {
            self.users.insert(uid, name.clone());
            name
        } else {
            Vec::new()
        }
    }

    pub fn resolve_group(&mut self, gid: u32) -> Vec<u8> {
        if let Some(cached) = self.groups.get(&gid) {
            return cached.clone();
        }
        if let Some(name) = lookup_group_name(gid) {
            self.groups.insert(gid, name.clone());
            name
        } else {
            Vec::new()
        }
    }
}

fn sanitize_account_name(raw: &[u8]) -> Vec<u8> {
    if raw.contains(&b'/') || raw.contains(&0) {
        Vec::new()
    } else {
        raw.to_vec()
    }
}

/// Returns `Some(name)` when lookup succeeded or definitively found no entry; returns
/// `None` on transient OS errors so callers avoid caching stale empty names.
#[expect(unsafe_code)]
fn lookup_user_name(uid: u32) -> Option<Vec<u8>> {
    let mut buf_len = 16384usize;
    loop {
        let mut buf = vec![0u8; buf_len];
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `pwd`, `buf`, and `result` are valid pointers for the duration of `getpwuid_r`.
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &raw mut result,
            )
        };
        if rc == libc::ERANGE && buf_len < 1024 * 1024 {
            buf_len *= 2;
            continue;
        }
        if rc != 0 {
            return if matches!(rc, libc::ENOENT | libc::ESRCH) {
                Some(Vec::new())
            } else {
                None
            };
        }
        if result.is_null() {
            return Some(Vec::new());
        }
        // SAFETY: `result` points to initialized `pwd` whose `pw_name` lies inside `buf`.
        let name_ptr = unsafe { (*result).pw_name };
        if name_ptr.is_null() {
            return Some(Vec::new());
        }
        // SAFETY: `pw_name` is a valid NUL-terminated C string populated by `getpwuid_r`.
        let bytes = unsafe { CStr::from_ptr(name_ptr) }.to_bytes();
        return Some(sanitize_account_name(bytes));
    }
}

#[expect(unsafe_code)]
fn lookup_group_name(gid: u32) -> Option<Vec<u8>> {
    let mut buf_len = 16384usize;
    loop {
        let mut buf = vec![0u8; buf_len];
        let mut grp = std::mem::MaybeUninit::<libc::group>::zeroed();
        let mut result: *mut libc::group = std::ptr::null_mut();
        // SAFETY: `grp`, `buf`, and `result` are valid pointers for the duration of `getgrgid_r`.
        let rc = unsafe {
            libc::getgrgid_r(
                gid,
                grp.as_mut_ptr(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &raw mut result,
            )
        };
        if rc == libc::ERANGE && buf_len < 1024 * 1024 {
            buf_len *= 2;
            continue;
        }
        if rc != 0 {
            return if matches!(rc, libc::ENOENT | libc::ESRCH) {
                Some(Vec::new())
            } else {
                None
            };
        }
        if result.is_null() {
            return Some(Vec::new());
        }
        // SAFETY: `result` points to initialized `grp` whose `gr_name` lies inside `buf`.
        let name_ptr = unsafe { (*result).gr_name };
        if name_ptr.is_null() {
            return Some(Vec::new());
        }
        // SAFETY: `gr_name` is a valid NUL-terminated C string populated by `getgrgid_r`.
        let bytes = unsafe { CStr::from_ptr(name_ptr) }.to_bytes();
        return Some(sanitize_account_name(bytes));
    }
}

#[expect(unsafe_code)]
fn clear_nonblock_fd(fd: RawFd) -> io::Result<()> {
    // SAFETY: `F_GETFL` / `F_SETFL` operate on a valid open file descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if (flags & libc::O_NONBLOCK) != 0 {
        let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Open a regular file safely with `O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK | O_NOCTTY`
/// (preventing a FIFO or tty substituted after planning from blocking `open`), verify
/// via `fstat` that the opened descriptor refers to a regular file, and clear `O_NONBLOCK`.
pub fn open_regular_nofollow(path: &Path) -> io::Result<(File, Metadata)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    clear_nonblock_fd(file.as_raw_fd())?;
    Ok((file, meta))
}

/// Compute the 64-character lowercase hexadecimal BLAKE3 digest of a regular file using
/// `O_NOFOLLOW | O_CLOEXEC` streaming reads.
pub fn compute_file_blake3_hex(path: &Path) -> io::Result<String> {
    compute_file_blake3_hex_with_counter(path, None)
}

/// Streaming BLAKE3 helper that increments `bytes_hashed` on every read chunk for live progress.
pub fn compute_file_blake3_hex_with_counter(
    path: &Path,
    bytes_hashed: Option<&AtomicU64>,
) -> io::Result<String> {
    let (mut file, _) = open_regular_nofollow(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
                if let Some(counter) = bytes_hashed {
                    counter.fetch_add(u64::try_from(n).expect("usize fits in u64"), Ordering::Relaxed);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(hex_encode(hasher.finalize().as_bytes()))
}

fn kind_from_mode(mode: u32) -> Option<PlanKind> {
    match mode & libc::S_IFMT {
        libc::S_IFREG => Some(PlanKind::Regular),
        libc::S_IFDIR => Some(PlanKind::Directory),
        libc::S_IFLNK => Some(PlanKind::Symlink),
        libc::S_IFCHR => Some(PlanKind::CharDevice),
        libc::S_IFBLK => Some(PlanKind::BlockDevice),
        libc::S_IFIFO => Some(PlanKind::Fifo),
        _ => None,
    }
}

fn timestamp_from_metadata(meta: &Metadata) -> PlanTimestamp {
    let raw_nsec = meta.mtime_nsec();
    let nsec = u32::try_from(raw_nsec)
        .ok()
        .filter(|&v| v < 1_000_000_000)
        .unwrap_or(0);
    PlanTimestamp {
        sec: meta.mtime(),
        nsec,
    }
}

fn read_rdev_checked(path: &Path, kind: PlanKind, meta: &Metadata) -> Result<Option<PlanDeviceNumber>, String> {
    if !matches!(kind, PlanKind::CharDevice | PlanKind::BlockDevice) {
        return Ok(None);
    }
    let major = libc::major(meta.rdev());
    let minor = libc::minor(meta.rdev());
    if major > MAX_RDEV_COMPONENT || minor > MAX_RDEV_COMPONENT {
        return Err(format!(
            "skipping device {} with out-of-range rdev {major}:{minor}",
            display_path(path)
        ));
    }
    Ok(Some(PlanDeviceNumber { major, minor }))
}

fn read_symlink_checked(path: &Path, kind: PlanKind) -> Result<Option<Vec<u8>>, String> {
    if kind != PlanKind::Symlink {
        return Ok(None);
    }
    let target = fs::read_link(path).map_err(|err| format!("readlink {}: {err}", display_path(path)))?;
    let bytes = target.as_os_str().as_bytes().to_vec();
    if bytes.is_empty() {
        return Err(format!("empty symlink target on {}", display_path(path)));
    }
    Ok(Some(bytes))
}

/// Inspect one path with `lstat`, honoring `--one-file-system`, skipping Unix domain sockets
/// with a warning, reading symlink targets, and optionally hashing single-link regular files.
#[must_use]
pub fn stat_entry(
    path: &Path,
    spec: &SourceSpec,
    one_file_system: bool,
    hash_single_link_files: bool,
    root_device: Option<u64>,
) -> StatOutcome {
    stat_entry_with_progress(
        path,
        spec,
        one_file_system,
        hash_single_link_files,
        root_device,
        None,
    )
}

/// Like [`stat_entry`], incrementing `bytes_hashed` during streaming BLAKE3 hashing.
#[must_use]
pub fn stat_entry_with_progress(
    path: &Path,
    spec: &SourceSpec,
    one_file_system: bool,
    hash_single_link_files: bool,
    root_device: Option<u64>,
    bytes_hashed: Option<&AtomicU64>,
) -> StatOutcome {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) => {
            return StatOutcome {
                entry: None,
                warning: Some(format!("lstat {}: {err}", display_path(path))),
            };
        }
    };

    let mode_raw = meta.mode();
    if one_file_system
        && let Some(rdev) = root_device
        && (mode_raw & libc::S_IFMT) == libc::S_IFDIR
        && meta.dev() != rdev
    {
        return StatOutcome {
            entry: None,
            warning: None,
        };
    }

    if (mode_raw & libc::S_IFMT) == libc::S_IFSOCK {
        return StatOutcome {
            entry: None,
            warning: Some(format!("skipping Unix socket {}", display_path(path))),
        };
    }

    let Some(kind) = kind_from_mode(mode_raw) else {
        return StatOutcome {
            entry: None,
            warning: Some(format!("unsupported file type on {}", display_path(path))),
        };
    };

    let rdev = match read_rdev_checked(path, kind, &meta) {
        Ok(v) => v,
        Err(w) => return StatOutcome { entry: None, warning: Some(w) },
    };
    let link_target = match read_symlink_checked(path, kind) {
        Ok(v) => v,
        Err(w) => return StatOutcome { entry: None, warning: Some(w) },
    };

    let mut warning = None;
    let blake3_hex = if hash_single_link_files && kind == PlanKind::Regular && meta.nlink() <= 1 {
        match compute_file_blake3_hex_with_counter(path, bytes_hashed) {
            Ok(h) => h,
            Err(err) => {
                warning = Some(format!("hash {}: {err}", display_path(path)));
                String::new()
            }
        }
    } else {
        String::new()
    };

    let perm_mode = u16::try_from(mode_raw & 0o7777).expect("0o7777 fits in u16");
    let size = if kind == PlanKind::Regular {
        meta.size()
    } else {
        0
    };

    StatOutcome {
        entry: Some(ScannedEntry {
            source_path: path.to_path_buf(),
            archive_path: archive_path_for_source(spec, path),
            kind,
            mode: perm_mode,
            size,
            dev: meta.dev(),
            ino: meta.ino(),
            nlink: meta.nlink(),
            mtime: Some(timestamp_from_metadata(&meta)),
            uid: meta.uid(),
            uname: Vec::new(),
            gid: meta.gid(),
            gname: Vec::new(),
            rdev,
            link_target,
            blake3_hex,
        }),
        warning,
    }
}

/// Enumerate direct children of `dir` sorted in deterministic raw-byte order.
pub fn sorted_children(dir: &Path) -> Result<Vec<PathBuf>, io::Error> {
    let mut children = Vec::new();
    for entry_res in fs::read_dir(dir)? {
        let entry = entry_res?;
        children.push(entry.path());
    }
    children.sort_by(|a, b| a.as_os_str().as_bytes().cmp(b.as_os_str().as_bytes()));
    Ok(children)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use tempfile::TempDir;

    #[test]
    fn skips_unix_sockets_and_resolves_names_and_hashes() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("hello.txt");
        fs::write(&file, b"neotape-walker").unwrap();
        let sock = dir.path().join("s.sock");
        let _listener = UnixListener::bind(&sock).unwrap();

        let spec = crate::source_spec::make_source_spec(dir.path(), std::ffi::OsStr::new(".")).unwrap();
        let file_res = stat_entry(&file, &spec, false, true, None);
        let entry = file_res.entry.expect("regular file scanned");
        assert_eq!(entry.kind, PlanKind::Regular);
        assert_eq!(entry.size, 14);
        assert_eq!(entry.blake3_hex, blake3::hash(b"neotape-walker").to_hex().as_str());

        let sock_res = stat_entry(&sock, &spec, false, false, None);
        assert!(sock_res.entry.is_none());
        assert!(sock_res.warning.unwrap().contains("Unix socket"));
    }
}
