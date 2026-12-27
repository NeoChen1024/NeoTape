# NeoTape Documentation

This directory is the entry point for the active NeoTape specification and
implementation notes.

## Specification Precedence

`docs/spec/` is the authoritative home of the NeoTape `header_version = 1`
format, Plan v1 metadata, and socket protocol specification.

Use `docs/implementation/` for implementation architecture, CLI usage, and
hardware notes, not for normative format rules.

## Layout

```text
docs/
  README.md                         This file

  spec/                             Active format and protocol specification
    00-format-common.md             Common datatypes, canonical hashing, signatures
    01-terminology.md               Shared terms and definitions
    02-frame-header.md              Unified 512-byte header layout and flags
    03-frames-and-slices.md         Frame model, channels, and sequence numbering
    04-validation.md                Shared conformance and validation rules
    05-volume-layout.md             Logical and physical volume layout
    06-spool-dir.md                 Spool directory format
    07-tcp-protocol.md              TCP/UDS protocol and writer auth handshake
    08-security.md                  Trust model, path safety, frame signing
    09-plan-metadata.md             Plan v1 metadata, catalog, and PAX profile
    10-appendix-layout-examples.md  Single-volume and multi-volume examples
    11-future-extensions.md         Reserved extension space and ideas

  implementation/                   Implementation-specific notes
    build-system.md                 Cargo workspace, rescue C99 build, and tests
    cli-tooling.md                  CLI reference and workflow examples
    lto-behavior-notes.md           Empirical LTO EOT/EOM observations
    lto5-hardware-regression-2026-10-02.md  Historical C++20 LTO-5 report
    lto5-hardware-regression-2026-12-27.md  Rust v1 LTO-5 regression report
    mt-pax-architecture.md          mt-pax thread roles, queues, and bounds
    path-pitfalls.md                Opaque pathname handling conventions
    recovery-bundle.md              BOT recovery bundle packaging strategy
    streaming-boundaries.md         Media, writer session, and positioning boundaries
```

## Document Layers

### `spec/`

Use `docs/spec/` for stable format commitments: unified frame header layout,
canonical `frame_hash` rules, frame-signature semantics, tape and spool layout,
Plan v1 metadata, the NeoTape PAX encoding profile, and the socket protocol.

Security- and transport-related behavior is split intentionally:

- `08-security.md` covers trust model, path safety, and frame signing.
- `07-tcp-protocol.md` covers the writer/reader request-response protocol,
  including writer-side challenge-response authentication of the source server.
- `04-validation.md` centralizes the conformance checks shared by readers,
  extractors, spool readers, TCP receivers, and `neotape-inspect`.

### `implementation/`

Use `docs/implementation/` for implementation-specific notes: Cargo workspace
layout, empirical tape behavior, `mt-pax` pipeline architecture, and operator
CLI reference.

CLI usage and operator workflows live in `docs/implementation/cli-tooling.md`,
not in `docs/spec/`.

## Splitting Guidance

- Put stable format commitments in `spec/`.
- Put implementation tradeoffs, local behavior notes, and architecture detail
  in `implementation/`.
- Delete superseded reviews and one-off migration notes; git history keeps
  them.
- Keep each file centered on one topic that changes together.
- Prefer cross-links over repeating the same rule in multiple files.
