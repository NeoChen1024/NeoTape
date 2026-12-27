# Streaming and Media Boundaries

Status: implementation note. This document describes module boundaries across
the Rust crates (`neotape-core`, `neotape-media`, `neotape-pax`,
`neotape-session`, and `neotape-cli`).

## Constraints

- Bounded asynchronous output with ACK-based frame retention and backpressure.
- Consistent CLI exit codes (`0` success, `1` runtime/validation failure, `2`
  usage error, `3` volume full on `neotape-write`).
- `MediaDevice` retains full tape positioning (`rewind`, `space_to_eod`,
  forward/backward filemarks and records). `RecordSink` narrows streaming
  writes only; callers retain positioning control.
- `neotape-scan` reads only the first record of each tape file unless
  `--resume-output` is set, in which case it validates every record.
- `neotape-dump` copies raw records and filemarks without frame validation.
- Mechanisms are shared; validation and reporting policy remain with each CLI.

## Module Boundaries

| Component | Owns | Leaves to callers |
| --- | --- | --- |
| `neotape_core::format` & `validate` | 512-byte header layout, single-pass BLAKE3 hashing, signify Ed25519 verification, `FrameValidator` state machine | Media reading, socket transport, CLI flags and exit codes |
| `neotape_media::tape` (`MediaDevice`, `LinuxTapeDevice`, `RecordReader`) | Record-oriented tape I/O, `st` `ioctl` calls, EIO bad-block skip with forward proof, filemark/EOD reporting | Archive validation, salvage policy, formatting |
| `neotape_media::spool` (`SpoolReader`, `SpoolWriter`) | `NT<file-num>.NTS` 8.3 grammar, direct `O_CREAT \| O_EXCL` writes, `sync_pending`, partial-record rollback/discard | Capacity policy, resume validation, CLI warnings |
| `neotape_media::socket` | TCP/UDS bind and connect, `TCP_NODELAY`, TCP keepalive, `poll_two_readable`, wire framing | Protocol state machine and authentication policy |
| `neotape_session::writer` (`write_volume`, `RecordSink`) | Frame validation, bounded queue, ordered record/filemark/`archive_end` writes, `ack_frame`, `VolumeFull` vs fatal error separation | Pre-write auth handshake, `--erase`/`--append`/`--resume` positioning, recovery bundle installation, exit-code mapping |
| `neotape_session::volume_server` | `RetentionBuffer`, credit pipelining, 104-byte `auth_response` handshake, cross-volume replay, producer panic/error handling | Frame generation (`neotape-archiver` vs `neotape-raw-store`), resume log updates via `AckCallback` |
| `neotape_session::extractor` | Multi-volume `neotape-read` serving, wrong-volume connection rejection without killing the server, salvage self-pipe signal stop | CLI argument parsing and output file opening |
| `neotape_core::common` | Parsing, formatting, safe diagnostic escaping, and synchronized stderr console locking (`write_diagnostic`, inline progress lines) | Progress timing and tool-specific status line formatting |
| `neotape_session::progress` | 1-second `PeriodicProgress` timer, `RateSampler`, TTY width truncation (`neotape_media::ioctl::stderr_terminal_columns`), and re-exported `write_diagnostic` | Tool-specific status line formatting |
| `neotape_core::plan` | Streaming Plan v1 codec, single-pass `validate_and_hash_plan`, bounded hardlink checking | Traversal, slice packing, filesystem metadata collection |
| `neotape_pax` | Pure-Rust POSIX PAX encoding, opaque path specs, parallel scanning, 5-role pipeline, `--strict` vs warning discrepancy handling | Frame framing (`neotape-archiver`) or file output (`mt-pax`) |

## Writer and Positioning Rules

The writer output thread is the sole `ack_frame` owner. Only an uncommitted
`write_record` `ENOSPC` transitions to `WriteStatus::VolumeFull` (exit `3`),
and only after `sync_pending()` succeeds on previously ACKed spool records. Any
`filemark()` or `fsync()` failure after ACKed frames is fatal (exit `1`).

Before writing under `--resume` (unless `--skip-position-check` is set),
`verify_tape_resume_position` or `verify_spool_resume_position` inspects the
preceding record and probes non-EOD tape starts so existing data is not
overwritten. On tape, it returns the head to the start of the target tape file
and confirms the reported `(fileno, blkno)`. Resume granularity is one full
slice; there is no checkpoint inside a slice. See
[CLI reference](cli-tooling.md#position-check) for accepted positions.

Tape readers start at the current tape position; `RecordReader` never rewinds.

`neotape-archiver`, `neotape-raw-store`, and `neotape-extractor` serve one
client connection at a time and outlive per-volume disconnects. Local I/O
errors and producer failures terminate the server immediately instead of
blocking for another client.
