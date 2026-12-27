# Security

Status: normative.

## Metadata Trust Model

Readers MUST treat optional recovery bundles and `ch_catalog` payloads as
untrusted data.

### Recovery Bundle

The recovery bundle is outside the NeoTape stream. Readers skip it when
locating the first NeoTape frame and MUST NOT extract, interpret, or execute
it. An operator who unpacks it uses a standard tar tool with path-safety
options.

### Catalog as Index

In a plan-driven archive, `neotape-archiver` builds `ch_content` pax headers
from the plan ([09-plan-metadata.md](09-plan-metadata.md)) and stores that plan
as the leading `ch_catalog` tape file. On restore, the catalog remains an
advisory, untrusted index: its records never modify host files, and source-read
warnings during backup may cause `ch_content` to skip an unopenable file or
zero-pad a truncated file. Readers MUST:

- Ignore `/chdir/` records when listing, and do not trust catalog metadata
  records over the validated frame headers.
- Escape control characters and bidirectional text controls when displaying
  catalog paths.
- Validate path safety before using catalog paths for partial restore
  selection.
- Trust `ch_content` payload entries whenever catalog and payload differ.
- Keep memory usage bounded regardless of catalog size or record length.

## Compression and Confidentiality Boundary

NeoTape omits built-in software compression and encryption. Frame headers,
`ch_catalog` streams, `ch_content` payloads, and socket messages remain
plaintext so emergency recovery decades later requires no custom stream cipher
or compression layer.

Deployments that require compression or confidentiality delegate to native
layers:

- **LTO tape media**: enable drive hardware compression (SLDC) and drive
  hardware encryption (LTO-4+ AES-256-GCM). If full-tape encryption is enabled,
  any BOT `RECOVERY.TAR` bundle on that cartridge is encrypted too; operators
  MUST store the media encryption key and unencrypted recovery tooling off
  tape.
- **Spool media**: use filesystem or block-device encryption and compression
  (such as ZFS native encryption or LUKS).
- **Network transport**: tunnel remote sockets over an authenticated, encrypted
  channel ([07-tcp-protocol.md](07-tcp-protocol.md#security)).

## Integrity and Authentication

BLAKE3 (`logical_frame_hash` and `frame_hash`) provides integrity checking, not
authentication.

When `SIGNED = 1` and `signature` verifies against a trusted public key, the
frame is authentic and tamper-evident. Signing rules live in
[00-format-common.md](00-format-common.md#signing-sequence); validation modes
live in [04-validation.md](04-validation.md#signature-validation-modes).

## Executable Content

If a recovery bundle contains source code or binaries, readers MUST NOT execute
them automatically. Plain C source code and specification text are preferred
for long-term preservation.

## Payload Path Safety

When restoring `ch_content` through a downstream tar tool (such as `bsdtar` or
GNU `tar`), operators should enable path-safety options on the downstream tool:

- Reject or remap absolute paths.
- Reject parent-directory traversal (`..`) components.
- Control ownership, permission, and device-node restoration.

## Transport Security

Socket transport security, one-way Archiver challenge-response authentication
(with 104-byte `auth_response` bound to `archive_uid`), and tunnel
recommendations live in [07-tcp-protocol.md](07-tcp-protocol.md#security).

Challenge-response binding prevents an attacker who relays an auth challenge
from substituting a different offline signed archive, but control messages
(`ack_frame`, `tape_eof`, `next_frame`, and `error`) remain unauthenticated on
plaintext sockets. When reading stored media without challenge-response, frame
signatures do not prove archive freshness unless the operator checks an
expected `archive_uid` or another freshness policy.
