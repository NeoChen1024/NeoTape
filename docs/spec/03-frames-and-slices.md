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
`(volume_block_size_kib * 1024) - 512`. For `ch_content` and `ch_metadata`,
every frame with `END = 0` MUST fill the entire payload area of its record.
Only the final frame of a channel within a slice (`END = 1`) may be short. A
Frame MUST NOT span multiple NeoTape records or multiple archive volumes. A
partially written Frame is not part of the archive.

## Slices and Channels

A slice is a writer-declared content grouping identified by `slice_seq_num`. A
slice consists of one or more frames:

```text
slice = any interleaving of
    [ one ch_metadata stream ]
    [ one ch_content stream ]
```

At least one frame must be present across all channels. Each channel forms at
most one stream per slice: its frames carry `channel_frame_seq_num` values `0`,
`1`, `2`, and so on, and its last frame sets `END = 1`. Frames from different
channels may interleave in any order. A slice MAY carry only `ch_metadata` or
only `ch_content`.

A slice MAY span multiple backend volumes. Sequence continuity does not reset
at a volume boundary: `global_frame_seq_num`, `slice_seq_num`, and
`channel_frame_seq_num` continue across volumes.

For `payload_pax` archives produced from a plan
([09-plan-metadata.md](09-plan-metadata.md)), each slice's `ch_content` begins
and ends on a 512-byte pax entry boundary and hardlinks never cross slice
boundaries. Only the final slice ends with the 1024-byte zero tar
end-of-archive marker. Concatenating all slices yields one valid pax stream,
and an isolated non-final slice can be extracted by appending 1024 zero bytes.

## Channel Types

Channel values are assigned in
[02-frame-header.md](02-frame-header.md#channel-types): `ch_content`,
`ch_metadata`, and `archive_end`.

A normal payload reader such as `neotape-extractor` MUST emit only `ch_content`
payload bytes. It MUST NOT emit `ch_metadata` bytes to stdout.

`ch_metadata` frames are advisory in normal restore mode. The restore-mode
exception for damaged `ch_metadata` frames is defined in
[04-validation.md](04-validation.md#advisory-metadata-exception).

## Channel Group Boundaries

- `channel_frame_seq_num = 0`: first frame of that channel in the slice.
- `END = 1`: final frame of that channel in the slice.

| `channel_frame_seq_num` | `END` | Meaning |
| ----------------------- | ----- | ------- |
| `0` | `0` | First frame of a multi-frame channel stream. |
| `0` | `1` | Single-frame channel stream. |
| `>0` | `0` | Continuation frame. |
| `>0` | `1` | Final frame of a multi-frame channel stream. |

The `archive_end` frame sets `END = 1`, `SIDEBAND = 1`, `slice_seq_num = 0`,
and `channel_frame_seq_num = 0`.

## Per-Frame Integrity

Each frame is verified by `frame_hash` derived from `logical_frame_hash` and
`volume_seq_num`; see
[00-format-common.md](00-format-common.md#frame-hash-calculation). No separate
slice-level hash exists.

## Frame Sequence Numbering

Channel ordering, completion, and sequence rules apply to the logical frame
stream after verified replay suppression
([04-validation.md](04-validation.md#replayed-records)):

- `global_frame_seq_num`: starts at `0` and increments by `1` for every unique
  logical frame, including `archive_end`. It does not reset across volumes.
- `slice_seq_num`: starts at `0` for the first slice and increments by `1` for
  each new slice. All frames in one slice carry the same `slice_seq_num`, even
  across volumes. `archive_end` uses `0`.
- `channel_frame_seq_num`: scoped to `(slice_seq_num, channel_type)`. It starts
  at `0` on the first frame of that channel in the slice and increments only
  within that channel. Interleaving another channel does not reset it.
  `archive_end` uses `0`.

All three sequence numbers are `uint64`.

## Slice Completion

When the writer closes a slice:

1. The final frame of every channel present in the slice sets `END = 1`. With
   interleaved channels, one channel may finish before the slice's final
   physical frame.
2. The writer MUST NOT emit another frame for a channel after that channel
   reaches `END = 1`.
3. After committing all frames of the slice, the writer writes a filemark (or
   closes the spool file) to close the slice tape file.

## Archive End Frame

The Archive End control frame marks clean archive completion:

- `channel_type = archive_end` (`255`).
- `END = 1` and `SIDEBAND = 1` (plus `SIGNED = 1` when signed).
- `frame_payload_size = 0`.
- `slice_seq_num = 0` and `channel_frame_seq_num = 0`.
- `sideband_data` stores `total_slices`, `total_content_bytes`, and
  `archive_digest` as defined in
  [02-frame-header.md](02-frame-header.md#sideband_data).

Because `archive_end` is a control frame identified by `channel_type`, its zero
`slice_seq_num` and `channel_frame_seq_num` are fixed control values, not
membership in slice 0.
