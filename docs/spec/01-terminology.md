# Terminology

Status: normative.

This document defines common NeoTape terms used across the active
specification. Exact byte layouts and filesystem naming grammars live in their
dedicated chapters.

## Hierarchy

### Archive

A complete NeoTape backup set, identified by `archive_uid` and optionally
labeled by `archive_name`.

An Archive may span one or more backend volumes.

### Physical Medium

A sequentially writable storage medium that stores NeoTape archive volumes.

For LTO deployments, a physical medium is usually one LTO tape cartridge. It
may hold zero, one, or more complete archives. NeoTape writes no medium-level
header; readers ignore any non-NeoTape prefix before the first NeoTape frame.

### Backend Volume (or Volume)

A backend-defined physical or virtual container. It is not an authoritative
logical record in the NeoTape stream. `volume_seq_num` is advisory and combines
with `archive_name` to form an operator-facing label
(`${archive_name} #${volume_seq_num}`).

### Tape File

A logical tape region delimited by LTO filemarks.

NeoTape uses tape files for coarse seekable boundaries such as slice tape files
and the Archive End frame. Frames inside a tape file are delimited by backend
record boundaries or the decoded record size. `frame_payload_size` counts
meaningful payload bytes and does not locate the next frame.

### Slice

A writer-declared content grouping, identified by 1-based `slice_seq_num` (`1`,
`2`, and so on).

A slice carries one `ch_content` stream of one or more frames. A slice MAY span
backend volumes.

### Frame

A fixed-size NeoTape transport record inside an archive volume.

Each Frame occupies one NeoTape record of `volume_block_size_kib * 1024` bytes.
It contains a 512-byte Frame Header, `frame_payload_size` payload bytes, and
zero padding to the end of the record. Explicit 1-based sequence numbers and
length fields chain frames together without parsing payload bytes.

### Channel

The logical role of a NeoTape frame stream: `ch_catalog` (archive-level),
`ch_content` (per-slice), or `archive_end` (archive-level control). Frames of
different channels NEVER interleave. `channel_frame_seq_num` starts at `1` on
the first frame of each `ch_catalog` or `ch_content` stream and uses `0` on
`archive_end`.

### `ch_content`

The ordered payload byte stream carried by the `ch_content` frames of one slice
(`slice_seq_num >= 1`). Normal payload readers such as `neotape-extractor` emit
only `ch_content` bytes.

### `ch_catalog`

The optional archive-level catalog byte stream (`slice_seq_num = 0`) stored in
its own leading tape file ahead of the first `ch_content` slice. It supports
listing, diagnostics, and slice selection. It is not part of the content stream
and is not required for basic restore correctness.

## Headers and Metadata

### Frame Header

The unified 512-byte fixed header at byte 0 of every NeoTape frame. It stores
archive identity, sequencing, channel type, payload size, flags, an optional
signature, and `frame_hash`. There is only one header layout: no separate
Volume Header or Archive End Header exists.

Exact field widths, order, and byte offsets live in
[02-frame-header.md](02-frame-header.md).

### Archive End Frame

The final clean archive-level control frame, with `channel_type = archive_end`.
An archive is not cleanly complete unless a valid Archive End frame appears
with `END = 1` and `SIDEBAND = 1`. It carries zero payload bytes
(`frame_payload_size = 0`) and stores the archive summary commitment
(`total_slices`, `total_content_bytes`, `archive_digest`) in `sideband_data`.

### Archive Catalog

Optional archive-level metadata listing the planned slices and authoritative
archived entry metadata of a plan-driven archive. The archiver writes the Plan
v1 stream as an optional leading `ch_catalog` tape file (`slice_seq_num = 0`)
before slice 1 (see [09-plan-metadata.md](09-plan-metadata.md)). For readers,
the catalog is an advisory index and is not required for basic restore
correctness.

## Payload Terms

### Payload

The byte stream transported by `ch_content` frames. `payload_kind` identifies
the content format (`payload_raw` or `payload_pax`), while the framing layer
transports opaque bytes without parsing payload internals.

## Frame Flags

### `END`

Frame flag indicating the final frame of a `ch_catalog` stream, the final frame
of a `ch_content` slice, or marking `archive_end`.

### `SIGNED`

Frame flag indicating that `signature` holds an Ed25519 signature for this
frame.

### `SIDEBAND`

Frame flag indicating that `sideband_data` holds channel-defined data. In
`header_version = 1`, `archive_end` requires `SIDEBAND = 1`, while `ch_content`
and `ch_catalog` require `SIDEBAND = 0`.

