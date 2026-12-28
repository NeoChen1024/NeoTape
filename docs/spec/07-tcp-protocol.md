# TCP Protocol

Status: normative.

## Overview

NeoTape separates long-running archive servers from short-lived per-volume
clients over a single TCP or Unix-domain socket. The same protocol drives both
the writing pipeline (Archiver and Writer) and the reading pipeline (Extractor
and Reader).

## Roles

| Role       | Responsibility                                  | Long-lived? |
| ---------- | ----------------------------------------------- | ----------- |
| **Server** | Owns archive-global state and drives the stream | Yes         |
| **Client** | Reads or writes raw NeoTape records on media    | No (per volume) |

The endpoint that receives `frame_record` validates each record before using
it: the Writer Client in the writing pipeline and the Extractor Server in the
reading pipeline.

## Message Types

Message direction depends on the pipeline (see
[Message Direction](#message-direction)). `error` is bidirectional.

| ID   | Name             | Payload |
| ---- | ---------------- | ------- |
| 0x01 | `next_frame`     | `uint32` LE credit count (`>= 1`) |
| 0x02 | `frame_record`   | Raw NeoTape record bytes |
| 0x03 | `tape_eof`       | Empty (0 bytes) |
| 0x04 | `error`          | UTF-8 diagnostic message |
| 0x05 | `ack_frame`      | `uint64` LE `global_frame_seq_num` |
| 0x06 | `auth_challenge` | 32-byte random nonce (Writer to Archiver) |
| 0x07 | `auth_response`  | 104 bytes: 32-byte `archive_uid` + 8-byte key ID + 64-byte Ed25519 signature (Archiver to Writer) |
| 0x08 | `select_slices`  | `37 + 16*R` bytes: optional `archive_uid` and canonical 1-based slice ranges (Extractor to Reader) |

## Wire Format

Each message has a 9-byte header followed by payload bytes:

```text
[1 byte type][8 bytes payload length LE][N bytes payload]
```

The 8-byte little-endian length counts payload bytes only. Both endpoints MUST
reject any payload larger than 16 MiB before allocating memory for it.

## Protocol Flow

### Message Direction

In the **writing** pipeline, the Writer Client pulls frames from the Archiver
Server: `next_frame` and `ack_frame` flow Client to Server, and `frame_record`
and `tape_eof` flow Server to Client.

In the **reading** pipeline, the Extractor Server pulls frames from the Reader
Client: `next_frame` and `ack_frame` flow Server to Client, and `frame_record`
and `tape_eof` flow Client to Server.

`error` flows in both directions.

### Credit-Based Pipelining

`next_frame` carries a 4-byte little-endian unsigned integer `credit` with
`credit >= 1`. A `next_frame` whose payload length is not 4 bytes or whose
`credit` is `0` MUST be rejected with `error`.

The pulling endpoint MAY send `next_frame(credit)` asynchronously as local
buffer capacity frees up. The sender accumulates credits; any addition that
would overflow `uint64` MUST be rejected.

Neither pipeline may have more than `max_replay_window = 1024` unacknowledged
`frame_record` messages in flight (`next_send_seq - next_unacked_seq <= 1024`).
Pullers SHOULD bound granted credits to local buffer capacity and
`max_replay_window`. Senders MUST pause when 1024 sent frames remain
unacknowledged.

### Writing Pipeline (Archiver = Server, Writer = Client)

1. Writer connects. If trusted public keys are configured, Writer completes the
   challenge-response exchange before opening, rewinding, or writing media.
2. Writer sends `next_frame(credit)` (such as `credit = 1` before learning
   `volume_block_size_kib`, then pipelined credits bounded by local buffer
   capacity and `max_replay_window`).
3. While credit is positive and fewer than `max_replay_window` frames are
   unacknowledged, Archiver streams items in order. Each `frame_record` or
   `tape_eof` (slice boundary) consumes `1` credit. On error, Archiver sends
   `error` and closes.
4. Writer validates each record, commits complete records to media in order,
   sends `ack_frame(seq)` as each record commits, and replenishes credits with
   `next_frame(credit)`.
5. On `tape_eof` from Archiver, Writer queues a filemark (or closes the current
   spool file) at that stream position. A resumed Writer that starts at a tape
   file boundary discards any `tape_eof` received before the first
   `frame_record` of the connection.
6. On `archive_end`, Archiver consumes `1` credit, discards remaining unused
   credits, sends no further items, and awaits ACKs through `archive_end`.
   Writer commits `archive_end`, sends its final ACK, and then writes the
   trailing filemark (or finalizes the spool file). If finalization fails,
   Writer reports a media-layout failure, SHOULD send `error` if the socket is
   open, and exits non-zero. The committed `archive_end` MUST NOT be replayed
   solely to retry a filemark.
7. On physical EOT or capacity limit, Writer sends ACKs only for completely
   committed records, does not ACK the incomplete record, and exits non-zero.
8. Closing sequence: after its last `ack_frame` in step 6 or step 7, Writer
   shuts down its write half and drains reads until Archiver closes, discarding
   in-flight items sent before Archiver read the final ACKs. Archiver MUST keep
   reading and accepting every `ack_frame` until EOF, even after a send failure
   or while waiting for new frames.

### Reading Pipeline (Extractor = Server, Reader = Client)

1. Reader connects. If Extractor filters by `archive_uid` or slice set,
   Extractor sends one `select_slices` message before the initial `next_frame`.
   Extractor then sends initial `next_frame(credit)` bounded by buffer capacity
   and `max_replay_window`.
2. While credit is positive and fewer than `max_replay_window` frames are
   unacknowledged, Reader skips tape filemarks or spool file boundaries and
   sends each matching record as `frame_record` (consuming `1` credit per
   record). Filemarks are not forwarded as `tape_eof`.
3. Extractor validates each record in order, applies replay and optional
   salvage rules, sends `ack_frame(seq)`, and replenishes credits. Reader MUST
   verify that each `ack_frame` has an 8-byte payload matching sent frames in
   exact order.
4. **Stop-on-end rule**: Reader MUST stop reading media and discard unused
   credits immediately after sending an end frame. An end frame is
   `channel_type = archive_end`, or `END = 1` on the final selected slice under
   `select_slices`. Extractor finishes output, sends the final ACK, and closes;
   Reader awaits remaining ACKs and treats the close as clean completion.
5. At the end of readable data on the current volume (EOD, physical EOT, or
   last spool file), Reader stops reading, discards unused credits, sends
   `tape_eof`, and waits until every sent `frame_record` receives `ack_frame`
   before disconnecting.
6. If the archive has not finished, Extractor keeps archive state until the
   operator loads the next volume and reconnects Reader. On each new volume,
   Extractor sends an updated `select_slices` carrying the learned
   `archive_uid` and remaining uncompleted slices.

An unexpected disconnect is never an implicit `archive_end`. A recoverable
missing tape block may be skipped only if the backend can reach a known record
boundary; sequence checks then expose the gap, which Extractor rejects outside
salvage mode. If the next boundary cannot be established, Reader MUST stop with
an error.

### Slice Selection (`select_slices`, `0x08`)

`select_slices` is an optional control message sent by Extractor to Reader once
at connection start before the first `next_frame`. Readers MUST reject
`select_slices` after streaming begins, and Writers/Archivers MUST reject it as
an unexpected message type.

Payload layout (`37 + 16 * R` bytes):

```text
[1 byte flags][32 bytes archive_uid][4 bytes range_count R LE][R * (8B start LE, 8B end LE)]
```

- `flags` bit `0` (`0x01`, `HAS_ARCHIVE_UID`): filter media to the 32-byte
  `archive_uid` in bytes `1..33`. When `0`, bytes `1..33` MUST be all zero.
  When `1`, `archive_uid` MUST be non-zero.
- `flags` bit `1` (`0x02`, `ALL_SLICES`): forward every slice of the matched
  `archive_uid`. When `1`, `HAS_ARCHIVE_UID` MUST be `1` and `R` MUST be `0`.
  When `0`, `R` MUST satisfy `1 <= R <= 65536`.
- Undefined bits in `flags` (`0xFC`) MUST be `0`.
- Each `(start, end)` pair defines a 1-based inclusive slice range with
  `1 <= start <= end`. Ranges MUST be strictly ascending and non-adjacent
  (`prev.end + 1 < next.start`).

When `select_slices` is active, Reader uses forward tape-file skips (`MTFSF` on
tape or file-index jumps on spool). These skips bypass BOT prefix files,
foreign archives, `ch_catalog`, and unselected slices. Reader forwards corrupt
records verbatim so Extractor enforces strict or salvage validation. If a
multi-file skip overshoots into EOD or another archive, Reader probes backward
for a skipped `archive_end` of the target archive.

## Error Handling

Either endpoint may send `error` at any time and SHOULD close afterward. The
receiver SHOULD write the diagnostic to stderr and exit non-zero.

## Sequence Validation

Archiver owns authoritative archive-generation state across Writer connections.
Writer validates every received frame and continuity within its connection.
Extractor owns authoritative archive-validation state across Reader
connections. Both pipelines enforce [04-validation.md](04-validation.md).

## Multi-Volume

A record is **media-committed** when its complete backend write succeeds, and
**acknowledged** when Archiver receives `ack_frame`. Archiver advances its
replay checkpoint only on ordered ACKs. Each ACK confirms one record, not a
cumulative range or a filemark.

Archiver counts a connection's volume once its first ACK arrives. Without an
ACK, Archiver reuses `volume_seq_num`.

If a connection drops after a media write and before its ACK arrives, the
producer MAY replay the unacknowledged suffix (at most `max_replay_window =
1024` logical frames) on the next volume. Reissued frames preserve every byte
of `logical_canonical_image` and update only `volume_seq_num`, `frame_hash`
(recomputed from the unchanged `logical_frame_hash`), and optional `signature`.
Readers verify replay equivalence under
[04-validation.md](04-validation.md#replayed-records).

## Security

The wire protocol is plaintext and provides no confidentiality. Tunnel remote
connections over an encrypted channel (such as SSH port forwarding, WireGuard,
or a TLS proxy) when confidentiality or mutual authentication is required.

### Frame-Level Protection (`SIGNED`)

When frames carry Ed25519 signatures over `"NeoTape-frame\0" || frame_hash`, a
receiver with trusted public keys detects tampered or forged frames even over
plaintext links.

In the writing pipeline, a Writer configured with one or more trusted public
keys enters authenticated writing mode: it MUST pass challenge-response before
touching the target medium, and every received frame MUST verify against a
trusted key before committing.

When challenge-response authentication is active, the 104-byte `auth_response`
binds the connection to the Archiver's active `archive_uid`, preventing an
attacker who relays a challenge to a live Archiver from feeding a different
offline signed archive. However, an active network attacker can still replay
frames from that same active archive or forge unauthenticated control messages
(`next_frame`, `ack_frame`, `tape_eof`, `error`, and `select_slices`). Operators who need
confidentiality, mutual authentication, or protection of control messages MUST
use an external encrypted, authenticated tunnel.

### Challenge-Response Authentication

When Writer is configured with one or more trusted public keys, Writer
authenticates Archiver before sending `next_frame` or opening the target
medium:

```text
Writer                                   Archiver
  |  -> socket connect                       |
  |  auth_challenge(32B random nonce)    ->  |
  |            sign(sk, "NeoTape-auth\0"     |
  |                  || nonce                |
  |                  || archive_uid)         |
  |  <- auth_response(32B archive_uid        |
  |                   || 8B key_id           |
  |                   || 64B sig)            |
  |  lookup pk by key_id                     |
  |  verify(pk, "NeoTape-auth\0"             |
  |         || nonce || archive_uid, sig)    |
  |  pin connection to archive_uid           |
  |  -> ok -> protocol proceeds              |
  |  -> fail -> error, close                 |
```

- `auth_challenge` payload MUST be 32 bytes from a cryptographically secure
  random source.
- `auth_response` payload MUST be 104 bytes:
  1. `archive_uid` (32 bytes, non-zero): the active archive UID that Archiver
     will serve on this connection.
  2. `key_id` (8 bytes): opaque key ID copied from the signing key file.
  3. `ed25519_sig` (64 bytes): Ed25519 signature over the 77-byte message
     `"NeoTape-auth\0" || nonce_32B || archive_uid_32B`.
- Writer MUST look up the trusted public key by `key_id` (rejecting duplicate
  key IDs with distinct public keys at key-load time), verify the signature,
  reject an all-zero `archive_uid`, and reject any later `frame_record` on that
  connection whose `archive_uid` does not match the authenticated
  `archive_uid`. In `--resume` mode, Writer MAY also compare this authenticated
  `archive_uid` against the medium before requesting frames.
- Domain separation between `"NeoTape-auth\0"` and `"NeoTape-frame\0"` keeps
  connection authentication signatures and frame signatures cryptographically
  independent even with the same Ed25519 key.
- Challenge-response authenticates Archiver to Writer (one-way) and binds the
  connection to one `archive_uid`. It does not authenticate `ack_frame`,
  `tape_eof`, `next_frame`, or `error` control messages, and does not replace
  per-frame signature verification or external tunnel encryption.
