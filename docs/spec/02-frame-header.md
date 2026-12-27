# Frame Header Layout

Status: normative.

This chapter defines the exact on-wire Frame Header layout, byte offsets, field
widths, channel values, and flag assignments for `header_version = 1`. Other
chapters defer to this chapter for exact sizes and positions.

Every NeoTape record starts with a unified 512-byte fixed header. Fields are
ordered from most constant to most frequently changing and sit on natural byte
alignment boundaries.

## Fixed Fields

| Offset | Size (bytes) | Scope | Field | Datatype | Requirement | Notes |
| -----: | -----------: | ----- | ----- | -------- | ----------- | ----- |
| `0..8` | 8 | Format | `magic` | `char[8]` | MUST | Fixed identifier: `NeoTape\0`. |
| `8..9` | 1 | Format | `header_version` | `uint8` | MUST | Value `1`. Version `2` is reserved for future PQC signatures. |
| `9..10` | 1 | Archive | `payload_kind` | `uint8_enum` | MUST | Content format (`1 = payload_raw`, `2 = payload_pax`). |
| `10..12` | 2 | Archive | `volume_block_size_kib` | `uint16` | MUST | Archive record size in KiB (`4..=8192`). |
| `12..16` | 4 | Archive | `_archive_reserved0` | `byte[4]` | MUST | Zero-filled padding. |
| `16..80` | 64 | Archive | `archive_name` | `nt_name` | SHOULD | UTF-8 label, up to 63 bytes plus mandatory NUL terminator. |
| `80..112` | 32 | Archive | `archive_uid` | `nt_uid` | MUST | Non-zero 32-byte binary archive identifier. |
| `112..144` | 32 | Archive | `base_archive_uid` | `byte[32]` | MAY | Parent `archive_uid` for incremental or differential archives, or 32 zero bytes when standalone. |
| `144..152` | 8 | Archive | `created_utc` | `int64` | SHOULD | Archive creation time in UTC seconds, or `-2^63` when unspecified. |
| `152..160` | 8 | Archive | `_archive_reserved1` | `byte[8]` | MUST | Zero-filled padding. |
| `160..168` | 8 | Volume | `volume_seq_num` | `uint64` | SHOULD | Advisory 1-based volume sequence number (`1`, `2`, ...); `0` when unspecified. |
| `168..176` | 8 | Slice | `slice_seq_num` | `uint64` | MUST | 1-based slice ordinal (`1`, `2`, ...) for `ch_content`; `0` for `ch_catalog` and `archive_end`. |
| `176..177` | 1 | Channel | `channel_type` | `uint8_enum` | MUST | Frame role (`1 = ch_content`, `2 = ch_catalog`, `255 = archive_end`). |
| `177..180` | 3 | Frame | `_frame_reserved0` | `byte[3]` | MUST | Zero-filled padding. |
| `180..184` | 4 | Frame | `frame_payload_size` | `uint32` | MUST | Meaningful payload bytes after the 512-byte header. |
| `184..192` | 8 | Frame | `flags` | `uint64` | MUST | Bitmask of frame flags. |
| `192..200` | 8 | Frame | `global_frame_seq_num` | `uint64` | MUST | 1-based monotonic sequence across all logical frames (`1`, `2`, ...), including `archive_end`. |
| `200..208` | 8 | Frame | `channel_frame_seq_num` | `uint64` | MUST | 1-based monotonic sequence within `ch_catalog` or within a `ch_content` slice (`1`, `2`, ...); `0` for `archive_end`. |
| `208..280` | 72 | Reserved | `_reserved` | `byte[72]` | MUST | Zero-filled padding. |
| `280..408` | 128 | Sideband | `sideband_data` | `byte[128]` | MAY | Channel-defined sideband area; all zero when `SIDEBAND = 0`. |
| `408..480` | 72 | Signature | `signature` | `byte[72]` | MAY | 8-byte key ID plus 64-byte Ed25519 signature over `NeoTape-frame\0 \|\| frame_hash`. |
| `480..512` | 32 | Integrity | `frame_hash` | `nt_hash` | MUST | BLAKE3 digest binding `volume_seq_num` and `logical_frame_hash`. |

Total: 512 bytes.

Datatype rules, default `archive_uid` derivation, single-pass hashing, and
signing rules live in [00-format-common.md](00-format-common.md).

## Field Semantics

### Archive-Constant Prefix (`0..160`)

Bytes `0..160` remain constant across every frame of an archive, including
across volume boundaries and on `archive_end`.

### `volume_block_size_kib`

`volume_block_size_kib` stores the NeoTape record size in KiB. The decoded
record size is `volume_block_size_kib * 1024` bytes. Writers MUST encode an
integer from `4` through `8192` (4 KiB through 8 MiB). Readers MUST reject
values outside that range.

