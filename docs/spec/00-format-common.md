# Common Format Rules

Status: normative.

This document defines common rules and conventions for the unified NeoTape
frame format. The exact fixed header layout and field semantics live in
[docs/spec/02-frame-header.md](02-frame-header.md).

## Datatype Reference

All fixed header field tables in this specification use these datatypes:

| Datatype       | Description |
| -------------- | ----------- |
| `uint8`        | Unsigned 8-bit integer. |
| `uint8_enum`   | Unsigned 8-bit integer with enumerated values defined per field. |
| `uint16`       | Unsigned 16-bit integer, little-endian. |
| `uint32`       | Unsigned 32-bit integer, little-endian. |
| `uint64`       | Unsigned 64-bit integer, little-endian. |
| `int64`        | Signed 64-bit two's-complement integer, little-endian. |
| `char[N]`      | Fixed N-byte character array. Rules for NUL termination apply per field. |
| `byte[N]`      | Fixed N-byte raw binary array. |
| `nt_name`      | Fixed 64-byte UTF-8 text field. It holds at most 63 UTF-8 bytes, ends with a mandatory NUL byte, and pads remaining bytes with zero. Readers MUST reject non-zero bytes after the first NUL byte. |
| `nt_uid`       | Fixed 32-byte binary archive identifier. Writers MUST NOT use 32 zero bytes. Readers MUST reject 32 zero bytes. Human-readable tools format `nt_uid` as 64 lowercase hexadecimal characters. |
| `nt_hash`      | BLAKE3 256-bit digest. 32 bytes. |

## Magic Value

Every NeoTape frame MUST begin with the same 8-byte magic value:

```text
NeoTape\0
```

Frame semantics depend on the `channel_type` field, not on a different magic
value.

## Field Packing and Natural Alignment

All fields in the NeoTape fixed header are packed contiguously with explicit
reserved fields. Every multi-byte integer sits at an offset that is a multiple
of its byte width. Field sizes in the layout table are exact and cumulative:
each field offset equals the sum of all preceding field sizes.

## Common Header Prefix

Every NeoTape frame MUST begin with these four fields in this exact order:

| Offset | Size (bytes) | Field                   | Datatype     |
| -----: | -----------: | ----------------------- | ------------ |
| `0..8` | 8            | `magic`                 | `char[8]`    |
| `8..9` | 1            | `header_version`        | `uint8`      |
| `9..10` | 1           | `payload_kind`          | `uint8_enum` |
| `10..12` | 2          | `volume_block_size_kib` | `uint16`     |

A parser can always read the first 12 bytes to check the magic value, read the
header version, inspect the payload kind, and decode the record length.
`header_version = 1` uses the 512-byte layout in
[02-frame-header.md](02-frame-header.md). `header_version = 2` is reserved for
a future layout that supports post-quantum signatures.

## Repeated Archive Identity Fields

Every frame repeats the archive-constant prefix (`magic`, `header_version`,
`payload_kind`, `volume_block_size_kib`, `archive_name`, `archive_uid`,
`base_archive_uid`, and `created_utc`) and `volume_seq_num`.

- `archive_uid` is the authoritative machine identifier of the archive.
- `base_archive_uid` identifies the parent archive for an incremental or
  differential archive, or holds 32 zero bytes for a standalone full archive.
- `archive_name` is a human-readable label and MUST NOT serve as a unique key.
- The entire archive-constant prefix (`0..160` in `header_version = 1`) MUST
  remain identical across every frame of an archive.
- `volume_seq_num` is advisory per backend volume.

### Default `archive_uid` Derivation

On the wire, `archive_uid` is an opaque non-zero 32-byte value. Readers MUST
NOT attempt to recompute `archive_uid` from header fields.

When a producer creates a new archive without an explicit `archive_uid`, the
producer SHOULD derive `archive_uid` with BLAKE3 over fixed-width inputs:

