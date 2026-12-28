# Plan Metadata Format

Status: normative.

The `neotape-plan` command writes a machine-readable metadata stream (Plan v1)
that packs source filesystem trees into self-contained slices and freezes every
entry's metadata. Downstream tools stream this plan to build deterministic
POSIX pax slices without re-querying live filesystem metadata.

This chapter defines both the planning stream consumed by
`neotape-archiver --plan` and `mt-pax --plan` and the archive catalog stored in
`ch_catalog`.

Because the plan fixes slice boundaries, entry order, hardlink targets, and
entry attributes before archiving starts:

- An interrupted archive can resume from any slice boundary in O(1) metadata
  state without rescanning earlier slices on disk.
- If regular-file contents are unchanged, archiving the same plan again yields
  bit-for-bit identical `ch_content` and `ch_catalog` streams even if live
  timestamps, permissions, inode numbers, or user/group databases changed. With
  `--sparse` enabled, identical streams also require identical qualifying hole
  maps.
- Restoring a Plan v1 archive never requires the plan; `ch_catalog` remains
  advisory.

## Record Framing

Every record is a byte sequence terminated by `\0\n` (a NUL byte followed by a
newline byte). NUL cannot appear in POSIX pathnames, so `\0\n` is unambiguous
even when a path contains newlines.

A valid Plan v1 stream contains, in order:

1. A mandatory version header record: `/neotape-plan/1\0\n`.
2. Zero or one `/archive_name/<utf8>\0\n` record.
3. Zero or one `/created_utc/<int64_sec>\0\n` record.
4. Zero or one `/chdir/<path>\0\n` directive.
5. Zero or more **main entry records**, each followed immediately by zero to
   two **sub-entry records** in the exact order declared by `<ext>`.

Because `<ext>` declares every sub-entry up front, a streaming reader knows the
exact number and types of following sub-entry records without lookahead.

## Record Types

### `/neotape-plan/1\0\n`

Identifies Plan format version `1`. It MUST be the first record in every plan
stream and MUST appear exactly once. Readers MUST reject streams that omit it
or specify an unknown version.

### Plan Identity Records

Records 2 and 3 freeze the snapshot's operator-facing identity using the same
names and order as the Frame Header ([02-frame-header.md](02-frame-header.md)):

- **`/archive_name/<utf8>\0\n`** (optional, at most once): valid UTF-8 string
  of 1 to 63 bytes containing no NUL byte. Omit this record when `archive_name`
  is empty (`""`).
- **`/created_utc/<int64_sec>\0\n`** (optional, at most once): canonical signed
  decimal UTC Unix timestamp in `-2^63+1..=2^63-1`. Omit this record when
  `created_utc` is unspecified (`-2^63`).

