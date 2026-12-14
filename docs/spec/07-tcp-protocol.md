# TCP Protocol

Status: normative.

## Overview

NeoTape separates long-running archive servers from short-lived per-volume
clients over a single TCP or Unix-domain socket.  The same protocol serves
both the writing pipeline (archiver ↔ writer) and the reading pipeline
(extractor ↔ reader).

## Roles

| Role | Responsibility | Long-lived? |
|---|---|---|
| **Server** | Owns archive-global state and drives the protocol | Yes |
| **Client** | Reads or writes raw NeoTape records on a physical medium | No (per-volume) |

The endpoint that receives a `frame_record` validates it before use. This is
the Writer Client in the writing pipeline and the Extractor Server in the
reading pipeline.

## Message types

Message direction depends on the pipeline (see [Message direction](#message-direction)).
`error` is always bidirectional.

| ID | Name | Payload |
|---|---|---|
| 0x01 | `next_frame` | `uint32_t` LE credit count (`>= 1`) |
| 0x02 | `frame_record` | raw NeoTape record bytes |
| 0x03 | `tape_eof` | empty |
| 0x04 | `error` | UTF-8 error message |
| 0x05 | `ack_frame` | `uint64_t` LE global frame seq num |

## Wire format

Each message is framed:

```
[1 byte type][8 bytes payload length LE][N bytes payload]
```

The 8-byte length is little-endian and counts payload bytes only (not the
9-byte header).  The Server and Client MUST reject any payload larger than
16 MiB before allocating memory for it.

## Protocol flow

### Message direction

The direction of `next_frame`, `frame_record`, `tape_eof`, and `ack_frame`
depends on the pipeline.  In the **writing** pipeline, the Client (Writer)
pulls frames from the Server (Archiver): `next_frame` flows Client→Server
and `frame_record` / `tape_eof` flow Server→Client.  In the **reading**
pipeline, the Server (Extractor) pulls frames from the Client (Reader):
`next_frame` flows Server→Client and `frame_record` / `tape_eof` flow
Client→Server.  `error` is always bidirectional.

### Credit-based pipelining

`next_frame` carries a 4-byte little-endian unsigned integer `credit` (`credit >= 1`). A `next_frame` message whose payload is not 4 bytes or whose `credit` is `0` MUST be rejected with `error`.

The pulling endpoint (Writer in the writing pipeline, Extractor in the reading pipeline) MAY send `next_frame(credit)` asynchronously as local buffer capacity becomes available instead of waiting for each round-trip. Credits accumulate on the sending endpoint (`credit` addition that would overflow `uint64` MUST be rejected).

Neither pipeline may have more than `max_replay_window = 1024` unacknowledged `frame_record` messages in flight at any time (`next_send_seq - next_unacked_seq <= 1024`). Pullers SHOULD bound granted credits to both their local buffer capacity and `max_replay_window`, and senders MUST NOT transmit a new `frame_record` while `1024` previously sent frames remain unacknowledged.

### Writing pipeline (Archiver = Server, Writer = Client)

1. Writer connects. If configured with a trusted public key, it completes the
   challenge-response exchange before opening, rewinding, or writing the target
   medium.
2. Writer sends `next_frame(credit)` (for example `credit = 1` before learning
   `volume_block_size_kib` from the first frame, then pipelined credits bounded
   by its local output queue capacity and `max_replay_window`).
3. While credit is positive and fewer than `max_replay_window` frames are
   unacknowledged, Archiver streams items in order; each `frame_record` or
   `tape_eof` (slice boundary) consumes `1` credit, or Archiver sends `error`
   and closes on failure.
4. Writer validates each received record, writes complete records to media in
   order, sends `ack_frame(seq)` asynchronously as each record is committed,
   and replenishes credits with `next_frame(credit)` as local buffer space frees up.
5. On `tape_eof` from Archiver: Writer queues/writes a filemark at that stream
   position and continues receiving subsequent slices. A Writer that resumes
   an archive starts at a tape file boundary. It discards a `tape_eof` that
   arrives before the first `frame_record` of the connection.
6. On `archive_end` (`frame_record` with `archive_end` channel): Archiver
   consumes `1` credit, discards any remaining unused credits, sends no further
   items, and awaits acknowledgements through `archive_end`. Writer drains
   queued writes, commits the end record, and sends its final ACK. It then
   writes the trailing filemark (or finalizes the spool file) before reporting
   success. The ACK confirms the record, not the later filemark. If
   finalization fails, Writer reports a media-layout failure and exits
   non-zero; it SHOULD send `error` if the connection remains available. The
   committed end record remains a valid logical completion marker and MUST NOT
   be replayed solely to retry a filemark. The Archiver's receipt of the final
   ACK does not certify successful media finalization.
7. On physical EOT (tape drive reports write failure): Writer sends ACKs only
   for records that were completely committed. It does not acknowledge the
   incomplete record and exits non-zero.
8. Closing sequence: After its last `ack_frame` in step 6 or step 7, Writer
   closes its sending direction and reads until Archiver closes the
   connection. Writer discards the items that it reads in this state.
   Archiver can have sent those items before it read the last `ack_frame`.
   If Writer closes with such items unread, Archiver can get a connection
   error before it reads the last ACKs. Archiver MUST accept every
   `ack_frame` that it received before the connection ended, also after a
   send to Writer failed. If Archiver does not accept an ACK, the next volume
   starts with records that the previous volume holds. While Archiver has no
   item to send, it MUST continue to read the connection, so that Writer
   does not wait for an item.

### Reading pipeline (Extractor = Server, Reader = Client)

1. Reader connects → Extractor sends initial `next_frame(credit)` (bounded by
   its validation/output buffer and `max_replay_window`).
2. While credit is positive and fewer than `max_replay_window` sent frames
   remain unacknowledged, Reader skips ordinary tape filemarks or spool file
   boundaries and streams each record as `frame_record` (consuming `1` credit
   per `frame_record`). Filemarks are not forwarded as `tape_eof` in this
   direction.
3. Extractor validates/processes each received record in order, applying the
   replay rules and, when enabled, the salvage rules, then sends
   `ack_frame(seq)` and replenishes credits via `next_frame(credit)` as buffer
   space permits. Reader MUST check that each `ack_frame` payload is 8 bytes
   and acknowledges its sent records in exact sequence order. This ACK permits
   Reader to advance its unacknowledged window; it does not certify full
   archive conformance or durable storage of extracted output.
4. **Stop-on-`archive_end` rule:** As soon as Reader reads and forwards a frame
   with `channel_type = archive_end`, Reader MUST immediately stop reading
   further records from the physical medium and discard any remaining unused
   credits. This prevents pipelined credits from advancing the physical tape
   head past the archive's trailing filemark into a subsequent archive on the
   same medium. On accepted `archive_end`, Extractor finishes pending output,
   sends the final ACK, and closes the connection; Reader awaits ACKs through
   `archive_end` and treats the subsequent close as successful completion.
5. At the end of the current volume's readable data, Reader stops reading media,
   discards any remaining unused credits, sends `tape_eof`, and waits until
   every `frame_record` sent on this connection has received its `ack_frame`
   before disconnecting. `tape_eof` may reflect EOD, physical EOT, or the end
   of a spool root; it is not by itself clean archive completion.
6. If the archive has not completed, Extractor retains state while the
   operator supplies the next volume and reconnects Reader.

An unexpected disconnect is not an implicit `archive_end`. A recoverable
missing tape block may be skipped only when the backend can advance to a known
record boundary; subsequent frame sequence numbers expose the gap. Reader
MUST report the read failure. Extractor rejects the resulting gap unless the
salvage rules in [04-validation.md](04-validation.md) are active. If the next boundary cannot be established,
Reader MUST stop and report an error.

## Error handling

Either side may send `error` at any time.  The sender SHOULD close the
connection after sending an `error` message.  The receiver SHOULD log the
error to stderr and exit non-zero.

## Sequence validation

In the writing pipeline, the Archiver maintains authoritative archive-generation
state across Writer connections. The Writer independently validates each
received record before committing it and validates sequence continuity
observable within its current connection.

In the reading pipeline, the Extractor maintains authoritative validation state
across Reader connections. It validates each record before emitting its
payload. Whole archive completion can only be established after a valid `archive_end` and
completion of the applicable continuity checks. Both pipelines apply the
relevant shared rules in
[docs/spec/04-validation.md](04-validation.md).

On fatal validation failure the endpoint that detected the failure SHOULD send
`error` with a human-readable message and close the connection.

## Multi-volume

The Archiver persists archive-generation and acknowledgement state across
Writer disconnects. The Extractor persists archive-validation state across
Reader disconnects. In the reading pipeline, when a new Reader connects, its
first new logical frame MUST continue prior state. Verified replays are
handled under [04-validation.md](04-validation.md).
Unexplained gaps, conflicting replays, or identity mismatches cause the
Extractor to send `error` and close the connection outside salvage mode.

A record is **media-committed** when its complete backend write succeeds; it
is **acknowledged** when the Archiver receives its `ack_frame`. The Archiver
advances its replay checkpoint only on acknowledgements, in global sequence
order. Each ACK confirms one record, not a cumulative range or a filemark.

For advisory volume numbering, a connection's volume is counted when its first
ACK arrives. With no ACK, the Archiver reuses `volume_seq_num`; that does not
prove that nothing reached the medium. This ordinal is not a unique identifier
for a physical tape.

If a connection is lost after a write but before the ACK reaches the Archiver,
the producer cannot know whether the record exists on media. It MAY replay the
unacknowledged suffix (at most `max_replay_window = 1024` logical frames) on
the next volume, starting immediately after its last acknowledged frame.
Reissued frames preserve all logical data and header fields except the new
`volume_seq_num` and recomputed `frame_hash` and `signature`. Readers MUST NOT
emit verified replays twice; comparison and acceptance rules are defined in
[04-validation.md](04-validation.md#replayed-records).

The same lost-ACK ambiguity can occur in the reading pipeline. A reconnecting
Reader may resend an uncertain suffix (at most `max_replay_window = 1024`
frames), which the Extractor verifies and suppresses using its retained state.
A receiver lacking comparison state MUST report that it cannot validate the
replay rather than silently accept it.

## Security

The protocol is plaintext and provides no confidentiality. The base mode also
provides no peer authentication. The optional challenge-response mode below
provides one-way Archiver authentication for the writing pipeline, but does not
provide client authentication or encryption.

### Frame-level protection (SIGNED flag)

When the archive producer uses signed frames ([`SIGNED` flag](02-frame-header.md)
with [Ed25519 signature](00-format-common.md) over
`NeoTape-frame\0 || frame_hash`), a receiver configured with the corresponding
trusted public key can verify integrity and authenticity at the frame level.
A tampered or forged frame will fail verification even if the TCP connection is
unencrypted. Sequence checks reject conflicting duplicates and unexplained
reordering, while suppressing verified retry replays within the archive state
being validated; they do not prove archive freshness or prevent
replay of an entire otherwise-valid old archive.

In the writing pipeline, a Writer configured with a trusted public key enters
authenticated writing mode: it MUST complete challenge-response before opening,
rewinding, or writing the target medium, and every received frame MUST be signed
and verify successfully before being committed. In the reading pipeline, the
Reader client MAY remain a dumb forwarder; authoritative signed-frame
validation remains the Extractor's responsibility.

When signed frames are in use, the remaining threats that an external
tunnel addresses are:

- **Confidentiality** — frame payloads are transmitted in plaintext.
- **Client authentication** — challenge-response authenticates the Archiver to
  the Writer, not the Writer to the Archiver.
- **Archive freshness** — a valid signed archive can still be replayed in full
  unless the receiver independently checks an expected `archive_uuid` or other
  freshness policy.

### Without signed frames

The protocol does **not** provide:

- Peer identity verification
- Transport-layer encryption (TLS)
- Connection-level replay defense
- DoS resistance beyond the `max_message_payload_size` check

### Recommendation

For deployments that require confidentiality or mutual peer authentication, tunnel
the connection through an external secure channel (e.g. SSH port forwarding,
WireGuard, or a TLS proxy).  The NeoTape wire protocol remains plaintext by
design.

### Challenge-response authentication

This extension is primarily for the writing pipeline (Archiver = Server,
Writer = Client).  The goal is for the Writer to authenticate the Archiver
before accepting frames, using the same trust root as frame-signature
verification.

When the Writer is configured with a trusted public key, it MUST use this mode
before requesting the first frame or touching the target medium. The same key
material used for signed frames authenticates the TCP peer. The protocol adds
two message types:

| ID | Name | Direction | Payload |
|---|---|---|---|
| 0x06 | `auth_challenge` | Client → Server | 32-byte random nonce |
| 0x07 | `auth_response` | Server → Client | 64-byte Ed25519 signature |

The flow:

```
Writer                                   Archiver
  |                                        |
  |  → TCP connect                         |
  |                                        |
  |  auth_challenge(32B random nonce)  →   |
  |                                        |
  |            sign(sk, "NeoTape-auth\0"    |
  |                  || nonce)              |
  |  ← auth_response(64B Ed25519 sig)      |
  |                                        |
  |  verify(pk, "NeoTape-auth\0"           |
  |         || nonce, sig)                 |
  |  → ok → protocol proceeds              |
  |  → fail → error, close                 |
```

**Domain separation.**  The signed message is the concatenation of a constant
context string and the nonce (`NeoTape-auth\0 || nonce`), not the bare nonce.
The context string includes its trailing NUL byte. This prevents
cross-context signature replay — a valid frame signature over
`NeoTape-frame\0 || frame_hash` cannot be submitted as an `auth_response`,
and vice-versa, even when the same Ed25519 key is used for both purposes.

The context string is a fixed, null-terminated ASCII literal compiled into
both Server and Client.  The terminating NUL byte is part of the signed
message.  The context string does not travel over the wire.

When this extension is active, both frame signing and challenge-response
auth use the same Ed25519 key material over different domain strings:
`NeoTape-frame\0` (format spec: [00-format-common.md](00-format-common.md))
and `NeoTape-auth\0` (this section).  The signatures are cryptographically
independent even with a shared key.

The Writer MUST generate a fresh, unpredictable 32-byte nonce per connection
using a cryptographically secure random source. A previous `auth_response`
does not authenticate a connection with a different nonce.  The exchange costs one round-trip
after TCP handshake (negligible on localhost or LAN).  Because the Writer
verifies `auth_response` with the same trusted public key it later uses for
per-frame signature checks, connection-time peer authentication and
frame-level authenticity point at the same trust anchor.

This design assumes the Archiver alone holds the Ed25519 secret key already
used for frame signing, while the Writer is provisioned only with the trusted
public key (e.g. via a local file or out-of-band distribution).  It
authenticates the Server to the Client (one-way).  It does **not** replace
per-frame signature verification; it only proves that the peer answering the
TCP connection possesses the expected signing key.

The reading pipeline does not need the same handshake.  The Reader client can
remain a simple frame forwarder, while the Extractor continues to perform the
authoritative frame-signature, sequence, and archive-continuity validation.

The implementation footprint is small: one nonce generator, one Ed25519 sign
operation, one Ed25519 verify operation, and no external PKI.