```text
archive_uid = BLAKE3(
    "NeoTape-uid\0" ||
    payload_kind_1B ||
    volume_block_size_kib_le2B ||
    archive_name_64B ||
    base_archive_uid_32B ||
    created_utc_le8B ||
    salt_len_le8B ||
    salt_bytes
)
```

- `"NeoTape-uid\0"` is a 12-byte ASCII domain string that includes the trailing
  NUL byte.
- `payload_kind_1B` is the 1-byte `payload_kind` value written to the frame
  header.
- `volume_block_size_kib_le2B` is the 2-byte little-endian
  `volume_block_size_kib` value written to the frame header.
- `archive_name_64B` is the exact 64-byte encoded `archive_name` field written
  to the frame header.
- `base_archive_uid_32B` is the exact 32-byte `base_archive_uid` field written
  to the frame header (32 zero bytes when standalone).
- `created_utc_le8B` is the 8-byte little-endian `created_utc` value written to
  the frame header.
- `salt_len_le8B` is the byte length of `salt_bytes` encoded as an 8-byte
  little-endian unsigned integer.
- `salt_bytes` defaults to 32 bytes from a cryptographically secure random
  source. An operator MAY supply an explicit salt value (or an explicit
  `archive_uid`) to produce reproducible or interchangeable archive copies.

The final `archive_uid` written to the frame header MUST NOT be 32 zero bytes
and MUST NOT equal `base_archive_uid`. Producers MUST reject any explicit
`archive_uid` that violates either rule.

`archive_uid` identifies one concrete archive write instance (including its
`volume_block_size_kib` and content stream). Operators MUST NOT reuse an
explicit `archive_uid` or deterministic salt across archives that differ in
block size or payload bytes.

## Header Position Rule

Every NeoTape fixed header MUST begin at byte 0 of its NeoTape record. No fixed
header may start at a non-zero offset inside a record.

## Fixed Header Size

In `header_version = 1`, every NeoTape fixed header MUST occupy exactly 512
bytes.

The final 32 bytes of the header store `frame_hash`.

## Frame Hash Calculation

Frame integrity uses a single full-record BLAKE3 pass so producers, validators,
and cross-volume retries hash payload bytes only once.

### Logical Frame Hash

The volume-independent digest of a logical frame is:

```text
logical_frame_hash = BLAKE3(logical_canonical_image)
```

`logical_canonical_image` is the complete `volume_block_size_kib * 1024`-byte
record with three fields replaced by zero bytes:

- `volume_seq_num` (8 bytes, offset `160..168`)
- `signature` (72 bytes, offset `408..480`)
- `frame_hash` (32 bytes, offset `480..512`)

All other fixed header bytes, payload bytes, and trailing padding bytes are
hashed verbatim. Because every valid `logical_canonical_image` begins with the
8-byte `"NeoTape\0"` magic, its input domain is disjoint from all
`"NeoTape-<role>\0"` hashes.

