# Future Extensions

Status: extension ideas; non-normative.

This document collects planned companion specifications and extension ideas.
They are not part of the active normative format until promoted into their own
specification chapters.

## Post-Quantum Signatures (`header_version = 2`)

`header_version = 2` is reserved for a future frame header layout capable of
carrying post-quantum cryptographic (PQC) signatures. Because PQC signatures
(such as ML-DSA) exceed the 72-byte `signature` field of `header_version = 1`,
`header_version = 2` will also define a larger fixed header size (exceeding 512
bytes) and correspondingly updated minimum `volume_block_size_kib` bounds,
while preserving the 12-byte common prefix (`0..12`).

## Incremental `payload_pax` Backups (Plan v2)

`header_version = 1` already reserves `base_archive_uid` (`112..144`) in every
frame header, which immediately supports `payload_raw` incremental streams
(such as `zfs send -i`) and prepares the on-media identity link for future
file-level incremental `payload_pax` archives.

A future Plan v2 specification and companion restore tooling can build on
`base_archive_uid` by defining:

- Parent linkage in Plan v2 (`/base_archive_uid/<hex>`, and optional
  `/base_archive_digest/<hex>` to disambiguate parent copies).
- Deletion records (`/delete/<filepath>\0\n`) applied before extracting
  `ch_content`, and metadata-only regular-file update records
  (`/meta/<mode>/<mtime>/<uid>/<uname>/<gid>/<gname>/<filepath>\0\n`) emitted
  only when `size` and `mtime` are unchanged or `<blake3>` confirms identical
  file contents.
- Disabling the Advisory Metadata Exception ([04-validation.md](04-validation.md))
  when `base_archive_uid != 0` and exact snapshot restoration is requested,
  because losing `/delete/` or `/meta/` in `ch_metadata` affects restore
  accuracy (emergency `ch_content` extraction still recovers all added and
  modified files).
- Bounded-memory external-sort / merge-diff planning against large base plans
  and chain-merged state files.
- A dedicated filesystem-mutating restore helper with strict relative-path
  validation, `O_NOFOLLOW` directory traversal, and base-state verification
  before applying deletions or metadata updates.

## Off-Media Archive Summary Report (TODO)

Define an off-media summary report written by `neotape-archiver` and
`neotape-raw-store` alongside an archive run for operator records, cartridge
labeling, and fast partial-restore lookup without an on-media trailing index:

- Archive identity and commitment: `archive_uid`, `base_archive_uid`,
  `archive_name`, `created_utc`, `payload_kind`, `volume_block_size_kib`,
  `total_slices`, `total_content_bytes`, and `archive_digest`.
- Per-volume and per-slice placement table mapping each `slice_seq_num` to its
  committed `(start_volume_seq, end_volume_seq, volume_tape_file_offset,
  start_global_frame_seq, end_global_frame_seq)` range.

Without this report, readers still locate any target slice directly on media by
reading the 512-byte Frame Header across tape filemarks (`MTFSF`).

## Partial Restore Tooling

Plan-driven `payload_pax` slices are self-contained on media
([03-frames-and-slices.md](03-frames-and-slices.md),
[09-plan-metadata.md](09-plan-metadata.md)): hardlinks stay inside one slice,
and each slice aligns to 512-byte pax entry boundaries.

Remaining tooling extensions:

- Slice selection in `neotape-extractor` and `neotape-read`, appending a
  1024-byte zero end-of-archive marker when extracting an isolated non-final
  `payload_pax` slice.
- Direct tape-file seeking using the off-media summary report or `MTFSF` header
  probes.

Slices remain the unit of partial restore; per-file frame offset indexes are
not planned.

## Additional Channel Types

Values `0` and `3`–`254` in `channel_type` remain reserved for future channel
allocations. Because channels within a slice may interleave freely, a new
channel only needs to define its payload, completion rules, and interaction with
existing channels.

## Sideband Data Area for Slice Channels

In `header_version = 1`, `sideband_data` (`280..408`) is used by `archive_end`
and stays zero (`SIDEBAND = 0`) on `ch_content` and `ch_metadata`. Future
channels or header versions may define channel-specific sideband structures.

## Multiple Catalog Replicas

Store catalog replicas on multiple volumes so catalog listing remains possible
when volume 1 is unavailable. Catalogs remain advisory for standalone archives
and never gate basic payload restoration.

## Media Reopening After Archive End Frame

A future update mode could overwrite an existing Archive End frame and append
more data. Open questions include:

- Safe physical positioning on real tape drives.
- Separating intentional reopen from accidental overwrite.
- Updating `archive_end` sideband commitments (`total_slices`,
  `total_content_bytes`, `archive_digest`) and multi-archive media.
- Superseding the slice 0 catalog.
