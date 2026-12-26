# Path Handling Pitfalls

## Tar-Compatible Archive Paths

NeoTape archive paths follow the `bsdtar` and GNU `tar` convention:

- **Relative paths** stay as typed (`c/b/b` stores `c/b/b`).
- **Absolute paths** strip only the leading `/` (`/tmp/foo` stores `tmp/foo`).
- **No prefix stripping**: the tool never removes a common prefix or first
  component.

`SourceSpec` stores two fields: `archive_prefix` (the user argument with
leading and trailing `/` removed) and `open_path` (the path used to open and
traverse source files).

### What Not to Do

- Do not strip a leading directory component automatically.
- Do not prepend `./` to archive paths.
- Do not resolve `-C <dir>` to an absolute path before writing `/chdir/`.
  Store the raw `-C` argument bytes and pass them to `chdir` and
  `/chdir/<raw>\0\n`.

## `-C` (`--directory`) Behavior

`-C` changes the working directory before scanning. It does not change the
archive path prefix. Running with `-C /some/dir src/` opens files under
`/some/dir/src` and stores them under `src/...`.

## `archive_path_for_source` Rules

- **Root entry** (the source argument itself): `archive_prefix` alone, with no
  trailing `/` and no `./`.
- **Child entry**: `archive_prefix / child_rel`, where `child_rel` is the clean
  relative path from `open_path`.

## Pathnames Are Opaque Bytes

On POSIX filesystems, a pathname is an arbitrary non-empty byte sequence
without NUL bytes; it is not guaranteed to be valid UTF-8. NeoTape preserves
pathname, symlink target, and hardlink target bytes verbatim in both Plan v1
records and `payload_pax` streams.

In Rust, keep filesystem names as `OsStr` / `OsString` / `PathBuf` / `&[u8]`
and keep UTF-8 protocol fields (such as `archive_name`) as `str` / `String`.
Never round-trip filesystem pathnames through `to_string_lossy()` before
writing them into plans or pax headers.

### Conditional `hdrcharset=BINARY` in PAX

NeoTape's built-in POSIX pax encoder writes `hdrcharset=BINARY` in an entry's
PAX extended header (`typeflag = 'x'`) **if and only if** at least one of
`path`, `linkpath`, `uname`, or `gname` for that entry contains invalid UTF-8
bytes:

- **Valid UTF-8 entries** omit `hdrcharset=BINARY`, matching standard POSIX
  PAX defaults and maintaining maximum compatibility with `bsdtar`, GNU `tar`,
  and other standard tar readers.
- **Non-UTF-8 entries** (such as legacy CP932 or mixed-encoding trees) emit
  `hdrcharset=BINARY` together with raw byte `path` / `linkpath` values so
  compatible readers such as `bsdtar` recover the exact original bytes without
  locale conversion or lossy replacement.

Plan v1 records follow the same rule: `/chdir/`, `<filepath>`, and `/link/`
values are raw opaque bytes terminated by `\0\n`. Parsers never decode,
normalize, or re-encode those bytes.

Diagnostics and terminal output MUST escape control bytes, invalid UTF-8 bytes,
and invisible or bidirectional text-reordering code points before printing
paths to stderr or stdout. Display escaping never modifies archived metadata.
