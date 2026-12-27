//! Tar-compatible opaque-byte source path specification (`docs/implementation/path-pitfalls.md`).

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use neotape_core::common::escape_bytes_for_diagnostic;
use thiserror::Error;

/// Errors produced when validating or resolving source path arguments.
#[derive(Debug, Error)]
pub enum SourceSpecError {
    #[error("source path must not be empty or contain NUL bytes")]
    InvalidPath,
    #[error("cannot stat source {path}: {source}")]
    Stat {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("base directory {path} is not an accessible directory: {source}")]
    InvalidBaseDir {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error(
        "source {source_path} has plan path '{plan_path}', which does not name it from base directory {base_dir}; use -C / with an absolute source"
    )]
    PlanPathMismatch {
        source_path: String,
        plan_path: String,
        base_dir: String,
    },
}

/// Tar-compatible mapping between an operator's source argument and its archive path prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSpec {
    /// Raw operator argument with trailing `/` stripped (preserving `/` alone).
    pub raw_arg: Vec<u8>,
    /// Tar-compatible archive path prefix (leading and trailing `/` stripped; opaque bytes).
    pub archive_prefix: Vec<u8>,
    /// Path under the active base directory used to open/traverse files without lexical `..` collapsing.
    pub open_path: PathBuf,
}

/// Resolve an optional `-C` / `/chdir/` relative to `base_dir` and verify it is a directory.
///
/// Uses real kernel pathname resolution (`fs::canonicalize`, matching POSIX `chdir` + `getcwd`
/// on paths such as `dir/link/..`) without mutating process-global cwd.
pub fn resolve_base_dir(base_dir: &Path, chdir: &[u8]) -> Result<PathBuf, SourceSpecError> {
    if chdir.is_empty() || chdir.contains(&0) {
        return Err(SourceSpecError::InvalidPath);
    }
    let chdir_path = Path::new(OsStr::from_bytes(chdir));
    let combined = if chdir_path.is_absolute() {
        chdir_path.to_path_buf()
    } else {
        base_dir.join(chdir_path)
    };
    let meta = fs::metadata(&combined).map_err(|source| SourceSpecError::InvalidBaseDir {
        path: escape_bytes_for_diagnostic(combined.as_os_str().as_bytes()),
        source,
    })?;
    if !meta.is_dir() {
        return Err(SourceSpecError::InvalidBaseDir {
            path: escape_bytes_for_diagnostic(combined.as_os_str().as_bytes()),
            source: io::Error::from_raw_os_error(libc::ENOTDIR),
        });
    }
    fs::canonicalize(&combined).map_err(|source| SourceSpecError::InvalidBaseDir {
        path: escape_bytes_for_diagnostic(combined.as_os_str().as_bytes()),
        source,
    })
}

/// Build a [`SourceSpec`] for one CLI source argument relative to `base_dir`.
///
/// Preserves `..` components without lexical collapsing so `lstat` and `open` resolve
/// symlinked parent directories identically to the kernel (M2).
pub fn make_source_spec(base_dir: &Path, arg: &OsStr) -> Result<SourceSpec, SourceSpecError> {
    let raw = arg.as_bytes();
    if raw.is_empty() || raw.contains(&0) {
        return Err(SourceSpecError::InvalidPath);
    }

    let mut trimmed = raw;
    while trimmed.len() > 1 && trimmed.ends_with(b"/") {
        trimmed = &trimmed[..trimmed.len() - 1];
    }

    let mut prefix = trimmed;
    while prefix.starts_with(b"/") {
        prefix = &prefix[1..];
    }

    let cleaned_path = Path::new(OsStr::from_bytes(trimmed));
    let open_path = if cleaned_path.is_absolute() {
        cleaned_path.to_path_buf()
    } else {
        base_dir.join(cleaned_path)
    };

    fs::symlink_metadata(&open_path).map_err(|source| SourceSpecError::Stat {
        path: escape_bytes_for_diagnostic(open_path.as_os_str().as_bytes()),
        source,
    })?;

    Ok(SourceSpec {
        raw_arg: trimmed.to_vec(),
        archive_prefix: prefix.to_vec(),
        open_path,
    })
}

/// Verify that a plan reader opening `spec.archive_prefix` from `base_dir` lands on
/// the same filesystem entry (`(dev, ino)`) as `spec.open_path` (catching absolute
/// sources without `-C /`).
pub fn require_plan_path_names_source(
    spec: &SourceSpec,
    base_dir: &Path,
) -> Result<(), SourceSpecError> {
    let rel_bytes: &[u8] = if spec.archive_prefix.is_empty() {
        b"."
    } else {
        &spec.archive_prefix
    };
    let from_base_path = base_dir.join(OsStr::from_bytes(rel_bytes));
    let orig_meta = fs::symlink_metadata(&spec.open_path).map_err(|source| SourceSpecError::Stat {
        path: escape_bytes_for_diagnostic(spec.open_path.as_os_str().as_bytes()),
        source,
    })?;
    if let Ok(base_meta) = fs::symlink_metadata(&from_base_path)
        && orig_meta.dev() == base_meta.dev()
        && orig_meta.ino() == base_meta.ino()
    {
        return Ok(());
    }
    Err(SourceSpecError::PlanPathMismatch {
        source_path: escape_bytes_for_diagnostic(&spec.raw_arg),
        plan_path: escape_bytes_for_diagnostic(&spec.archive_prefix),
        base_dir: escape_bytes_for_diagnostic(base_dir.as_os_str().as_bytes()),
    })
}

