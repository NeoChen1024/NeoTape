# Plan Metadata Format

Status: normative.

The `neotape-plan` command emits a machine-readable metadata stream describing
how source filesystem trees are packed into self-contained slices and freezing
the metadata of every archived entry. Downstream tools consume this stream to
produce deterministic pax slices without re-querying filesystem metadata.

This chapter is the authoritative source for both the planning stream consumed
by `neotape-archiver --plan` / `mt-pax --plan` and the archive catalog written
into `ch_metadata`.

The plan fixes slice boundaries, entry ordering, hardlink targets, and entry
attributes before archiving starts. Consequently:

- An interrupted archive can be resumed from the start of any slice in $O(1)$
  metadata state without rescanning earlier slices on disk.
- Provided regular-file contents are unchanged, archiving the same plan again
  yields a bit-for-bit identical `ch_content` and `ch_metadata` stream even if
  filesystem timestamps, permissions, extended attributes, inode numbers, or
  host user/group databases changed after planning.
- The plan is not required to restore an existing archive.

## Record Framing

Every record is a byte sequence terminated by `\0\n` (NUL byte followed by
newline). NUL cannot appear in POSIX file paths, so `\0\n` is an unambiguous
record separator even when paths contain embedded newlines.

Each logical item in the stream is one of:

1. An optional `/chdir/<path>\0\n` **directive** at the start of the stream.
2. A **main entry record** whose leading component after the initial `/` is a
   decimal `<slice>` number, immediately followed by zero to five **sub-entry
   records** in the exact order and count declared by the main entry's `<ext>`
   field.

Because `<ext>` declares every following sub-entry record up front, a streaming
parser knows the exact number and types of sub-entry records to read without
lookahead.

## Record Types

### `/chdir/<path>\0\n`

Changes the working directory before opening source files. `<path>` is a
filesystem path to a directory, resolved using normal working-directory lookup,
including following a symlink to a directory. A trailing `/` is not required to
follow such a symlink.

This directive is emitted whenever the user specified `-C <dir>` on the command
line. `/chdir/` MUST appear at most once and MUST be the first record in the
stream. All subsequent entry records are resolved relative to this directory.
If the stream has no `/chdir/` record, the archiver resolves entry records
relative to its own working directory.

### Main Entry Record

```text
/<slice>/<file_num>/<kind>/<ext>/<mode>/<size>/<mtime>/<atime>/<uid>/<uname>/<gid>/<gname>/<rdev>/<blake3>/<filepath>\0\n
```

Parsers MUST split the first fourteen fields after the initial `/` at `/`
delimiters; all remaining bytes before `\0\n` form `<filepath>`, including any
further `/` or `\n` bytes.

