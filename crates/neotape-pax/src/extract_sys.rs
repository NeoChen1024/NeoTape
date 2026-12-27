//! Isolated POSIX `*at` / `O_NOFOLLOW` filesystem FFI wrappers for [`crate::extract`].
//!
//! Every `unsafe` FFI call is confined here with an explicit `// SAFETY:` invariant so the
//! extraction state machine itself remains safe Rust.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use neotape_core::plan::PlanTimestamp;

/// Open the operator-specified extraction root directory (follows symlinks on the root
/// path itself, matching `tar -C <DIR>`).
#[expect(unsafe_code)]
pub(crate) fn open_root_dir(path: &Path) -> io::Result<OwnedFd> {
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in root path"))?;
    // SAFETY: `cpath` is a valid NUL-terminated path string; `open(2)` returns a new fd or -1.
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just returned by `open(2)` and is uniquely owned here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Open a child directory strictly without following symlinks (`O_NOFOLLOW | O_DIRECTORY`).
#[expect(unsafe_code)]
pub(crate) fn open_dir_nofollow(parent_fd: RawFd, name: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: `parent_fd` is an open directory fd and `name` is a valid single-component CStr.
    let fd = unsafe {
        libc::openat(
            parent_fd,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just returned by `openat(2)` and is uniquely owned here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Create a child directory under `parent_fd` with initial `mode`.
#[expect(unsafe_code)]
pub(crate) fn mkdirat_dir(parent_fd: RawFd, name: &CStr, mode: u32) -> io::Result<()> {
    // SAFETY: `parent_fd` is an open directory fd and `name` is a valid CStr.
    let rc = unsafe { libc::mkdirat(parent_fd, name.as_ptr(), mode as libc::mode_t) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `fstatat(..., AT_SYMLINK_NOFOLLOW)` on a direct child of `parent_fd`.
#[expect(unsafe_code)]
pub(crate) fn fstatat_nofollow(parent_fd: RawFd, name: &CStr) -> io::Result<libc::stat> {
    // SAFETY: `libc::stat` is a plain C struct safe to zero-initialize before `fstatat(2)`.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::fstatat(
            parent_fd,
            name.as_ptr(),
            &raw mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

/// `fstat(2)` on an open file or directory descriptor.
#[expect(unsafe_code)]
pub(crate) fn fstat_fd(fd: RawFd) -> io::Result<libc::stat> {
    // SAFETY: `libc::stat` is safe to zero-initialize before `fstat(2)`.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &raw mut st) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

/// Remove a child file/symlink (`is_dir = false`) or empty child directory (`is_dir = true`).
#[expect(unsafe_code)]
pub(crate) fn unlinkat_entry(parent_fd: RawFd, name: &CStr, is_dir: bool) -> io::Result<()> {
    let flags = if is_dir { libc::AT_REMOVEDIR } else { 0 };
    // SAFETY: `parent_fd` is an open directory fd and `name` is a valid CStr.
    let rc = unsafe { libc::unlinkat(parent_fd, name.as_ptr(), flags) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Atomically create a brand-new regular file (`O_CREAT | O_EXCL | O_NOFOLLOW`) with `mode`.
#[expect(unsafe_code)]
pub(crate) fn open_new_file_excl(parent_fd: RawFd, name: &CStr, mode: u32) -> io::Result<File> {
    // SAFETY: `parent_fd` is an open directory fd and `name` is a valid CStr.
    let fd = unsafe {
        libc::openat(
            parent_fd,
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just created exclusively by `openat(2)`.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Create a symbolic link at `(parent_fd, name)` pointing to raw `target`.
#[expect(unsafe_code)]
pub(crate) fn symlinkat_entry(target: &CStr, parent_fd: RawFd, name: &CStr) -> io::Result<()> {
    // SAFETY: `target` and `name` are valid CStrs and `parent_fd` is an open directory fd.
    let rc = unsafe { libc::symlinkat(target.as_ptr(), parent_fd, name.as_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Read the raw byte target of a symbolic link at `(parent_fd, name)` via `readlinkat(2)`.
#[expect(unsafe_code)]
pub(crate) fn readlinkat_entry(parent_fd: RawFd, name: &CStr) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; 4096];
    loop {
        // SAFETY: `parent_fd` is an open dir fd, `name` is valid CStr, `buf` is valid for `buf.len()`.
        let n = unsafe {
            libc::readlinkat(
                parent_fd,
                name.as_ptr(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let len = usize::try_from(n).expect("non-negative ssize_t");
        if len < buf.len() {
            buf.truncate(len);
            return Ok(buf);
        }
        if buf.len() >= 1024 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "symlink target exceeds 1 MiB",
            ));
        }
        buf.resize(buf.len() * 2, 0);
    }
}

/// Create a hard link without following symlinks on the target (`flags = 0` per POSIX `linkat`).
#[expect(unsafe_code)]
pub(crate) fn linkat_entry(
    old_dir_fd: RawFd,
    old_name: &CStr,
    new_dir_fd: RawFd,
    new_name: &CStr,
) -> io::Result<()> {
    // SAFETY: both dir fds are open directories and both names are valid CStrs.
    let rc = unsafe {
        libc::linkat(
            old_dir_fd,
            old_name.as_ptr(),
            new_dir_fd,
            new_name.as_ptr(),
            0,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Create a FIFO special file under `parent_fd`.
#[expect(unsafe_code)]
pub(crate) fn mkfifoat_entry(parent_fd: RawFd, name: &CStr, mode: u32) -> io::Result<()> {
    // SAFETY: `parent_fd` is an open directory fd and `name` is a valid CStr.
    let rc = unsafe { libc::mkfifoat(parent_fd, name.as_ptr(), mode as libc::mode_t) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Create a character or block device node under `parent_fd`.
#[expect(unsafe_code)]
pub(crate) fn mknodat_device(
    parent_fd: RawFd,
    name: &CStr,
    is_block: bool,
    mode: u32,
    major: u32,
    minor: u32,
) -> io::Result<()> {
    let ftype = if is_block {
        libc::S_IFBLK
    } else {
        libc::S_IFCHR
    };
    let dev = libc::makedev(major, minor);
    // SAFETY: `parent_fd` is an open directory fd and `name` is a valid CStr.
    let rc = unsafe {
        libc::mknodat(
            parent_fd,
            name.as_ptr(),
            ftype | ((mode & 0o7777) as libc::mode_t),
            dev,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `fchmod(2)` on an open file or directory descriptor (immune to symlink races).
#[expect(unsafe_code)]
pub(crate) fn fchmod_fd(fd: RawFd, mode: u32) -> io::Result<()> {
    // SAFETY: `fd` is an open non-symlink file or directory descriptor.
    let rc = unsafe { libc::fchmod(fd, (mode & 0o7777) as libc::mode_t) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `fchmodat(..., AT_SYMLINK_NOFOLLOW)` on a direct child (never follows symlinks — m3/m4).
#[expect(unsafe_code)]
pub(crate) fn fchmodat_nofollow(parent_fd: RawFd, name: &CStr, mode: u32) -> io::Result<()> {
    // SAFETY: `parent_fd` is an open directory fd, `name` is a valid CStr, and
    // `AT_SYMLINK_NOFOLLOW` guarantees symlinks are never dereferenced (uses `fchmodat2` on Linux).
    let rc = unsafe {
        libc::fchmodat(
            parent_fd,
            name.as_ptr(),
            (mode & 0o7777) as libc::mode_t,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `fchown(2)` on an open file or directory descriptor.
#[expect(unsafe_code)]
pub(crate) fn fchown_fd(fd: RawFd, uid: Option<u32>, gid: Option<u32>) -> io::Result<()> {
    if uid.is_none() && gid.is_none() {
        return Ok(());
    }
    let owner_uid = uid.map_or(libc::uid_t::MAX, |u| u as libc::uid_t);
    let group_gid = gid.map_or(libc::gid_t::MAX, |g| g as libc::gid_t);
    // SAFETY: `fd` is an open descriptor; `uid_t::MAX` / `gid_t::MAX` (-1) means leave unchanged.
    let rc = unsafe { libc::fchown(fd, owner_uid, group_gid) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `fchownat(..., AT_SYMLINK_NOFOLLOW)` on a direct child (safe for symlinks, FIFOs, devices).
#[expect(unsafe_code)]
pub(crate) fn fchownat_nofollow(
    parent_fd: RawFd,
    name: &CStr,
    uid: Option<u32>,
    gid: Option<u32>,
) -> io::Result<()> {
    if uid.is_none() && gid.is_none() {
        return Ok(());
    }
    let owner_uid = uid.map_or(libc::uid_t::MAX, |u| u as libc::uid_t);
    let group_gid = gid.map_or(libc::gid_t::MAX, |g| g as libc::gid_t);
    // SAFETY: `parent_fd` is an open directory fd, `name` is a valid CStr, `AT_SYMLINK_NOFOLLOW`
    // guarantees symlinks are never dereferenced.
    let rc = unsafe {
        libc::fchownat(
            parent_fd,
            name.as_ptr(),
            owner_uid,
            group_gid,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn mtime_timespecs(mtime: PlanTimestamp) -> [libc::timespec; 2] {
    [
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        libc::timespec {
            tv_sec: mtime.sec as libc::time_t,
            tv_nsec: libc::c_long::from(mtime.nsec),
        },
    ]
}

/// `futimens(2)` on an open file or directory descriptor (leaves `atime` untouched).
#[expect(unsafe_code)]
pub(crate) fn futimens_fd(fd: RawFd, mtime: PlanTimestamp) -> io::Result<()> {
    let times = mtime_timespecs(mtime);
    // SAFETY: `times` is a valid 2-element `timespec` array and `fd` is an open descriptor.
    let rc = unsafe { libc::futimens(fd, times.as_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `utimensat(..., AT_SYMLINK_NOFOLLOW)` on a direct child (leaves `atime` untouched).
#[expect(unsafe_code)]
pub(crate) fn utimensat_nofollow(
    parent_fd: RawFd,
    name: &CStr,
    mtime: PlanTimestamp,
) -> io::Result<()> {
    let times = mtime_timespecs(mtime);
    // SAFETY: `parent_fd` is an open dir fd, `name` is a valid CStr, `times` has 2 elements.
    let rc = unsafe {
        libc::utimensat(
            parent_fd,
            name.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// List direct child entry names (excluding `.` and `..`) of an open directory fd without
/// using any pathname strings.
#[expect(unsafe_code)]
pub(crate) fn list_dir_fd_names(dir_fd: RawFd) -> io::Result<Vec<CString>> {
    // Open "." relative to `dir_fd` so `fdopendir` owns an independent open-file-description
    // with its own directory seek offset (unlike `dup`, which shares the offset).
    // SAFETY: `dir_fd` is an open directory fd.
    let fresh_fd = unsafe {
        libc::openat(
            dir_fd,
            c".".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fresh_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fresh_fd` is a newly opened directory fd transferred to `fdopendir`.
    let dirp = unsafe { libc::fdopendir(fresh_fd) };
    if dirp.is_null() {
        let err = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so we still own `fresh_fd` and must close it.
        unsafe {
            libc::close(fresh_fd);
        }
        return Err(err);
    }

    let mut names = Vec::new();
    let read_res: io::Result<()> = loop {
        // SAFETY: resetting errno to 0 before `readdir` distinguishes end-of-dir from error.
        unsafe {
            *libc::__errno_location() = 0;
        }
        // SAFETY: `dirp` is a valid `DIR*` exclusively owned by this function.
        let ent = unsafe { libc::readdir(dirp) };
        if ent.is_null() {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(0) {
                break Ok(());
            }
            break Err(err);
        }
        // SAFETY: `ent` is non-null and `d_name` is a NUL-terminated C string per POSIX.
        let cname = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
        let bytes = cname.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        names.push(cname.to_owned());
    };

    // SAFETY: `dirp` was returned by `fdopendir` and has not been closed yet.
    unsafe {
        libc::closedir(dirp);
    }
    read_res?;
    Ok(names)
}

/// Return the effective user ID of the current process.
#[expect(unsafe_code)]
pub(crate) fn current_euid() -> u32 {
    // SAFETY: `geteuid(2)` is always safe and cannot fail.
    unsafe { libc::geteuid() }
}

/// Thread-safe NSS lookup of a username to numeric UID via `getpwnam_r`.
#[expect(unsafe_code)]
pub(crate) fn lookup_uid_by_name(name: &[u8]) -> Option<u32> {
    let cname = CString::new(name).ok()?;
    let mut buf = vec![0u8; 4096];
    loop {
        // SAFETY: `libc::passwd` is a plain C struct safe to zero-initialize.
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `cname` is NUL-terminated and `buf` is valid for `buf.len()` bytes.
        let rc = unsafe {
            libc::getpwnam_r(
                cname.as_ptr(),
                &raw mut pwd,
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &raw mut result,
            )
        };
        if rc == 0 {
            return if result.is_null() {
                None
            } else {
                Some(pwd.pw_uid)
            };
        }
        if rc == libc::ERANGE && buf.len() < 1024 * 1024 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        return None;
    }
}

/// Thread-safe NSS lookup of a group name to numeric GID via `getgrnam_r`.
#[expect(unsafe_code)]
pub(crate) fn lookup_gid_by_name(name: &[u8]) -> Option<u32> {
    let cname = CString::new(name).ok()?;
    let mut buf = vec![0u8; 4096];
    loop {
        // SAFETY: `libc::group` is a plain C struct safe to zero-initialize.
        let mut grp: libc::group = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::group = std::ptr::null_mut();
        // SAFETY: `cname` is NUL-terminated and `buf` is valid for `buf.len()` bytes.
        let rc = unsafe {
            libc::getgrnam_r(
                cname.as_ptr(),
                &raw mut grp,
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &raw mut result,
            )
        };
        if rc == 0 {
            return if result.is_null() {
                None
            } else {
                Some(grp.gr_gid)
            };
        }
        if rc == libc::ERANGE && buf.len() < 1024 * 1024 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        return None;
    }
}