`logical_frame_hash` supports replay-equivalence checks
([04-validation.md](04-validation.md#replayed-records)) and the archive-level
rolling digest stored in `archive_end`
([02-frame-header.md](02-frame-header.md#sideband_data)).

### Archive Digest Chain

The archive-level rolling digest over the `N` unique logical frames preceding
`archive_end` uses a 78-byte domain-separated BLAKE3 step:

```text
chain[0]   = 0x00^32
chain[i+1] = BLAKE3("NeoTape-chain\0" || chain[i] || logical_frame_hash[i])
```

`"NeoTape-chain\0"` is a 14-byte ASCII domain string that includes the trailing
NUL byte. `archive_digest` equals `chain[N]`.

### Frame Hash

`frame_hash` binds `logical_frame_hash` to the frame's `volume_seq_num` using a
52-byte BLAKE3 input:

```text
frame_hash = BLAKE3("NeoTape-vol\0" || volume_seq_num_le8B || logical_frame_hash)
```

- `"NeoTape-vol\0"` is a 12-byte ASCII domain string that includes the trailing
  NUL byte.
- `volume_seq_num_le8B` is the 8-byte little-endian encoding of
  `volume_seq_num`.
- `logical_frame_hash` is the 32-byte digest defined above.

When a producer reissues a logical frame on a new volume with a new
`volume_seq_num`, the producer reuses `logical_frame_hash` and recomputes only
the 52-byte `frame_hash` (and `signature` if `SIGNED` is set).

## Signing Sequence

When `SIGNED` is set, the 72-byte `signature` field holds a binary, unarmored
Ed25519 signature payload:

- Bytes `0..8` hold the opaque 8-byte key ID copied from the signify-compatible
  key file. The key ID has no byte order.
- Bytes `8..72` hold the 64-byte Ed25519 signature over the 46-byte
  domain-separated message `"NeoTape-frame\0" || frame_hash`.

The domain string includes its trailing NUL byte and precedes the 32 raw bytes
of `frame_hash`. When `SIGNED` is clear, writers MUST fill all 72 bytes of
`signature` with zero. Readers MUST reject any non-zero byte in `signature`
when `SIGNED` is clear.

The writer executes these steps in order:

1. Fill all fixed header fields, including `volume_seq_num` and `flags`.
2. Write payload bytes and zero-fill trailing padding through the full record
   size.
3. Compute `logical_frame_hash` over `logical_canonical_image`.
4. Compute `frame_hash` from `"NeoTape-vol\0"`, `volume_seq_num`, and
   `logical_frame_hash`.
5. If `SIGNED` is set, sign `"NeoTape-frame\0" || frame_hash` and write the
   8-byte key ID followed by the 64-byte Ed25519 signature into `signature`.
6. Write `frame_hash` into the final 32 bytes of the header.

## Data Continuation Rule

Payload bytes MUST start immediately after the 512-byte fixed header without
any gap.

All bytes after `frame_payload_size` through the end of the record are zero
padding. Writers MUST write zero padding. Readers include padding bytes in
`logical_frame_hash` and MUST reject any frame with non-zero padding.

Every byte of a record except the 72-byte `signature` field enters
`logical_frame_hash` or `frame_hash`, and every reserved or padding byte must
be zero. The `signature` field is excluded from both hashes because signing
runs after `frame_hash` is computed; it is constrained instead by `SIGNED = 0`
(all 72 bytes MUST be zero) or `SIGNED = 1` (verified by Ed25519 against a
trusted public key). In integrity-only mode without a trusted public key, a bit
flip inside a `SIGNED = 1` `signature` field is not detected by `frame_hash`
and surfaces only when signature verification runs.

## Block Size Constraints

### Minimum

The NeoTape record size MUST be at least 4 KiB (4096 bytes), encoded as
`volume_block_size_kib >= 4`.

In practice, a writer SHOULD use at least 64 KiB (65536 bytes), encoded as
`volume_block_size_kib >= 64`. At 4 KiB, the 512-byte header consumes 12.5% of
each record.

### Maximum

The NeoTape record size MUST NOT exceed 8 MiB (8388608 bytes), encoded as
`volume_block_size_kib <= 8192`. Readers MUST reject values outside 4 through
8192 KiB.

### Shape

The format allows non-power-of-2 block sizes. Writers SHOULD use power-of-2
block sizes on physical media such as LTO tape unless a medium requires another
value.

### Scope

`volume_block_size_kib` is repeated in every frame and MUST stay constant
throughout an archive, including across volumes and on `archive_end`. The
decoded record size is `volume_block_size_kib * 1024` bytes. A different
archive MAY select a different block size.

## Requirement Keywords

In fixed header tables, `MUST`, `SHOULD`, and `MAY` indicate whether a writer
is expected to supply a meaningful value. Every listed field has a fixed offset
and width. Writers MUST NOT omit fixed fields.

If a writer supplies no value for a `SHOULD` or `MAY` field, the writer MUST
encode its empty value unless [02-frame-header.md](02-frame-header.md) defines
an explicit sentinel (such as `-2^63` for `created_utc`):

- Numeric fields: zero.
- Fixed byte arrays: all zero bytes.
- `nt_name` fields: all zero bytes.