`archive_uid` and `volume_block_size_kib` are intentionally excluded from Plan
v1 because they identify a concrete archive write instance rather than the
plan. `neotape-archiver` copies `archive_name` and `created_utc` from the plan
into every frame header, rejects conflicting command-line identity overrides,
and derives or accepts `archive_uid` per
[00-format-common.md](00-format-common.md#default-archive_uid-derivation).

### `/chdir/<path>\0\n`

Changes the working directory before opening source files. `<path>` is an
opaque POSIX pathname resolved by normal working-directory lookup, including
following a symlink to a directory.

`neotape-plan` emits `/chdir/` when `-C <dir>` is given. It MUST appear at most
once, after the plan identity records and before main entry records. If absent,
the archiver resolves entry paths relative to its own working directory.

### Main Entry Record

```text
/<slice>/<file_num>/<kind>/<ext>/<mode>/<size>/<mtime>/<uid>/<uname>/<gid>/<gname>/<rdev>/<blake3>/<filepath>\0\n
```

Parsers MUST split the first thirteen fields after the leading `/` at `/`
delimiters. Every remaining byte before `\0\n` forms `<filepath>`, including
additional `/` or `\n` bytes.

| #  | Field        | Description |
| -: | ------------ | ----------- |
| 1  | `<slice>`    | Slice number (`1..2^64-1` canonical decimal, 1-based; MUST NOT be `0`). |
| 2  | `<file_num>` | Entry index within `<slice>` (`1..2^64-1` canonical decimal, 1-based; MUST NOT be `0`). |
| 3  | `<kind>`     | Entry type: `f` regular file, `h` hardlink, `d` directory, `l` symlink, `c` char device, `b` block device, `p` FIFO. Unix domain sockets are skipped with a warning during scanning and MUST NOT appear in a plan. |
| 4  | `<ext>`      | Sub-entry flags (possibly empty `""`): subset of `lk` in strictly canonical order (`l`, then `k`) with no duplicates. |
| 5  | `<mode>`     | Permission and special-mode bits (`S_ISUID \| S_ISGID \| S_ISVTX \| 0777`) in octal (`0000`–`7777`), excluding `S_IFMT`. Writers emit 4 octal digits; readers accept 1 to 4 octal digits. |
| 6  | `<size>`     | Apparent file size in bytes (`0..2^64-1` decimal). MUST be `0` for every `<kind>` other than `f` (including `h`). |
| 7  | `<mtime>`    | Modification time as `<sec>` or `<sec>.<nsec>`, or `""` when unset. `<sec>` is signed decimal (`-2^63..2^63-1`); `.<nsec>` is 9 ASCII digits (`000000000`–`999999999`) forward from `<sec>` (writers SHOULD omit `.<nsec>` when `0`). `""` is distinct from Unix epoch `0`. Access time and status-change time are omitted. |
| 8  | `<uid>`      | Numeric owner user ID (`0..2^32-1` decimal), or `""` when unset. |
| 9  | `<uname>`    | Owner user name without `/` or NUL (`""` when unknown or unset). |
| 10 | `<gid>`      | Numeric group ID (`0..2^32-1` decimal), or `""` when unset. |
| 11 | `<gname>`    | Group name without `/` or NUL (`""` when unknown or unset). |
| 12 | `<rdev>`     | Device numbers `<major>:<minor>` (two `0..=2097151` decimals, matching USTAR octal `0..=0o7777777`) when `<kind>` is `c` or `b`; MUST be `""` for all other `<kind>` values. |
| 13 | `<blake3>`   | Optional full-file BLAKE3 digest as 64 lowercase hex characters when `<kind> = f`; MUST be `""` when omitted or when `<kind> != f`. |
| 14 | `<filepath>` | Non-empty relative archive path (opaque bytes, no leading `/`, may include `/` and `\n`). |

Path bytes in `/chdir/`, `<filepath>`, and `/link/` targets are opaque and MUST
NOT be decoded, normalized, or re-encoded.

### Sub-Entry Records

Each letter in `<ext>` requires one matching sub-entry record immediately after
the main entry record, in canonical order (`l`, then `k`). Sub-entry records
MUST NOT appear anywhere else.

| `<ext>` letter | Record syntax | Constraints |
| -------------- | ------------- | ----------- |
| `l` | `/link/<target_path>\0\n` | Mandatory when `<kind>` is `h` or `l`; prohibited for all other `<kind>` values. `<target_path>` is non-empty opaque bytes before `\0\n`. |
| `k` | `/nlink/<count>\0\n` | Source link count (`st_nlink`) as canonical decimal in `2..2^64-1`. Prohibited when link count is `1` or when `<kind>` is `h` or `d`. |

Extended attributes, POSIX/NFSv4 ACLs, and filesystem flags are intentionally
outside NeoTape Plan v1 and `payload_pax`.

## Slice Self-Containment and Hardlink Scoping

For `<kind> = l`, `<target_path>` is the raw symbolic link target (relative or
absolute).

For `<kind> = h`, `<target_path>` MUST equal the `<filepath>` of an earlier
entry in the **same `<slice>`** with a smaller `<file_num>` and `<kind>`
neither `h` nor `d`. Cross-slice hardlinks are prohibited:

- A planner SHOULD place links to the same source inode into one slice when
  slice-size and memory bounds allow.
- If links to the same inode fall in different slices, the first link in each
  slice MUST be emitted as a standalone entry (such as `<kind> = f` with full
  `<size>`), and only later links in that same slice use `<kind> = h`.

A planner MUST emit the `k` sub-entry for any entry that can be named by a
later `<kind> = h` record. A reader MUST reject any `<kind> = h` whose
`<target_path>` was not seen earlier in the same slice with a `k` sub-entry.

A reader MAY bound memory used for this per-slice target set. The limit MUST
allow at least one `<filepath>`. If a slice exceeds the limit:

- An archive-producing reader MUST reject the plan.
- A listing-only reader MAY continue after issuing a warning, skipping further
  `h` target checks for the remainder of that slice.

A planner SHOULD close a slice before its metadata exceeds the planner's
metadata buffer limit (default 256 MiB) so readers with the same limit can
process it.

## Ordering and Structural Validation

Unsigned integer fields (`slice`, `file_num`, `size`, `uid`, `gid`, `major`,
`minor`, `nlink`) use canonical ASCII decimal digits with no leading signs,
whitespace, or leading zeroes (except `0`). Readers MUST reject out-of-range
numbers, invalid octal `<mode>`, malformed timestamps or digests, unknown
`<kind>` or `<ext>` letters, out-of-order or duplicate `<ext>` letters, missing
or extra sub-entry records, and wrong field counts.

In a complete planning stream:

- Slices start at `1`, are contiguous, and increase by `1`.
- Within each slice, `file_num` starts at `1` and increments by `1` for each
  main entry record. Sub-entry records do not increment `file_num`.
- Entry records for a slice MUST be contiguous.

Catalog records in `ch_catalog` are parsed across concatenated `ch_catalog`
payloads; a single record may cross NeoTape frame boundaries.

## NeoTape PAX Encoding Profile

All NeoTape `payload_pax` writers (both plan-driven and unplanned `mt-pax` and
`neotape-archiver`) follow these exact rules so any conforming implementation
produces bit-for-bit identical bytes for the same entry metadata and content:

1. **Source of metadata**: in plan mode, every USTAR and PAX header field comes
   solely from the plan entry (distinguishing unset `""` from `0`), and writers
   MUST NOT query live filesystem metadata (`lstat`, `readlink`, or user/group
   lookups). In unplanned mode, writers populate the same entry fields from
   live filesystem metadata and apply the identical encoding rules below.
2. **USTAR 512-byte header fields**:
   - `name` (`0..100`) and `prefix` (`345..500`): if `<filepath>` contains only
     ASCII bytes (`0x01..=0x7f`) and has length `<= 100`, store it in `name`
     with zero padding and leave `prefix` all zero. Otherwise, if `<filepath>`
     is ASCII and has a `/` at index `i` with `1 <= i <= 155` and
     `1 <= len - i - 1 <= 100`, split at the largest such `i` into
     `prefix = path[..i]` and `name = path[i+1..]`. Otherwise emit PAX `path`,
     copy the first `min(len, 100)` bytes into `name`, and leave `prefix` zero.
   - `mode` (`100..108`): 7 zero-padded octal digits of `mode & 0o7777` + NUL.
   - `uid` (`108..116`) and `gid` (`116..124`): if unset, `"0000000\0"`. If
     `<= 0o7777777`, 7 zero-padded octal digits + NUL. If `> 0o7777777`, write
     `"0000000\0"` in USTAR and emit PAX `uid` or `gid` in canonical decimal.
   - `size` (`124..136`): `"00000000000\0"` for non-regular entries. For
     `<kind> = f` with `size <= 0o77777777777`, 11 zero-padded octal digits +
     NUL. For `size > 0o77777777777`, write `"00000000000\0"` in USTAR and emit
     PAX `size` in canonical decimal.
   - `mtime` (`136..148`): if unset, `"00000000000\0"` with no PAX `mtime`. If
     `0 <= sec <= 0o77777777777` and `nsec == 0`, 11 zero-padded octal digits +
     NUL with no PAX `mtime`. Otherwise write 11 octal digits of `sec` if in
     `0..=0o77777777777` (else `"00000000000\0"`) and emit PAX `mtime`:
     - If `nsec == 0`: signed decimal `<sec>`.
     - If `sec >= 0` and `nsec > 0`: `<sec>.<frac>` where `<frac>` is the
       9-digit `nsec` with trailing ASCII zeroes trimmed.
     - If `sec < 0` and `nsec > 0`: `-<abs_sec>.<frac>` where
       `abs_sec = (-(sec + 1))` computed as an unsigned 64-bit magnitude (safe
       at `sec = -2^63`) and `<frac>` is `1_000_000_000 - nsec` formatted to 9
       digits with trailing ASCII zeroes trimmed (so `-1` sec + `250000000`
       nsec encodes as `-0.75`).
     - Interoperability note: this decimal encoding matches POSIX.1-2001 and
       GNU `tar 1.35`. `bsdtar 3.8.11` (libarchive) applies the negative sign
       only to the integer part when parsing negative sub-second PAX `mtime`
       values (restoring `-0.75` as `+0.75` and `-1.25` as `-0.75`), while
       restoring negative whole seconds and positive sub-second timestamps
       accurately. NeoTape preserves the standard decimal encoding rather than
       truncating archive metadata for a reader defect.
   - `chksum` (`148..156`): unsigned sum of all 512 header bytes (with
     `148..156` treated as `0x20` spaces), formatted as 6 zero-padded octal
     digits + NUL + space (`"012345\0 "`).
   - `typeflag` (`156`): `'0'` (`f`), `'1'` (`h`), `'2'` (`l`), `'3'` (`c`),
     `'4'` (`b`), `'5'` (`d`), `'6'` (`p`).
   - `linkname` (`157..257`): all zero unless `<kind>` is `h` or `l`. For `h`
     or `l`, if `<target_path>` is ASCII and `<= 100` bytes, store in
     `linkname` with zero padding; otherwise copy the first `min(len, 100)`
     bytes into `linkname` and emit PAX `linkpath`.
   - `magic` (`257..263`): `"ustar\0"`; `version` (`263..265`): `"00"`.
   - `uname` (`265..297`) and `gname` (`297..329`): all zero when empty. If
     ASCII and `<= 31` bytes, store with zero padding. Otherwise store the
     first `min(len, 31)` bytes with NUL termination and emit PAX `uname` or
     `gname`.
   - `devmajor` (`329..337`) and `devminor` (`337..345`): all zero for
     non-device entries; 7 zero-padded octal digits + NUL for `c` and `b`
     (`0..=0o7777777`).
   - `pad` (`500..512`): all zero.
3. **PAX extended header (`typeflag = 'x'`)**:
   - Emitted only when at least one PAX keyword is required for the entry.
   - `hdrcharset=BINARY` is emitted if and only if any of `path`, `linkpath`,
     `uname`, or `gname` contains invalid UTF-8 bytes; valid UTF-8 entries omit
     `hdrcharset`. (Note: extracting UTF-8 entries with `bsdtar` requires a
     UTF-8 locale such as `C.UTF-8`; GNU `tar` emits a benign warning on
     `hdrcharset=BINARY` while preserving the raw pathname bytes.)
   - Keywords appear in this exact order (omitting unused keys): `hdrcharset`,
     `GNU.sparse.major`, `GNU.sparse.minor`, `GNU.sparse.name`,
     `GNU.sparse.realsize`, `gid`, `gname`, `linkpath`, `mtime`, `path`,
     `size`, `uid`, `uname`. Placing `hdrcharset=BINARY` first ensures parsers
     treat non-UTF-8 `GNU.sparse.name` values as raw bytes.
   - Each record is `<len> <key>=<value>\n` where `<len>` is the minimal
     canonical decimal byte count of the complete record including `<len>`.
   - The `'x'` USTAR header block itself uses deterministic constants:
     `name = "PaxHeaders/entry"` (zero-padded), `mode = "0000644\0"`,
     `uid = "0000000\0"`, `gid = "0000000\0"`, `mtime = "00000000000\0"`,
     `size` = 11 octal digits of PAX payload length + NUL, `chksum` computed by
     the standard USTAR checksum rule above, `typeflag = 'x'`,
     `magic = "ustar\0"`, `version = "00"`, and all remaining unspecified
     fields zero.
   - Both the `'x'` payload and any regular-file payload are zero-padded to a
     512-byte boundary.
4. **End-of-archive marker**: only the final slice appends the 1024-byte zero
   tar end-of-archive marker.
5. **Regular-file streaming and optional `GNU.sparse` 1.0 encoding**: only
   `<kind> = f` entries open source files on disk. By default, regular files
   stream sequentially as `<size>` logical bytes with no sparse map. If
   `--sparse` or `--zero-as-sparse` is enabled, the writer encodes qualifying
   files in POSIX PAX `GNU.sparse` 1.0 format. A file qualifies when `<size>`
   and at least one hole are at least `min_hole_size` bytes (default `64 KiB`):
   - Smaller holes coalesce into adjacent data segments. The encoder caps each
     file at `65536` segments and merges any remaining tail into the final
     segment to bound memory. Decoders enforce a maximum of `262144` segments,
     a `16 MiB` map size, and signed 64-bit file offsets (`<= 2^63 - 1`).
   - The PAX `'x'` header emits `GNU.sparse.major=1`, `GNU.sparse.minor=0`,
     `GNU.sparse.name=<filepath>`, and `GNU.sparse.realsize=<size>`. It omits
     `path` and sets the encoded USTAR/PAX `size` to
     `map_padded_len + sum(segment_lengths)`.
   - The USTAR `name` field stores the deterministic placeholder
     `GNUSparseFile.0/<basename>` truncated to 100 bytes with zero `prefix`
     (no PID).
   - The encoded payload begins with an ASCII map zero-padded to a 512-byte
     multiple. The map contains `<count>\n` followed by `<count>`
     `<offset>\n<numbytes>\n` pairs. If the file has zero data segments or ends
     in a hole, the map appends a `<size>\n0\n` sentinel included in `<count>`.
     Concatenated segment bytes and trailing 512-byte zero padding follow the
     map.
   - `<blake3>` verification and discrepancy checks always apply to the full
     `<size>` logical file content (hashing zero bytes for holes).
6. **Source-file discrepancies during backup**: if a `<kind> = f` file cannot
   open, ends with a byte count different from `<size>`, hits a read error, or
   fails a non-empty `<blake3>` check:
   - **Warning mode (default)**: the archiver emits a warning and preserves
     512-byte pax alignment. An unopenable file is skipped before writing its
     header; an oversized file is truncated to `<size>` bytes; a truncated or
     read-failed file is zero-padded (`0x00`) to `<size>` bytes; a `<blake3>`
     mismatch logs a warning. If a skipped file was the target of later
     `<kind> = h` entries in the same slice, the first openable `h` entry is
     promoted to a regular file using the skipped target's planned metadata,
     `<size>`, and `<blake3>`, and subsequent `h` entries link to that promoted
     path.
   - **Strict mode (optional)**: any open error, read error, size mismatch, or
     `<blake3>` mismatch aborts archiving immediately.

## Example

```text
/neotape-plan/1\0\n
/archive_name/work-2026-q4\0\n
/created_utc/1718400000\0\n
/chdir//data/work\0\n
/1/1/d//0755/0/1718400000/1000/alice/1000/staff///src\0\n
/1/2/f/k/0644/1234/1718400000.500000000/1000/alice/1000/staff//5079ee47bd2b280cfde66af2d277ac82f67e359d0f0502dcd62a8757b3c0b642/src/main.rs\0\n
/nlink/2\0\n
/1/3/h/l/0644/0/1718400000.500000000/1000/alice/1000/staff///share/also-main.rs\0\n
/link/src/main.rs\0\n
/1/4/l/l/0777/0/1718400000/0//0////docs/latest\0\n
/link/readme.txt\0\n
/1/5/f//0644/5678/1718400000/0//0////docs/readme.txt\0\n
```

## Catalog Role (`ch_catalog`)

A plan-driven archiver writes the Plan v1 stream byte for byte as the optional
leading `ch_catalog` tape file (`slice_seq_num = 0`) before slice 1. Catalog
readers list entries, inspect optional `<blake3>` digests, locate slices, and
ignore `/chdir/` directives.

An archive created without a plan is a single slice (`slice_seq_num = 1`) with
no catalog.
