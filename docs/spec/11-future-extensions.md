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
- Disabling the Advisory Catalog Exception ([04-validation.md](04-validation.md))
  when `base_archive_uid != 0` and exact snapshot restoration is requested,
  because losing `/delete/` or `/meta/` in `ch_catalog` affects restore
  accuracy (emergency `ch_content` extraction still recovers all added and
  modified files).
- Bounded-memory external-sort / merge-diff planning against large base plans
  and chain-merged state files.
- A dedicated filesystem-mutating restore helper with strict relative-path
  validation, `O_NOFOLLOW` directory traversal, and base-state verification
  before applying deletions or metadata updates.

## Additional Channel Types

Values `0` and `3`–`254` in `channel_type` remain reserved for future channel
allocations. A new channel defines its stream position, payload format,
completion rules, and tape-file boundaries.

## Sideband Data Area for Non-End Channels

In `header_version = 1`, `sideband_data` (`280..408`) is used by `archive_end`
and stays zero (`SIDEBAND = 0`) on `ch_content` and `ch_catalog`. Future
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
- Superseding the leading `ch_catalog` stream.
