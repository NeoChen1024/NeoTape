# Streaming and media boundaries

Status: implementation note. These boundaries come from the September 2026
CLI and streaming refactor; its work log is in git history.

## Constraints

- Bounded asynchronous output with ACK-based retention and back-pressure.
- Writer exit codes 0/1/2/3 and the archiver's mbuffer-style progress line.
- `TapeDevice` keeps the positioning the tools use (rewind, space to EOD,
  forward/backward filemarks and records). `RecordSink` narrows streaming
  writes only; it does not remove media control.
- `neotape-scan` reads only the first record of each tape file. With
  `--resume-output` it validates every record instead.
- `neotape-dump` copies without validation.
- Mechanisms are shared; validation and reporting policy stay with each tool.

## Module boundaries

| Component | Owns | Deliberately leaves to callers |
| --- | --- | --- |
| `writer.hpp` / `write_volume` | Validation, bounded queue, ordered record/filemark/archive-end writes, ACK, terminal result | Authentication before opening media, rewind/append, bundle installation, CLI exit mapping |
| `RecordSink` | Streaming writes and capacity accounting; null discards through the same session | Tape positioning and ioctl controls remain on the caller-owned `TapeDevice` |
| `tape.hpp` | `TapeDevice::read_record`: one record, filemark or EOD per call, for a drive or a spool directory; spool writing with ENOSPC as EOT | Archive validation, salvage policy, display |
| `media.hpp` | Media locators, spool name grammar and ordering, `RecordReader` (opens the device for reading, tape-file skip) | Without `--resume-output`, scan reads only the first header per spool file |
| `progress.hpp` | Timer lifetime, rates, count formatting and buffer ratio | Tool-specific mbuffer renderers and final diagnostics |
| `plan.hpp` | NUL-LF framing, Plan v2 metadata codec | Traversal, slice packing, hardlink scope, filesystem metadata collection |
| Pax archive session | Common resource cleanup, ordered slice pipeline, source discrepancy policy (`--strict`), end marker | Planned input builds deterministic headers from the plan; directory traversal uses `archive_read_disk` + link resolution |

The writer output thread is the sole ACK owner. A successfully written final
record follows the same path as content; EOT/error wakes both bounded-queue
waiters and a blocked socket receiver. Successful write is not a new durability
guarantee: tape/spool persistence semantics remain those of the existing backend.
Progress snapshots in the writer are taken under one state lock.

`TapeDevice` keeps the positioning the tools use: `rewind`,
`space_to_eod`, `space_fwd` (filemarks), `space_fwd_records`,
`space_back_filemarks`, and `space_back_records`. Before committing writes under
`--resume-mode` (unless `--force` is given), `verify_tape_resume_position` /
`verify_spool_resume_position` inspects the records around the position. On
tape it then returns to the start of the tape file and confirms the reported
position. The archiver restores identity and sequence state from its resume
file. The [CLI reference](cli-tooling.md#position-check) lists the accepted
positions. Resume granularity
is the slice; there is no checkpoint inside a slice.

Tape readers start at the current position; `RecordReader` never rewinds.

The archiver, raw store and extractor serve one client connection at a time
and outlive it. Only `tcp::ConnectionError` (thrown by `read_message` and
`write_message` for I/O failures and broken framing) ends a connection and
lets the next client retry; every other exception is a local fault and
terminates the process with its message.
