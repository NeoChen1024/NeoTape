# Validation and Conformance

Status: normative.

This chapter defines the shared validation rules for NeoTape readers,
extractors, spool readers, transport receivers, and inspection tools.

Every tool that claims NeoTape conformance checking, including
`neotape-inspect`, MUST enforce all applicable rules in this chapter. A normal
payload reader MAY report fewer diagnostics, but it MUST make the same
accept/reject decisions for every validated condition in its mode.

## Scope

This chapter covers:

- Frame-level structural validation
- Archive identity and sequence continuity
- Slice and channel ordering rules
- `archive_end` conformance
- Mode-specific exceptions for advisory metadata and salvage reads

Authoritative layouts and field rules remain in
[00-format-common.md](00-format-common.md),
[02-frame-header.md](02-frame-header.md),
[03-frames-and-slices.md](03-frames-and-slices.md), and
[05-volume-layout.md](05-volume-layout.md).

## Validation Levels

### Baseline Reader Validation

A conforming reader, extractor, or socket receiver MUST validate enough state
to ensure emitted payload bytes come from an unambiguous, structurally valid
NeoTape stream.

### Full Conformance Validation

A conformance tool such as `neotape-inspect` MUST enforce every applicable rule
in this chapter, including advisory-field checks and whole-archive summary
checks.

## Frame-Level Validation

For every received frame record, the validator MUST verify:

- NeoTape magic (`NeoTape\0`)
- `header_version` (`1`)
- Record length equals `volume_block_size_kib * 1024`
- `volume_block_size_kib` is within `4..=8192`
- `frame_payload_size <= (volume_block_size_kib * 1024) - 512`
- Every `ch_content` or `ch_catalog` frame with `END = 0` uses full payload
  capacity (`frame_payload_size = (volume_block_size_kib * 1024) - 512`)
- `global_frame_seq_num` is non-zero (`>= 1`)
- `slice_seq_num` is `>= 1` for `ch_content`, and `0` for `ch_catalog` and
  `archive_end`
- `channel_frame_seq_num` is `>= 1` for `ch_content` and `ch_catalog`, and `0`
  for `archive_end`
- `archive_uid` is not 32 zero bytes
- `base_archive_uid` does not equal `archive_uid`
- `archive_name` ends with a NUL byte at or before offset 79, has valid UTF-8
  before the first NUL byte, and has only zero bytes after the first NUL byte
- Allowed `channel_type` and `payload_kind` values
- Allowed `flags` bits (`END`, `SIGNED`, `SIDEBAND`); bits `3..63` are zero
- All reserved header bytes (`_archive_reserved0`, `_archive_reserved1`,
  `_frame_reserved0`, `_reserved`) are zero
- Payload padding bytes after `frame_payload_size` are zero
- Channel-specific `SIDEBAND` flag and `sideband_data` rules
- `SIGNED` flag and `signature` structural consistency
- Single-pass `logical_frame_hash` and derived `frame_hash` match the stored
  32-byte `frame_hash`

Specifically:

- Unknown `channel_type` or `payload_kind` values MUST be rejected in normal
  mode.
- For `ch_content` and `ch_catalog`, `SIDEBAND` MUST be `0` and all 128 bytes
  of `sideband_data` MUST be zero.
- For `archive_end`, `SIDEBAND` MUST be `1` and `_sideband_reserved` (bytes
  `48..128` of `sideband_data`) MUST be zero.

## Signature Validation Modes

Readers MUST verify `frame_hash` before accepting a frame or verifying its
signature. Signature verification does not replace frame integrity checking.

In every signature mode, `SIGNED = 0` requires all 72 bytes of `signature` to
be zero. Readers MUST reject non-zero signature bytes when `SIGNED = 0`,
including on advisory `ch_catalog` frames.

### Integrity-Only Mode

When no trusted public key is configured:

- A frame with `SIGNED = 0` MUST have an all-zero `signature` field.
- A frame with `SIGNED = 1` MUST NOT have an all-zero `signature` field, but
  cannot be authenticated without a trusted public key.
- The tool MAY accept a structurally valid signed frame, MUST report it as
  signed but unverified, and MUST NOT claim authenticity.

### Signature-Verification Mode

When one or more trusted public keys are configured:

- Key loaders MUST reject duplicate 8-byte key IDs that map to different 32-byte
  Ed25519 public keys.
- Every frame with `SIGNED = 1` MUST verify against the trusted key selected by
  the 8-byte key ID in `signature[0..8]`.
- An unknown key ID, malformed signature, or failed Ed25519 verification MUST
  be rejected.
- A frame with `SIGNED = 0` MAY be accepted as unauthenticated unless
  require-signed mode is active.

### Require-Signed Mode

Require-signed mode MUST NOT run without at least one trusted public key. Every
frame—including `ch_catalog`, `ch_content`, and `archive_end`—MUST set
`SIGNED = 1` and verify against a configured trusted key. Readers MUST reject
unsigned frames. Advisory catalog handling MUST NOT bypass this check.