`frame_payload_size` cannot exceed `(volume_block_size_kib * 1024) - 512`.

For `ch_content` and `ch_catalog`, every frame with `END = 0` MUST fill the
full payload area: `frame_payload_size = (volume_block_size_kib * 1024) - 512`.
Only the final frame of a stream (`END = 1`) may carry fewer bytes.
`archive_end` carries zero payload bytes.

### `archive_name`

`archive_name` is a human-readable UTF-8 label, not a unique identifier. It
occupies 64 bytes (`16..80`), stores at most 63 UTF-8 bytes before the first
NUL byte, and MUST end with a NUL byte at or before offset 79. All bytes after
the first NUL byte MUST be zero. `archive_uid` remains the authoritative
archive identifier.

### `archive_uid`

`archive_uid` is a 32-byte opaque binary archive identifier (`80..112`).
Writers MUST NOT emit 32 zero bytes, and readers MUST reject 32 zero bytes.
See [00-format-common.md](00-format-common.md#default-archive_uid-derivation)
for the default BLAKE3 derivation rule.

### `base_archive_uid`

`base_archive_uid` is a 32-byte field (`112..144`) linking a dependent archive
to its parent archive:

- For a standalone full archive, writers MUST encode 32 zero bytes (`0x00^32`).
  Because a valid `archive_uid` can never be all zero, 32 zero bytes
  unambiguously represent "no base archive".
- In `header_version = 1`, `payload_raw` producers (such as `neotape-raw-store`
  carrying an incremental `zfs send -i` stream) MAY encode a non-zero parent
  `archive_uid`. File-level incremental `payload_pax` archives are reserved for
  future Plan v2 ([11-future-extensions.md](11-future-extensions.md)).
- `base_archive_uid` MUST NOT equal `archive_uid`; readers MUST reject any
  frame where `base_archive_uid == archive_uid`. Frame-level validation checks
  only `base_archive_uid != archive_uid`; it does not verify that the parent
  archive exists or check multi-archive dependency cycles.
- When any v1 reader or extractor (including the minimal C99 rescue extractor)
  encounters a non-zero `base_archive_uid`, it MUST emit a prominent warning to
  stderr stating that the archive depends on parent `base_archive_uid` and that
  only this archive's `ch_content` stream is being processed without applying
  parent deltas.
- Human-readable tools SHOULD render `0x00^32` as `none` (or omit the base
  field) and render non-zero values as 64 lowercase hexadecimal characters.

### Sequence Numbering Convention

Every sequence number in the Frame Header is **1-based** (`1`, `2`, and so on).
Value `0` uniformly indicates "unspecified" or "not applicable":

- `volume_seq_num`: `1`, `2`, and so on; `0` means unspecified and readers MUST
  accept it.
- `slice_seq_num`: `1`, `2`, and so on for `ch_content`; MUST be `0` for
  archive-level `ch_catalog` and `archive_end`. Readers MUST reject `0` on
  `ch_content` and non-zero values on `ch_catalog` or `archive_end`.
- `global_frame_seq_num`: `1`, `2`, and so on for every logical frame including
  `archive_end`. Readers MUST reject `0`.
- `channel_frame_seq_num`: `1`, `2`, and so on within `ch_catalog` or within
  each `ch_content` slice; MUST be `0` for `archive_end`. Readers MUST reject
  `0` on `ch_catalog` or `ch_content`, and non-zero values on `archive_end`.

There is no slice `0`. On `ch_catalog` and `archive_end`, `slice_seq_num = 0`
means "archive-level (not a content slice)". Content slices always start at
`slice_seq_num = 1` whether or not a leading `ch_catalog` stream is present.
This rule keeps every `ch_content` frame self-describing on later volumes and
keeps `slice_seq_num` equal to Plan v1 `<slice>` one-to-one.

### `created_utc`

`created_utc` records creation time in whole UTC seconds since
`1970-01-01T00:00:00Z` as a signed 64-bit little-endian integer. For a
plan-driven archive, `created_utc` comes from the plan (the snapshot-freeze
time); for an unplanned or raw archive, it is the archive creation time.

If no creation timestamp is specified, writers MUST encode
`-9223372036854775808` (`-2^63`, `0x8000000000000000`). Value `0` represents
`1970-01-01T00:00:00Z`, not an unspecified time.

Human-readable tools SHOULD format `created_utc` as locale-independent UTC
ISO-8601 (`YYYY-MM-DDTHH:MM:SSZ`) and render `-2^63` as `unspecified`.

### Payload Kinds

`payload_kind` identifies the format of the archive's `ch_content` stream:

| Value | Name          | Meaning |
| ----- | ------------- | ------- |
| 1     | `payload_raw` | Unstructured opaque byte stream (such as `neotape-raw-store`). |
| 2     | `payload_pax` | POSIX pax archive stream (such as `neotape-archiver`). |

Values `0` and `3`–`255` are reserved and MUST be rejected by readers.

`payload_kind` stays constant across every frame of an archive, including
`ch_catalog` frames, catalog-only archives, and `archive_end`. Framing and
normal extraction treat `ch_content` bytes as opaque. Inspection and partial
restore tools use `payload_kind` to report format metadata or append a 1024-byte
zero end-of-archive marker when extracting an isolated non-final `payload_pax`
slice.

### `signature` and `frame_hash`

Both fields are defined in [00-format-common.md](00-format-common.md):
`frame_hash` under [Frame Hash Calculation](00-format-common.md#frame-hash-calculation)
and `signature` under [Signing Sequence](00-format-common.md#signing-sequence).

### `sideband_data`

`sideband_data` occupies 128 bytes (`280..408`). The `SIDEBAND` flag indicates
whether this area carries channel-defined data. When `SIDEBAND = 0`, writers
MUST write 128 zero bytes and readers MUST reject non-zero bytes.

- For `ch_content` and `ch_catalog`, `SIDEBAND` MUST be `0` and all 128 bytes
  of `sideband_data` MUST be zero.
- For `archive_end`, `SIDEBAND` MUST be `1` and `sideband_data` holds the
  archive summary commitment:

| Sideband Offset | Frame Offset | Field | Datatype | Size (bytes) | Meaning |
| --------------: | -----------: | ----- | -------- | -----------: | ------- |
| `0..8` | `280..288` | `total_slices` | `uint64` | 8 | Total logical `ch_content` slices (`0` if no content slice precedes `archive_end`; otherwise `last_slice_seq_num`). |
| `8..16` | `288..296` | `total_content_bytes` | `uint64` | 8 | Sum of `frame_payload_size` across all unique logical `ch_content` frames. |
| `16..48` | `296..328` | `archive_digest` | `nt_hash` | 32 | Linear BLAKE3 chain over `logical_frame_hash` of all `N = global_frame_seq_num - 1` unique logical frames (`global_frame_seq_num = 1..=N`) preceding `archive_end`: `chain[0] = 0x00^32`, `chain[i+1] = BLAKE3("NeoTape-chain\0" \|\| chain[i] \|\| logical_frame_hash[i])`. |
| `48..128` | `328..408` | `_sideband_reserved` | `byte[80]` | 80 | Zero-filled padding; writers MUST write zero and readers MUST reject non-zero bytes. |

Because `archive_digest` hashes each frame's `logical_frame_hash`, cross-volume
retries and lost-ACK replays never change `archive_digest`. `sideband_data`
enters `logical_frame_hash` and therefore `frame_hash` and `signature`.

## Channel Types

`channel_type` identifies the frame's role:

| Value | Name          | Meaning |
| ----- | ------------- | ------- |
| 1     | `ch_content`  | Payload bytes of a content slice (`slice_seq_num >= 1`). |
| 2     | `ch_catalog`  | Optional leading archive-level catalog stream (`slice_seq_num = 0`). |
| 255   | `archive_end` | Clean end-of-archive control frame (`slice_seq_num = 0`). |

Values `0` and `3`–`254` are reserved and MUST be rejected in normal mode.
Salvage mode MAY skip independently framed records of unknown channels without
emitting their payloads or claiming complete sequence validation.

## Flags

`flags` is a 64-bit little-endian bitmask:

| Bit   | Name        | Meaning |
| ----- | ----------- | ------- |
| 0     | `END`       | Final frame of `ch_catalog`, final frame of a `ch_content` slice, or set on `archive_end`. |
| 1     | `SIGNED`    | `signature` contains an 8-byte key ID plus 64-byte Ed25519 signature over `NeoTape-frame\0 \|\| frame_hash`. |
| 2     | `SIDEBAND`  | `sideband_data` carries channel-defined data (`0` for `ch_content` and `ch_catalog`; `1` for `archive_end`). |
| 3–63  | `_reserved` | Must be zero. |

An `archive_end` control frame sets `END = 1` and `SIDEBAND = 1` (and `SIGNED = 1`
when signed).

## Related Chapters

- Slice and channel rules and `archive_end` field values:
  [03-frames-and-slices.md](03-frames-and-slices.md).
- Logical hierarchy and physical layout:
  [05-volume-layout.md](05-volume-layout.md).
- Conformance and validation rules:
  [04-validation.md](04-validation.md).

## Reader Model

1. Read one backend record and check the 12-byte common prefix.
2. Decode `volume_block_size_kib` and check the record length against it.
3. Apply the applicable validation rules in [04-validation.md](04-validation.md).
4. Dispatch on `channel_type`: emit `ch_content` payload bytes, skip or parse
   advisory `ch_catalog`, or verify `archive_end` and finish.