/// Compute the opaque archive pathname for `source_path` traversed under `spec`.
///
/// Follows `docs/implementation/path-pitfalls.md`:
/// - Root entry itself: `archive_prefix` (or `"."` if `spec` was `/`).
/// - Child entry: `archive_prefix / child_rel` without prepending `./` or stripping components.
#[must_use]
pub fn archive_path_for_source(spec: &SourceSpec, source_path: &Path) -> Vec<u8> {
    let rel = source_path
        .strip_prefix(&spec.open_path)
        .unwrap_or(source_path);
    let rel_bytes = rel.as_os_str().as_bytes();
    if rel_bytes.is_empty() || rel_bytes == b"." {
        return if spec.archive_prefix.is_empty() {
            b".".to_vec()
        } else {
            spec.archive_prefix.clone()
        };
    }
    if spec.archive_prefix.is_empty() {
        return rel_bytes.to_vec();
    }
    let mut out = Vec::with_capacity(spec.archive_prefix.len() + 1 + rel_bytes.len());
    out.extend_from_slice(&spec.archive_prefix);
    out.push(b'/');
    out.extend_from_slice(rel_bytes);
    out
}

/// Convert opaque pathname bytes into an `OsString` without UTF-8 validation.
#[must_use]
pub fn bytes_to_os_string(bytes: Vec<u8>) -> OsString {
    OsString::from_vec(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn preserves_relative_paths_strips_leading_slash_and_keeps_opaque_bytes() {
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("c/b/b");
        fs::create_dir_all(&nested).unwrap();
        let raw_name = OsString::from_vec(b"raw_\x82\xa0.bin".to_vec());
        let child = nested.join(&raw_name);
        fs::write(&child, b"x").unwrap();

        let spec = make_source_spec(dir.path(), OsStr::new("c/b/b/")).unwrap();
        assert_eq!(spec.archive_prefix, b"c/b/b");
        assert_eq!(archive_path_for_source(&spec, &spec.open_path), b"c/b/b");
        assert_eq!(
            archive_path_for_source(&spec, &child),
            b"c/b/b/raw_\x82\xa0.bin"
        );
        require_plan_path_names_source(&spec, dir.path()).unwrap();

        // Absolute path strips only leading '/' and requires base_dir == "/" for planning.
        let abs_spec = make_source_spec(dir.path(), child.as_os_str()).unwrap();
        assert_ne!(abs_spec.archive_prefix[0], b'/');
        assert!(require_plan_path_names_source(&abs_spec, dir.path()).is_err());
        require_plan_path_names_source(&abs_spec, Path::new("/")).unwrap();

        // "." source preserves "." and "./..." tar convention.
        let dot_spec = make_source_spec(dir.path(), OsStr::new(".")).unwrap();
        assert_eq!(dot_spec.archive_prefix, b".");
        assert_eq!(archive_path_for_source(&dot_spec, &dot_spec.open_path), b".");
        assert_eq!(
            archive_path_for_source(&dot_spec, &child),
            b"./c/b/b/raw_\x82\xa0.bin"
        );
    }

    #[test]
    fn symlink_dotdot_matches_kernel_resolution_for_base_dir_and_source() {
        // M2: `dir/link/..` where `link -> ../other/sub` must resolve to `other/` (kernel
        // pathname semantics), NOT `dir/` (wrong lexical collapsing).
        let root = TempDir::new().unwrap();
        let dir = root.path().join("dir");
        let other_sub = root.path().join("other/sub");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&other_sub).unwrap();
        fs::write(dir.join("x.txt"), b"from-dir").unwrap();
        fs::write(root.path().join("other/x.txt"), b"from-other").unwrap();
        std::os::unix::fs::symlink("../other/sub", dir.join("link")).unwrap();

        let resolved = resolve_base_dir(root.path(), b"dir/link/..").unwrap();
        assert_eq!(resolved, fs::canonicalize(root.path().join("other")).unwrap());
        assert_eq!(fs::read(resolved.join("x.txt")).unwrap(), b"from-other");

        let spec = make_source_spec(root.path(), OsStr::new("dir/link/../x.txt")).unwrap();
        assert_eq!(fs::read(&spec.open_path).unwrap(), b"from-other");
        require_plan_path_names_source(&spec, root.path()).unwrap();
    }
}
