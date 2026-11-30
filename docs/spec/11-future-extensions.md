# Future Extensions

Status: extension ideas; non-normative.

This document collects extension ideas and planned companion specifications for
future NeoTape iterations. They are not part of the active normative format
until promoted into their dedicated specification chapters.

## Off-Media Archive Summary Report (TODO)

Define a standard off-media archive summary report emitted by
`neotape-archiver` / `neotape-raw-store` alongside an archive run (for operator
records, tape-box labeling, and fast partial-restore lookup without adding an
on-media trailing index channel):

- Archive identity and summary commitment: `archive_uuid`, `archive_label`,
  `created_utc`, `payload_kind`, `volume_block_size_kib`, `total_slices`,
  `total_content_bytes`, and `archive_digest`.
- Per-volume and per-slice placement table mapping each `slice_seq_num` to its
  committed `(start_volume_seq, end_volume_seq, volume_tape_file_offset,
  start_global_frame_seq, end_global_frame_seq)` range.

When this off-media report is unavailable, readers can still locate a target
slice directly on media by inspecting the self-describing 512-byte Frame Header
at BOT and across tape filemarks (`MTFSF`).

## Partial Restore Tooling

Plan-driven `payload_pax` slices are already structurally self-contained on
media ([03-frames-and-slices.md](03-frames-and-slices.md),
[09-plan-metadata.md](09-plan-metadata.md)): hardlinks never cross slice
boundaries, and each slice ends on a 512-byte pax entry boundary.

Remaining tooling and workflow extensions:

- `neotape-extractor` / `neotape-read` slice-selection options (e.g. extracting
  selected `slice_seq_num` ranges and appending a 1024-byte zero tar EOA when
  extracting a non-final `payload_pax` slice).
- Using the off-media Archive Summary Report (or on-media `MTFSF` header jumps)
  to seek directly to the target tape file.

A finer index mapping individual paths to frame offsets inside a slice is not
planned; the slice remains the unit of partial restore.

## Additional Channel Types

Extend `channel_type` beyond `ch_content`, `ch_metadata`, and `archive_end`.
Values 0 and 3–254 are reserved.

New `channel_type` values would be allocated by future specification versions.
Channels of a slice may already be interleaved freely, so an extension would
only need to define its payload, completion rules, and any interaction with
existing channels.

## Sideband Data Area for Slice Channels

The 128-byte `sideband_data` area in the fixed header
([02-frame-header.md](02-frame-header.md#sideband_data)) is used by
`archive_end` in `header_version = 1` and remains all-zero (`SIDEBAND = 0`) for
`ch_content` and `ch_metadata`. Future channel allocations (or future header
versions) may define channel-specific sideband structures such as per-frame
Merkle proof nodes.

## Multiple Catalog Replicas

Store catalog replicas on multiple volumes to improve listing availability when
volume 0 is unavailable. Catalogs remain advisory; their loss must not prevent
basic payload restoration.

## Media Reopening After Archive End Frame

After an Archive End frame has been written, a future update mode could
overwrite it and append new archive content.

Open questions:

- Safety on real tape devices and positioning rules.
- Distinguishing intentional reopen from accidental overwrite.
- Interaction with `archive_end` sideband commitments (`total_slices`,
  `total_content_bytes`, `archive_digest`) and multi-archive media.
- Updating or superseding the slice 0 catalog.
