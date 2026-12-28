# mt-pax — Multi-threaded PAX Writer Architecture

## Overview

`mt-pax` is a pure-Rust, multi-threaded POSIX PAX archive writer that
parallelizes file I/O for high-concurrency small-file workloads (such as ZFS).
It uses a bounded, channel-driven ordered pipeline with up to five thread roles
and zero external archiving libraries.

## Crate Interface

The implementation lives in `crates/neotape-pax/`:

- `pax_codec.rs`: deterministic USTAR and PAX extended-header encoder
  implementing the NeoTape PAX Encoding Profile in
  [Plan metadata](../spec/09-plan-metadata.md#neotape-pax-encoding-profile).
- `pax_decode.rs`: push-based streaming USTAR and PAX extended-header decoder
  (including `GNU.sparse` 1.0) with zero `unsafe` code.
- `sparse.rs`: `SEEK_DATA`/`SEEK_HOLE` and `--zero-as-sparse` hole detection,
  minimum-hole coalescing, segment bounds, and `GNU.sparse` 1.0 ASCII map
  encoding/parsing.
- `extract.rs` and `extract_sys.rs`: safe `openat` + `O_NOFOLLOW` filesystem
  extractor with bottom-up post-order directory metadata restoration, shared by
  `neotape-extractor --extract-dir` and `mt-pax --extract`.
- `source_spec.rs`: tar-compatible opaque `OsStr` path rules and kernel-matched
  `-C` resolution.
- `walker.rs`: POSIX `lstat`/`readdir` traversal, `O_NOFOLLOW | O_NONBLOCK |
  O_NOCTTY` regular-file opening, and UID/GID name caching.
- `planner.rs`: iterative BFS/DFS directory scanning, parallel `lstat`/BLAKE3
  hashing, and 1-based slice packing (`neotape-plan`).
- `pipeline.rs`: `write_pax`, `SliceDriver`, `ActiveSlicePipeline`,
  `BoundedBuffer`, and `ResultStore`.

`crates/neotape-cli/src/bin/mt-pax.rs` and `neotape-archiver.rs` both call
`write_pax` with their own `PaxSink` implementations. Unplanned traversal emits
one logical slice (`slice = 1`) and resolves hardlinks across the walk by
`(dev, ino)`. Planned mode streams Plan v1 records through
`neotape_core::plan::PlanReader`, honors `/chdir/<path>`, builds deterministic
PAX headers directly from frozen plan fields without calling `lstat`, and opens
or closes slices according to 1-based plan slice numbers. Only the final slice
includes the 1024-byte tar End-of-Archive (EOA) trailer.

See [streaming boundaries](streaming-boundaries.md) for the shared I/O
boundaries across crates.

## Thread Roles

### 1. Driver / Walker Thread (caller thread)

One instance per `write_pax` call. Reads either Plan v1 entries or live
filesystem entries and dispatches them into `ActiveSlicePipeline`:

| Entry category | Dispatch path |
| --- | --- |
| Non-regular entries (dir, symlink, device, FIFO) | Encoded inline via `encode_entry_header` and sent to `order_tx` as `InlineBytes` |
| Small regular file (`< 4 MiB` with `io_threads > 1`) | Sent to `work_tx` as `WorkItem` plus an ordering token on `order_tx` as `WorkerResult` |
| Large regular file (`>= 4 MiB`, or `io_threads == 1`) | Sent to `order_tx` directly as `LargeEntry` |
| Hardlink (`PlanKind::Hardlink`) | Sent to `order_tx` as `PlannedHardlink` so the serializer resolves skipped-target promotion in order |

### 2. Serializer Thread

One instance per active slice. Consumes `order_rx` in strict FIFO sequence
order and pushes ordered chunks into `BoundedBuffer` (`bb1`):

- `InlineBytes`: pushes pre-encoded header or EOA bytes directly to `bb1`.
- `WorkerResult`: blocks on `ResultStore::take(seq)` for the worker output,
  records warnings and skipped targets, and pushes bytes to `bb1`.
- `LargeEntry`: runs `stream_large_file`, streaming chunks directly into `bb1`
  without buffering the whole file in memory.
- `PlannedHardlink`: emits the hardlink header, or applies the skipped-target
  promotion rule in [Plan metadata](../spec/09-plan-metadata.md) when the
  original target failed to open (for both planned and unplanned modes).

For skipped multi-link files, the serializer retains one `SkippedTarget` record
keyed by archive path until a subsequent hardlink in the same slice is promoted
to a regular file and later links are repointed to it.

### 3. Worker Threads

`io_threads.saturating_sub(1)` instances. When `io_threads == 1`, no worker
threads start and all regular files stream through `LargeEntry`.

Each worker loops:

1. Receives a `WorkItem` from `work_rx`.
2. Calls `serialize_small_file`, which opens the regular file with
   `open_regular_nofollow`, encodes its PAX header, reads its payload (verifying
   size and optional BLAKE3 digest), and appends 512-byte tar padding.
3. Publishes `WorkerOutput` to `ResultStore` keyed by `seq`.
4. On fatal error (such as `--strict` mismatch), records the error in
   `SharedFailure` and closes `ResultStore` and `bb1` to cancel the pipeline.

### 4. Output Thread

One instance per active slice. Pops chunks from `bb1`, updates the running
stream BLAKE3 hasher, and delivers each chunk to `PaxSink::write_chunk`.

- Supports `--buffer-waterline <0..=100>`: when partially filled, waits until
  occupancy reaches the waterline before draining to empty, reducing short
  writes on tape.
- On sink error, records the error in `SharedFailure` and closes `ResultStore`
  and `bb1`.

### 5. Progress Timer Thread

Controlled by `--progress <auto|always|never>` (default `auto` on TTY stderr).
`neotape_session::progress::PeriodicProgress` wakes every second, samples atomic
counters in `PaxProgressState`, and updates the stderr status line.

## Data Flow

```text
┌──────────┐  non-file entries (InlineBytes)
│  Driver  │────────────────────────────────────────────────┐
│ (caller) │                                                │
│          │  small files (WorkerResult)                    │
│          │  ─────┐                                        │
│          │       │  ┌─────────┐                           │
│          │       ├─►│ Worker  │── Result ──►┌───────────┐ │
│          │       │  │ 0..N-1  │ ResultStore │           │ │
│          │       │  └─────────┘             │Serializer │─┴─►┌─────┐───►┌──────┐
│          │  work │                          │ (ordered) │    │ bb1 │    │Output│
│          │  chan │                          │           │    └─────┘    │thread│
│          │  ────►│                          │           │               └──────┘
│          │       │                          │           │
│          │  large files & hardlinks         └─────▲─────┘
│          │  ──────────────────────────────────────┘
│          │             order_chan
└──────────┘
```

## Backpressure and Memory Bounds

| Structure | Capacity |
| --- | --- |
| `order_tx` / `order_rx` | `max(64, io_threads * 8)` items |
| `work_tx` / `work_rx` | `max(1, io_threads * 4)` items |
| `ResultStore` | `order_cap + worker_count` slots |
| `BoundedBuffer` (`bb1`) | `--output-buffer-size` bytes (default 256 MiB) |

`ResultStore` holds at least as many completed small-file outputs as can be in
flight in `order_chan` plus active workers, preventing deadlock when the
serializer pauses on large-entry streaming or `bb1` backpressure.

### Plan Files Scale with the Input

Plan files grow linearly with entry count and are never loaded into memory as a
whole. `PlanReader` streams one entry at a time, tracking only multi-link
target paths for the active slice up to `--metadata-buffer-size` (default
256 MiB, charging path length plus 128 bytes per entry). `neotape-archiver`
copies the leading `ch_catalog` stream using a fixed 256 KiB buffer, and
`neotape-extractor` writes `--catalog-output` frame by frame.

## Shutdown and Warning Preservation

1. `ActiveSlicePipeline::finish` drops `work_tx` and `order_tx` and joins all
   worker threads.
2. The serializer drains `order_rx`, flushes any pending `ResultStore` entries,
   closes `bb1`, and returns its collected warnings.
3. The output thread drains `bb1` and returns the `PaxSink` and BLAKE3 hasher.
4. All collected warnings are forwarded to `PaxSink::warn` before returning any
   recorded error or calling `PaxSink::end_slice`.
5. On early cancellation, `ActiveSlicePipeline::abort` sets cancellation,
   closes queues and buffers, joins all threads, and still drains collected
   warnings to `PaxSink::warn`.