## Archive Identity Validation

Within one logical archive instance, the validator MUST verify that the entire
archive-constant prefix (`0..160`) stays identical across every frame,
including `archive_end`:

- `payload_kind`
- `volume_block_size_kib`
- `archive_name`
- `archive_uid`
- `base_archive_uid`
- `created_utc`

`volume_seq_num` is advisory (1-based when specified; `0` means unspecified and
MUST be accepted). Validators MUST NOT rely on it as the sole continuity check,
but MAY warn if it moves backward or changes within one backend volume.

When `base_archive_uid` is non-zero, v1 readers and extractors MUST emit a
prominent stderr warning stating that this archive depends on parent
`base_archive_uid`. Frame-level validation rejects `base_archive_uid ==
archive_uid` but does not check parent existence or dependency cycles.

## Sequence Continuity

These rules govern the logical frame stream after verified replay suppression.
Only explicit salvage mode may skip missing frames. Within one archive, the
validator MUST enforce:

- `global_frame_seq_num` starts at `1` and increments by `1` without gaps
  across all logical frames, including `archive_end`.
- Optional leading `ch_catalog` carries `slice_seq_num = 0` and
  `channel_frame_seq_num` starting at `1` and incrementing by `1`.
- Each `ch_content` slice starts at `slice_seq_num = 1`, stays constant within
  the slice, increments by `1` at each new slice, and carries
  `channel_frame_seq_num` starting at `1` and incrementing by `1` within that
  slice.

Volume boundaries do not reset any sequence number.

