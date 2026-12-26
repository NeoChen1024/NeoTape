# Appendix: Layout Examples

Status: non-normative.

## Single-Volume Archive (Normal Case)

A single-volume archive fitting on one tape:

```text
Tape:

File 0:   Slice 0 tape file
          +-- ch_metadata Frame (END, slice=0, channel-frame-seq=0)
          +-- ch_content Frame (slice=0, channel-frame-seq=0)
          +-- payload bytes
          +-- ch_content Frame (slice=0, channel-frame-seq=1)
          +-- payload bytes
          +-- ...
          +-- ch_content Frame (END, slice=0, channel-frame-seq=N)
          +-- payload bytes
filemark
File 1:   Slice 1 tape file
          +-- ch_content Frame (END, slice=1, channel-frame-seq=0)
          +-- payload bytes
filemark
File 2:   Archive End frame (END, SIDEBAND)
filemark
```

The metadata frame appears first because the archiver writes the catalog at the
start of slice 0; the format permits `ch_metadata` and `ch_content` frames to
interleave in any order.

An optional recovery bundle (plain pax tar) MAY sit as the first tape file
before slice 0. Readers skip prefix records by checking for NeoTape magic at
record boundaries and validating the candidate frame. They never scan arbitrary
byte offsets inside records.

## Metadata-Only Slice

A slice carrying only advisory metadata:

```text
File K:   Slice M tape file
          +-- ch_metadata Frame (slice=M, channel-frame-seq=0)
          +-- metadata payload (catalog entries)
          +-- ch_metadata Frame (slice=M, channel-frame-seq=1)
          +-- metadata payload
          +-- ch_metadata Frame (END, slice=M, channel-frame-seq=2)
          +-- metadata payload
filemark
```

No `ch_content` frames exist in this slice. `channel_frame_seq_num` increments
from `0` through `2` within `ch_metadata`.

## Multi-Volume Layout

A slice spanning two backend volumes:

```text
Tape 1:
File 0:   Slice 0 tape file
          +-- ch_content Frame (slice=0, channel-frame-seq=0, volume=1)
          +-- payload bytes
          ...
          +-- ch_content Frame (slice=0, channel-frame-seq=K, NOT END, volume=1)
          +-- payload bytes
~~EOT~~

Tape 2:
File 0:   Slice 0 tape file (resumed)
          +-- ch_content Frame (slice=0, channel-frame-seq=K+1, continued, volume=2)
          +-- payload bytes
          +-- ch_content Frame (END, slice=0, channel-frame-seq=N, volume=2)
          +-- payload bytes
filemark
File 1:   Slice 1 tape file
          ...
filemark
File 2:   Archive End frame (END, SIDEBAND)
filemark
```

- `global_frame_seq_num` continues across the volume boundary.
- `slice_seq_num` stays `0` on both volumes.
- `channel_frame_seq_num` continues within the same channel stream.
- `volume_seq_num` changes from `1` to `2` (advisory).

## Multiple Archives on One Tape

```text
... previous archive's Archive End frame ...
filemark
File X:   Slice 0 tape file (new archive_uid=B, vol_seq=1)
          ...
filemark
File Y:   Archive End frame (archive_uid=B)
filemark
File Z:   Slice 0 tape file (new archive_uid=C, vol_seq=1)
          ...
```

Each archive is independent and distinguished by `archive_uid`. `volume_seq_num`
restarts at `1` for each new archive (advisory).

## Frame Record Layout

Exact fixed-header field widths and offsets live in
[02-frame-header.md](02-frame-header.md). Every NeoTape record has this
structure:

```text
  +-- 512-byte Frame Header
  |       exact field layout: see 02-frame-header.md
  +-- frame_payload_size payload bytes
  +-- zero padding to volume_block_size_kib * 1024
```

## Lost Acknowledgement and Replay

Suppose frames 40 and 41 reached volume 1, but Archiver received only ACK 40
before the connection failed. Volume 2 may start by reissuing frame 41 with
`volume_seq_num = 2`, reusing its `logical_frame_hash` to recompute the 52-byte
`frame_hash` and optional `signature`, then continue with frame 42. A reader
that already accepted frame 41 verifies equal `logical_frame_hash` and emits
frame 41's payload only once. Any different payload at sequence 41 is a fatal
conflict.
