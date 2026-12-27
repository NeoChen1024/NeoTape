# Volume Layout

Status: normative.

This document describes the logical nesting and physical tape layout of NeoTape
archives: how archives, volumes, the optional catalog, slices, and frames map
to LTO tape files, filemarks, and spool files.

Exact fixed header offsets and channel values live in
[docs/spec/02-frame-header.md](02-frame-header.md).

## Hierarchy

```text
Archive (archive_uid)
  ├── [optional] Catalog (ch_catalog, slice_seq_num = 0)
  │       └── Frames (global_frame_seq_num, channel_frame_seq_num = 1..=M)
  ├── Slice 1..=K (ch_content, slice_seq_num = 1..=K)
  │       └── Frames (global_frame_seq_num, channel_frame_seq_num = 1..=N)
  └── Archive End control frame (archive_end, slice_seq_num = 0)

Physical placement: the ordered frames occupy one or more backend volumes.
The catalog and any slice may span volumes; a single frame may not.
```

- **Archive**: authoritative logical backup set identified by `archive_uid`.
- **Volume**: backend-defined physical or virtual container. `volume_seq_num`
  is advisory (1-based) and combines with `archive_name` as an operator-facing
  label.
- **Catalog**: optional leading `ch_catalog` stream (`slice_seq_num = 0`) in
  its own tape file ahead of slice 1.
- **Slice**: logical content grouping identified by 1-based `slice_seq_num`
  (`1`, `2`, and so on). A slice carries only `ch_content` frames and occupies
  its own tape file.
- **Frame**: concrete transport record carrying one `channel_type`, one
  1-based `global_frame_seq_num`, and `channel_frame_seq_num`.

## Physical Placement

```text
Physical Medium (LTO tape)
  └── (optional recovery bundle tape file, not NeoTape format)
  └── [optional filemark]
  └── Archive Volume (part of one archive on one medium)
  │     ├── [optional] Catalog tape file (ch_catalog, slice=0, END)
  │     ├── [optional filemark]
  │     ├── Slice 1 or continuation (tape file, ch_content frames, END)
  │     │     ├── ch_content Frame (volume_block_size_kib * 1024 bytes)
  │     │     │     ├── 512-byte Frame Header
  │     │     │     ├── payload bytes
  │     │     │     └── zero padding
  │     │     ├── ...
  │     │     └── final ch_content Frame with END
  │     ├── filemark
  │     ├── Slice 2 (tape file)
  │     ├── filemark
  │     ├── ...
  │     └── Archive End frame (tape file, single NeoTape record)
  └── filemark
  └── (next archive instance, if capacity remains)
```

- **Physical Medium**: sequential storage medium holding one or more archive
  volumes. Readers ignore any non-NeoTape prefix before the first NeoTape
  frame.
- **Tape file**: filemark-delimited region used for the optional catalog, each
  content slice, and the Archive End frame.
- **NeoTape record**: single `volume_block_size_kib * 1024`-byte block written
  to tape or stored in a spool file.
- **Frame**: one NeoTape record. Backend record boundaries or the decoded
  record size delimit frames; `frame_payload_size` does not locate the next
  frame.
- **Volume boundary**: backend or operator event such as changing tapes after
  EOT. Sequence continuity—not `volume_seq_num`—verifies logical order.

## No Volume Header

NeoTape has no dedicated Volume Header tape file. The first NeoTape record on a
new volume may start the catalog, continue the catalog, start a slice, continue
an interrupted slice, replay an unacknowledged suffix, or hold only
`archive_end`. Every frame repeats the entire archive-constant prefix
(`0..160`) and `volume_seq_num`, so readers can parse any single frame
independently.

Within one backend volume, all frames of an archive SHOULD share the same
`volume_seq_num`. A reader MAY warn if `volume_seq_num` changes inside one
backend volume.

## Single-Volume Tape Layout (Normal Case)

```text
[optional recovery bundle]
[optional filemark]
File 0:   Catalog tape file (optional)
          ├─ ch_catalog Frame (slice=0, channel-frame-seq=1, global=1)
          └─ final ch_catalog Frame (END, slice=0, channel-frame-seq=M)
filemark
File 1:   Slice 1 tape file
          ├─ ch_content Frame (slice=1, channel-frame-seq=1)
          ├─ ch_content Frame (slice=1, channel-frame-seq=2)
          ├─ ...
          └─ final ch_content Frame with END
filemark
File 2:   Slice 2 tape file
          ...
filemark
File N:   Archive End frame (END, SIDEBAND, slice=0, channel-frame-seq=0)
filemark
```

Filemarks delimit tape files, not individual frames. Each stream occupies its
own tape file and MUST contain at least one frame.

## Multi-Volume Tape Layout

When an archive spans multiple tapes:

**Tape 1:**

```text
Catalog tape file (complete)
filemark
Slice 1 tape file (complete)
filemark
Slice 2 tape file (payload starts, EOT before END)
~~EOT~~
```

**Tape 2:**

```text
Slice 2 tape file (continuation, END)
filemark
Slice 3 tape file (END)
filemark
Archive End frame (END, SIDEBAND)
filemark
```

If EOT interrupts the catalog tape file or a slice tape file, the next volume
continues that stream in a new tape file. If EOT interrupts a single NeoTape
record, that partial record is not committed and the next volume writes that
frame again from byte 0.

## Multiple Archives on One Tape

A physical tape may hold multiple complete archives sequentially:

```text
... previous archive completed ...
filemark
[optional Catalog tape file]
[optional filemark]
Slice 1 tape file
filemark
...
filemark
Archive End frame
filemark
[optional Catalog tape file (next archive_uid)]
...
```

Each archive has an independent `archive_uid`. Readers locate target archives
by scanning forward across tape files and matching `archive_uid`.

## EOT Continuation Rules

When the writer hits physical EOT or a configured capacity limit:

1. **Frame write incomplete or uncommitted**: A frame is committed only after
   its full `volume_block_size_kib * 1024`-byte record writes cleanly. The next
   volume MUST reissue the same logical frame from byte 0. Every byte of the
   logical frame (`0..160`, `168..408`, and `512..end`) stays identical; only
   `volume_seq_num`, `frame_hash` (derived from the unchanged
   `logical_frame_hash` and new `volume_seq_num`), and optional `signature`
   change.
2. **Frame committed and acknowledged**: The next volume continues with the
   next logical frame. A committed frame MUST NOT repeat only because a
   trailing filemark failed. If an acknowledgement was lost, the producer MAY
   replay the unacknowledged suffix under [07-tcp-protocol.md](07-tcp-protocol.md)
   and readers verify equivalence under
   [04-validation.md](04-validation.md#replayed-records).
3. **`END` frame committed, stream filemark missing**: The catalog or slice
   stream is logically complete. The next volume advances to the next stream or
   `archive_end`. The missing filemark is a media-layout anomaly.
4. **`archive_end` frame uncommitted**: The archive is not cleanly complete.
   The next volume writes `archive_end`.
5. **`archive_end` committed, trailing filemark missing**: The committed
   `archive_end` remains a valid logical completion marker. The missing
   filemark is a media-layout failure, not payload incompleteness.

In the socket writing pipeline, the Writer MUST send `ack_frame` only after the
complete record is committed to the target medium.