| # | Field | Description |
| --- | --- | --- |
| 1 | `<slice>` | Slice number (`0..2^64-1` decimal, 0-based, no leading zeroes except `0`). |
| 2 | `<file_num>` | Entry index within `<slice>` (`0..2^64-1` decimal, 0-based, no leading zeroes except `0`). |
| 3 | `<kind>` | Entry type: `f` regular, `h` hardlink, `d` directory, `l` symlink, `c` char device, `b` block device, `p` FIFO, `s` socket. |
| 4 | `<ext>` | Sub-entry indicator string (possibly empty `""`): subset of `lkfadnx` in strictly canonical order (`l`, `k`, `f`, `a`, `d`, `n`, `x`) with no duplicate letters. See [Sub-Entry Records](#sub-entry-records). |
| 5 | `<mode>` | Permission and special-mode bits (`S_ISUID \| S_ISGID \| S_ISVTX \| 0777`) in octal (`0000`–`7777`). File-type bits (`S_IFMT`) MUST NOT be included. Writers MUST emit 4 octal digits; readers MUST accept 1 to 4 octal digits in `0..07777`. |
| 6 | `<size>` | Apparent file size in bytes (`0..2^64-1` decimal). MUST be `0` for every `<kind>` other than `f` (including `h`). |
| 7 | `<mtime>` | Modification time as `<sec>` or `<sec>.<nsec>`, or `""` when unset. `<sec>` is a signed decimal integer in `-2^63..2^63-1`; `.<nsec>` is 9 ASCII digits (`000000000`–`999999999`) representing nanoseconds forward from `<sec>` (writers SHOULD omit `.<nsec>` when `0`). Empty `""` denotes unset and is distinct from Unix epoch `0`. |
| 8 | `<atime>` | Access time encoded identically to `<mtime>`, or `""` when unset. (`ctime` is intentionally omitted.) |
| 9 | `<uid>` | Numeric owner user ID (`0..2^32-1` decimal), or `""` when unset. |
| 10 | `<uname>` | Owner user name without `/` or NUL (`""` when unknown or unset). |
| 11 | `<gid>` | Numeric group ID (`0..2^32-1` decimal), or `""` when unset. |
| 12 | `<gname>` | Group name without `/` or NUL (`""` when unknown or unset). |
| 13 | `<rdev>` | Device numbers `<major>:<minor>` (two `0..2^32-1` decimal integers) when `<kind>` is `c` or `b` (mandatory for `c`/`b`; MUST be `""` for all other `<kind>` values). |
| 14 | `<blake3>` | Optional full-file BLAKE3 digest as 64 lowercase hex characters (`0-9a-f`) when `<kind> = f`; MUST be `""` when not computed or when `<kind> != f`. |
| 15 | `<filepath>` | Non-empty relative archive path (opaque bytes, no leading `/`, may include `/` and `\n`). |

Path bytes in `<path>`, `<filepath>`, and `/link/` targets are opaque and MUST
NOT be decoded, normalized, or re-encoded.

### Sub-Entry Records

Each character in `<ext>` requires exactly one corresponding sub-entry record
immediately after the main entry record, in the exact order listed in `<ext>`.
Sub-entry records MUST NOT appear anywhere else in the stream.

| `<ext>` letter | Record syntax | Constraints |
| --- | --- | --- |
| `l` | `/link/<target_path>\0\n` | Mandatory when `<kind>` is `h` or `l`; prohibited for all other `<kind>` values. `<target_path>` is non-empty opaque bytes after `/link/` up to `\0\n`. |
| `k` | `/nlink/<count>\0\n` | The link count of the file (`st_nlink`) when the planner read it. `<count>` is a canonical decimal integer in `2..2^64-1`. Prohibited when the link count is 1. Prohibited when `<kind>` is `h` or `d`. |
| `f` | `/fflags/<text>\0\n` | Non-empty comma-separated file-flag list (e.g. `nodump,uchg`), containing no `/`, `\n`, or NUL. Prohibited when the entry has no flags. |
| `a` | `/acl:access/<text>\0\n` | Non-empty single-line compact POSIX.1e access ACL text after `/acl:access/`. Prohibited when only base `<mode>` permissions apply. |
| `d` | `/acl:default/<text>\0\n` | Non-empty single-line compact POSIX.1e default ACL text after `/acl:default/`. Permitted only when `<kind> = d`. |
| `n` | `/acl:nfs4/<text>\0\n` | Non-empty single-line compact NFSv4 ACL text after `/acl:nfs4/`. Mutually exclusive with `a` and `d`. |
| `x` | `/xattr/<k1_hex>:<v1_hex>[/<k2_hex>:<v2_hex>...]\0\n` | One or more `/`-separated extended attributes. `<name_hex>` is non-empty even-length lowercase hex of the raw attribute name bytes; `<value_hex>` is even-length lowercase hex of the raw value bytes (empty `""` for a 0-byte value). Pairs MUST be sorted in strictly increasing unsigned-byte lexicographical order of the decoded raw attribute names, with no duplicate names. |

## Slice Self-Containment and Hardlink Scoping

For `<kind> = l`, `<target_path>` in `/link/<target_path>\0\n` is the raw
symbolic link target (relative or absolute).

For `<kind> = h`, `<target_path>` MUST equal the `<filepath>` of an earlier
entry in the **same `<slice>`** (with a smaller `<file_num>`, and `<kind>`
neither `h` nor `d`). Cross-slice hardlinks are prohibited:

- A planner SHOULD group hardlinks to the same source inode into the same slice
  when its memory and slice-size bounds permit.
- If links to the same source inode land in different slices, the first
  occurrence in each slice MUST be emitted as a standalone entry (e.g.
  `<kind> = f` with its full `<size>`), and only subsequent occurrences within
  that same slice use `<kind> = h`.

A planner MUST write the `k` sub-entry for an entry that is the target of a
`<kind> = h` record. The archiver uses the link count to find the entries that
later `h` records can name.

A reader MUST reject a `<kind> = h` record whose `<target_path>` is not the
`<filepath>` of an earlier entry of the same slice that has the `k` sub-entry.
For this check, a reader keeps the `<filepath>` of each entry of the current
slice that has the `k` sub-entry.

A reader MAY limit the memory that it uses for this check in one slice. The
limit MUST allow a minimum of one `<filepath>`. If a slice needs more than the
limit, the reader acts as follows:

- A reader that produces an archive from the plan MUST reject the plan.
- A reader that only shows the records MAY continue. It then MUST give a
  warning, and it does not check the `h` records of the remaining part of that
  slice.

A planner SHOULD end a slice before the plan metadata of the slice is larger
than the limit of the planner. A reader with the same limit can then read each
slice of that planner. The default limit of `neotape-plan` and of the readers
is 256 MiB.

## Ordering and Structural Validation

Unsigned integer fields (`slice`, `file_num`, `size`, `uid`, `gid`, device
`major`/`minor`) use canonical ASCII decimal digits without leading signs or
whitespace. Readers MUST reject out-of-range numbers, invalid octal `<mode>`
values, malformed timestamps or digests, unknown `<kind>` or `<ext>` letters,
out-of-order or duplicate `<ext>` letters, missing or unexpected sub-entry
records, and records with malformed field counts.

In a complete planning stream:

- Slices start at `0`, are contiguous, and appear in increasing order.
- Within each slice, `file_num` starts at `0` and increments by `1` for each
  main entry record (sub-entry records do not increment `file_num`).
- Entry records for a slice MUST be contiguous.

Catalog records in `ch_metadata` are parsed after concatenating the slice's
`ch_metadata` payloads; a record may cross NeoTape frame boundaries.

## Authoritative Metadata and Source-Read Semantics

When creating a `payload_pax` archive from a plan:

1. **Metadata construction:** Every pax entry header MUST be populated solely
   from the plan's main entry and sub-entry fields (distinguishing unset `""`
   fields from `0` so generated pax extended headers remain deterministic). The
   archiver MUST NOT consult live filesystem metadata (`lstat`, `readlink`,
   `llistxattr`, ACL queries, or user/group lookups).