Exact flag bit assignments live in [02-frame-header.md](02-frame-header.md).

## Format Constructs

### NeoTape Record

A single `volume_block_size_kib * 1024`-byte block written to a tape device or
stored inside a spool file.

This is the fundamental I/O unit. Every frame header, payload chunk, and
padding region fits inside one NeoTape record.

### Fixed Header

The 512-byte fixed field area at the start of every `header_version = 1` frame;
see [02-frame-header.md](02-frame-header.md).

### Common Header Prefix

The leading 12 bytes shared by every NeoTape frame: `magic`, `header_version`,
`payload_kind`, and `volume_block_size_kib`.

A parser reads these 12 bytes to check the magic value, read the format
version, inspect the payload kind, and compute the record size.

## Integrity

### `logical_frame_hash`

Single-pass BLAKE3 digest of the full record with `volume_seq_num`, `signature`,
and `frame_hash` treated as zero. See
[00-format-common.md](00-format-common.md#logical-frame-hash).

### `frame_hash`

BLAKE3 digest binding `volume_seq_num` and `logical_frame_hash`, stored in the
final 32 bytes of the header. See
[00-format-common.md](00-format-common.md#frame-hash).

### `signature`

72-byte header field holding an 8-byte key ID and a 64-byte Ed25519 signature
over `"NeoTape-frame\0" || frame_hash` when `SIGNED` is set, and all zero
otherwise. See [00-format-common.md](00-format-common.md#signing-sequence).

## Encoding and Block Size

Datatypes (`nt_uid`, `nt_name`, `nt_hash`), empty-field rules, requirement
keywords, and block-size bounds live in
[00-format-common.md](00-format-common.md). Field widths, channel values, and
flag bits live in [02-frame-header.md](02-frame-header.md).

### `volume_block_size_kib`

The fixed NeoTape record size for an entire archive, encoded in KiB. The
decoded record size is `volume_block_size_kib * 1024` bytes. Every frame of the
archive repeats this value.

### Repeated Archive Identity Fields

Every frame repeats `payload_kind`, `volume_block_size_kib`, `archive_name`,
`archive_uid`, `base_archive_uid`, `created_utc`, and `volume_seq_num`. Any
single frame identifies its archive, optional parent archive, creation time,
content format, and record length on its own. `archive_uid` is the
authoritative identity; `archive_name` and `volume_seq_num` are
operator-facing.

## Spool Concepts

### Spool Directory

A directory representation of one or more virtual NeoTape volumes. Regular
files stand in for tape files and preserve tape-order record and frame
semantics.

Exact directory layout, filename grammar, and reader rules live in
[06-spool-dir.md](06-spool-dir.md).

### Spool File

A regular file inside a spool directory that corresponds to one NeoTape tape
file. Each file boundary represents a tape filemark.

### Virtual Tape

The model of treating a spool directory as an ordered, tape-like sequence of
files. Ordering, archive boundaries, and record framing follow
[06-spool-dir.md](06-spool-dir.md).

## Common Acronyms

| Acronym  | Expansion        | Notes |
| -------- | ---------------- | ----- |
| LTO      | Linear Tape-Open | Tape format family targeted by NeoTape. |
| BOT      | Beginning of Tape | Physical start of a tape medium. |
| EOT      | End of Tape      | Physical end of the writable region. |
| EOD      | End of Data      | Logical end of recorded data on tape. |
| filemark | —                | Tape marker delimiting coarse seekable tape files. |
| BLAKE3   | —                | Cryptographic hash used for frame integrity and archive UIDs. |

## Relationship Rules

- An **Archive** spans one or more **Backend Volumes**.
- A **Backend Volume** lives on one **Physical Medium** or virtual spool.
- A **Physical Medium** may hold multiple **Archive** instances sequentially.
- A **Backend Volume** holds a catalog tape file, complete slices, partial
  slices, or only an Archive End frame. Both the catalog and a slice may span
  volumes.
- An **Archive** holds at most one leading `ch_catalog` stream (before slice 1)
  followed by zero or more `ch_content` slices (`slice_seq_num = 1, 2, ...`).
- Channels NEVER interleave. Each `ch_catalog` stream and each `ch_content`
  slice occupies its own tape file.
- A **Frame** occupies exactly one **NeoTape Record**.
- A normal payload reader emits only `ch_content` payload bytes.
- Clean archive completion requires a valid **Archive End** frame.
