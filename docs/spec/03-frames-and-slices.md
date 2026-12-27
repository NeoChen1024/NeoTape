# Frames, Slices, and Channels

Status: normative.

## Frame Model

Each Frame occupies one NeoTape record (`volume_block_size_kib * 1024` bytes):

```text
  +-- 512-byte Frame Header --+-- frame_payload_size payload bytes --+-- padding --+
  +---------------------------+--------------------------------------+-------------+
  <------------------------ volume_block_size_kib * 1024 -------------------------->
```

`frame_payload_size` MUST be less than or equal to
`(volume_block_size_kib * 1024) - 512`. For `ch_content` and `ch_catalog`,
every frame with `END = 0` MUST fill the entire payload area of its record.
Only the final frame of a stream (`END = 1`) may be short. A Frame MUST NOT
span multiple NeoTape records or multiple archive volumes. A partially written
Frame is not part of the archive.

## Archive Stream Structure

An archive is a strictly sequential series of non-interleaved streams:

```text
archive =
    [ optional ch_catalog stream (slice_seq_num = 0, own tape file) ]
    zero or more ch_content slices (slice_seq_num = 1, 2, ..., K; each its own tape file)
    mandatory archive_end frame (slice_seq_num = 0, own tape file)
```

Channels NEVER interleave. Every `ch_catalog` stream, every `ch_content` slice,
and the final `archive_end` frame occupies its own filemark-delimited tape file
(or continues in a new tape file when interrupted by EOT).

### Leading Archive Catalog (`ch_catalog`)

An archive MAY contain at most one `ch_catalog` stream. `ch_catalog` is an
archive-level stream, not a slice. If present, `ch_catalog` MUST appear before
the first `ch_content` slice (or before `archive_end` in a catalog-only
archive). Writers MUST NOT emit `ch_catalog` after `ch_content` has started.

- `slice_seq_num` MUST be `0` (archive-level; there is no slice `0`).
- `channel_frame_seq_num` starts at `1` and increments by `1` per frame.
- The final `ch_catalog` frame sets `END = 1` and ends with a tape filemark.

### Content Slices (`ch_content`)

A slice is a writer-declared content grouping identified by 1-based
`slice_seq_num` (`1`, `2`, ..., `K`). The presence or absence of a leading
`ch_catalog` stream never changes content slice numbers. Each slice carries one
`ch_content` stream of one or more frames:

- `slice_seq_num` always starts at `1` for the first content slice and
  increments by `1` for each new slice, matching Plan v1 `<slice>` one-to-one.
- `channel_frame_seq_num` starts at `1` on the first frame of each slice and
  increments by `1` within that slice.
- The final frame of the slice sets `END = 1` and ends with a tape filemark.

Both the leading `ch_catalog` stream and any `ch_content` slice MAY span
multiple backend volumes. Sequence continuity does not reset at a volume
boundary: `global_frame_seq_num`, `slice_seq_num`, and `channel_frame_seq_num`
continue across volumes.

For `payload_pax` archives produced from a plan
([09-plan-metadata.md](09-plan-metadata.md)), each slice's `ch_content` begins
and ends on a 512-byte pax entry boundary and hardlinks never cross slice
boundaries. Only the final slice ends with the 1024-byte zero tar
end-of-archive marker. Concatenating all slices yields one valid pax stream,
and an isolated non-final slice can be extracted by appending 1024 zero bytes.

## Channel Types

Channel values are assigned in
[02-frame-header.md](02-frame-header.md#channel-types): `ch_content`,
`ch_catalog`, and `archive_end`.

A normal payload reader such as `neotape-extractor` MUST emit only `ch_content`
payload bytes to its payload output. It MUST NOT mix `ch_catalog` bytes into
payload stdout.

`ch_catalog` frames are advisory in normal restore mode. The restore-mode
exception for damaged `ch_catalog` frames is defined in
[04-validation.md](04-validation.md#advisory-catalog-exception).

## Stream Boundaries

- `channel_frame_seq_num = 1`: first frame of `ch_catalog` or of a `ch_content`
  slice.
- `END = 1`: final frame of `ch_catalog` or of a `ch_content` slice.

| `channel_frame_seq_num` | `END` | Meaning |
| ----------------------- | ----- | ------- |
| `1` | `0` | First frame of a multi-frame stream. |
| `1` | `1` | Single-frame stream. |
| `>1` | `0` | Continuation frame. |
| `>1` | `1` | Final frame of a multi-frame stream. |

The `archive_end` frame sets `END = 1`, `SIDEBAND = 1`, `slice_seq_num = 0`,
and `channel_frame_seq_num = 0`.

## Per-Frame Integrity

Each frame is verified by `frame_hash` derived from `logical_frame_hash` and
`volume_seq_num`; see
[00-format-common.md](00-format-common.md#frame-hash-calculation). No separate
slice-level hash exists.

## Frame Sequence Numbering

Stream ordering, completion, and sequence rules apply to the logical frame
stream after verified replay suppression
([04-validation.md](04-validation.md#replayed-records)). All active sequence
numbers are 1-based `uint64` values; `0` means "not applicable" or
"unspecified":

- `volume_seq_num`: advisory 1-based backend volume ordinal (`1`, `2`, ...);
  `0` when unspecified.
- `global_frame_seq_num`: starts at `1` and increments by `1` for every unique
  logical frame, including `archive_end`. It does not reset across volumes.
- `slice_seq_num`: starts at `1` for the first `ch_content` slice and
  increments by `1` for each new slice. All frames in one slice carry the same
  `slice_seq_num`, even across volumes. `ch_catalog` and `archive_end` use `0`.
- `channel_frame_seq_num`: starts at `1` on the first frame of `ch_catalog` or
  of each `ch_content` slice and increments by `1` within that stream.
  `archive_end` uses `0`.

## Stream Completion

When the writer closes the leading `ch_catalog` stream or a `ch_content` slice:

1. The final frame of that stream sets `END = 1`.
2. The writer MUST NOT emit another frame for that stream after `END = 1`.
3. After committing all frames of the stream, the writer writes a filemark (or
   closes the spool file) to close its tape file.

## Archive End Frame

The Archive End control frame marks clean archive completion:

- `channel_type = archive_end` (`255`).
- `END = 1` and `SIDEBAND = 1` (plus `SIGNED = 1` when signed).
- `frame_payload_size = 0`.
- `slice_seq_num = 0` and `channel_frame_seq_num = 0`.
- `sideband_data` stores `total_slices`, `total_content_bytes`, and
  `archive_digest` over all `N = global_frame_seq_num - 1` preceding logical
  frames as defined in [02-frame-header.md](02-frame-header.md#sideband_data).