2. **Regular-file streaming and sparse files:** Only `<kind> = f` entries open
   the source file on disk. Sparse hole maps are not part of the plan; regular
   files are streamed sequentially as `<size>` logical bytes.
3. **Source-file discrepancies during backup:** If a `<kind> = f` file cannot be
   opened, yields an EOF byte count different from `<size>`, encounters a read
   error, or fails to match a non-empty `<blake3>`:
   - **Warning mode (default):** The archiver MUST emit a diagnostic warning and
     preserve valid 512-byte pax header alignment for the rest of the archive:
     an unopenable file is skipped before writing its pax header; an oversized
     file (`actual > <size>`) is truncated to `<size>` bytes; a truncated or
     mid-read-failed file (`actual < <size>`) is zero-padded (`0x00`) to
     `<size>` bytes; a `<blake3>` mismatch is reported as a warning.
     If the skipped file is the target of `<kind> = h` records, no pax
     entry can name it. The archiver then stores the first of these `h`
     entries that it can open as a regular file. This regular file has the
     path of the `h` entry. Its other fields, with `<size>`, `<blake3>` and
     the `ext` metadata, are those of the skipped target. The later `h`
     entries of that target name this regular file as their hardlink target.
   - **Strict mode (optional):** Any open error, read error, byte-count
     mismatch, or `<blake3>` mismatch MUST immediately abort archiving as a
     fatal error.

## Example

```text
/chdir//home/user\0\n
/0/0/d//0755/0/1718400000/1718400000/1000/neo_chen/1000/neogroup///src/\0\n
/0/1/f/x/0644/1234/1718400000.500000000/1718400000/1000/neo_chen/1000/neogroup//e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855/src/main.c\0\n
/xattr/757365722e6d696d65:746578742f782d63\0\n
/0/2/h/l/0644/0/1718400000.500000000/1718400000/1000/neo_chen/1000/neogroup///share/also-main.c\0\n
/link/src/main.c\0\n
/0/3/l/l/0777/0/1718400000//0//0////docs/latest\0\n
/link/readme.txt\0\n
/0/4/f//0644/5678/1718400000//0//0////docs/readme.txt\0\n
```

## Catalog Role (`ch_metadata`)

The plan metadata stream serves a dual purpose:

1. **Planning and deterministic header source** — the archiver reads records to
   determine slice boundaries, entry order, and exact pax entry metadata.
2. **Catalog** — a plan-driven archiver writes the plan stream, byte for byte,
   as the leading `ch_metadata` run of slice 0. A reader can list planned
   entries, inspect optional `<blake3>` file digests when present, find the
   slice holding a path, or display expected progress without reading
   `ch_content`.

The catalog describes the whole archive: each entry record's `<slice>` field is
the `slice_seq_num` of the slice that carries the entry, independent of the
slice whose `ch_metadata` stream carries the record. The archiver writes the
catalog once, in slice 0.

`/chdir/` directives are written with the rest of the plan. They name
directories on the archiving host and are planning-only instructions; catalog
readers MUST ignore them.

An archive created without a plan is a single slice and carries no catalog.