After a valid `archive_end` closes an archive context, a different
`archive_uid` starts a new independent archive context as defined under
[`archive_end` Validation](#archive_end-validation).

After EOT or a client reconnect, the first new logical frame MUST continue the
prior logical stream. A verified replayed suffix MAY precede it. Outside
salvage mode, readers MUST reject gaps, conflicting replays, and identity
mismatches.

### Replayed Records

A lost acknowledgement can cause a producer to replay a contiguous suffix of
frames already stored on an earlier volume. Readers SHOULD accept verified
replays at a volume or connection boundary. Spool filename collisions are
separate enumeration errors and are never permitted by this rule. This rule
covers every channel, including `archive_end`.

A replayed frame MUST pass frame integrity and the active signature policy.
Equivalence holds if and only if the replayed frame has the same
[`logical_frame_hash`](00-format-common.md#logical-frame-hash) as the already
accepted frame at that `global_frame_seq_num`. Only `volume_seq_num`,
`signature`, and `frame_hash` may differ between the original and replayed
records.

A producer MUST NOT emit a replay suffix longer than `max_replay_window = 1024`
logical frames ([07-tcp-protocol.md](07-tcp-protocol.md#multi-volume)). A
conforming validator MUST retain at least the most recent `1024` accepted
`logical_frame_hash` values so compliant replays can be verified in bounded
memory.

A valid replay suffix MUST start at a previously accepted
`global_frame_seq_num`, advance in order, and reach the prior logical endpoint
before new frames arrive. Readers MUST NOT emit replayed payloads twice or
advance logical sequence state. A conflicting record at an already accepted
sequence number MUST be rejected. If prior comparison state is unavailable, the
reader MUST report that replay verification failed rather than discard or
assume equivalence.

An equivalent replay of `archive_end` does not reopen the archive. Readers
SHOULD report accepted replays separately from errors.

## Stream and Channel Ordering

Within an intact logical archive stream:

- Channels NEVER interleave.
- At most one `ch_catalog` stream may appear, and only before the first
  `ch_content` slice. Any `ch_catalog` frame after `ch_content` starts MUST be
  rejected.
- Before a `ch_content` slice starts, any preceding `ch_catalog` stream or
  preceding `ch_content` slice MUST have reached `END = 1`.

## `END` Flag Rules

These rules apply to the logical stream after replay removal.

- `channel_frame_seq_num = 1`, `END = 0`: first frame of a multi-frame stream.
- `channel_frame_seq_num = 1`, `END = 1`: single-frame stream.
- `channel_frame_seq_num > 1`, `END = 0`: continuation frame.
- `channel_frame_seq_num > 1`, `END = 1`: final frame of a multi-frame stream.

For the leading `ch_catalog` stream (if present) and for every `ch_content`
slice:

- The stream MUST have exactly one frame with `END = 1`.
- No later frame for that stream may follow `END = 1`.
- Before starting the next stream, accepting `archive_end`, or completing the
  archive, the active stream MUST reach `END = 1`.

## `archive_end` Validation

A conforming validator MUST verify that an `archive_end` frame has:

- `channel_type = archive_end` (`255`)
- `END = 1`
- `SIDEBAND = 1`
- `slice_seq_num = 0`
- `channel_frame_seq_num = 0`
- `frame_payload_size = 0`
- `_sideband_reserved` (`sideband_data[48..128]`) all zero

Before accepting `archive_end`, the validator MUST confirm that any preceding
`ch_catalog` stream or `ch_content` slice reached `END = 1`.

If the validator observed the logical archive stream continuously from
`global_frame_seq_num = 1`, it MUST verify all `sideband_data` summary fields
([02-frame-header.md](02-frame-header.md#sideband_data)):

- `total_slices` equals `0` if no `ch_content` slice preceded `archive_end`, or
  `last_slice_seq_num` otherwise.
- `total_content_bytes` equals the sum of `frame_payload_size` across all
  unique accepted `ch_content` frames.
- `archive_digest` equals `chain[N]` over the `N = global_frame_seq_num - 1`
  unique logical frames (`1..=N`) preceding `archive_end`, where `chain[0]` is
  32 zero bytes and
  `chain[i+1] = BLAKE3("NeoTape-chain\0" || chain[i] || logical_frame_hash[i])`
  (subject only to the advisory catalog exception below).

A validator seeded mid-archive (such as a continuation-volume writer) MUST
enforce the frame-local `archive_end` rules above without claiming
whole-archive summary verification.

Each cleanly completed archive contains exactly one logical `archive_end`. Once
accepted, that archive context is closed:

- Any later new logical frame with the same `archive_uid` MUST be rejected
  (verified replays within the replay window remain allowed).
- A later frame MAY start a new archive only with a different `archive_uid`,
  `global_frame_seq_num = 1`, and valid starting stream fields (`ch_catalog`
  with `slice_seq_num = 0, channel_frame_seq_num = 1`, `ch_content` with
  `slice_seq_num = 1, channel_frame_seq_num = 1`, or `archive_end`).

## Advisory Catalog Exception

`ch_catalog` is advisory in normal restore mode.

Once a frame is unambiguously identified as `ch_catalog`, a restore-mode
reader or extractor MAY downgrade a catalog-only integrity failure to a
warning if record framing, header parsing, archive identity, and sequence
continuity all remain intact.

When this exception fires, the tool SHOULD warn, drop the damaged catalog
payload, and continue. On `archive_end`, `total_slices` and
`total_content_bytes` MUST still match; an `archive_digest` mismatch caused by
that damaged `ch_catalog` frame MAY likewise be downgraded to a warning. If no
`ch_catalog` integrity failure occurred earlier, an `archive_digest` mismatch
MUST be rejected.

This exception MUST NOT bypass checks for:

- `ch_content` corruption
- Ambiguous headers or block sizes
- Sequence or archive-identity failures
- Reserved-bit, padding, or non-zero unsigned signature violations
- Signature verification failures or require-signed policy failures

With trusted-key verification enabled, a signed `ch_catalog` frame whose hash
or signature fails MUST be rejected.

## Salvage Validation Mode

Salvage mode is an explicit best-effort payload recovery mode. It does not
claim conformance or archive completeness.

Salvage mode MUST retain frame-level checks required to identify an
unambiguous valid frame:

- Complete record framing and decoded block-size match
- Supported `header_version` and `channel_type`
- `frame_payload_size` bounds and zero padding
- `frame_hash` integrity
- `SIGNED` flag and `signature` consistency plus active signature policy

After those checks pass, salvage mode MAY relax archive identity continuity,
sequence continuity, channel `END` completeness, and `archive_end` checks. A
frame that fails a mandatory check MUST NOT emit payload bytes. The reader MAY
skip it and continue at the next record boundary.

Salvage mode MUST emit diagnostics to stderr only, never to payload stdout, and
MUST report prominently that its output is not fully verified.

## Spool Validation

When reading a spool directory, the validator MUST preserve tape-order
semantics:

- Enumerate candidate NeoTape files by filename grammar ([06-spool-dir.md](06-spool-dir.md)).
- Reject duplicate numeric file numbers before reading any records, then sort
  numerically.
- Treat each regular file boundary as one tape-file boundary.
- Apply the same frame and archive continuity rules as tape mode.

The optional `RECOVERY.TAR` is not part of the NeoTape stream and MUST be
ignored for validation ordering.

## TCP Receiver Validation

In both socket pipelines, the endpoint that receives a `frame_record` message
MUST validate the record before committing it to media or emitting its payload
(the Writer Client in the writing pipeline, and the Extractor Server in the
reading pipeline).

The receiving endpoint MUST enforce all frame-level rules and all identity and
continuity rules observable from its owned state. It MUST also reject:

- Payloads larger than the protocol maximum (16 MiB)
- Records whose byte length does not match `volume_block_size_kib * 1024`
- Connection resumes that neither continue prior logical state nor pass replay
  verification when the receiver owns prior state

On fatal validation failure, a socket endpoint SHOULD send `error` with a
diagnostic message and close the connection.

## Conformance Reporting

A full conformance tool such as `neotape-inspect` SHOULD report findings across
these categories:

- Per-frame structure and integrity
- Archive identity consistency
- Sequence continuity
- Slice and channel ordering
- `archive_end` compliance
- Flag, sideband, and signature consistency
- Signature verification status when signed frames are present
