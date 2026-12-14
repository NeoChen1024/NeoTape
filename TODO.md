# NeoTape TODO

Actionable follow-ups, tooling improvements, and verification tasks not yet
implemented. Normative format and protocol rules remain in
[docs/spec/](docs/spec/); long-term format extension ideas live in
[docs/spec/11-future-extensions.md](docs/spec/11-future-extensions.md).

## Near-Term Implementation & Verification

- [ ] **Intra-volume `volume_seq_num` change warning**
  Implement the advisory check from
  [docs/spec/05-volume-layout.md](docs/spec/05-volume-layout.md) in
  `neotape-inspect` (and `FrameValidator` if appropriate) to warn when
  `volume_seq_num` changes unexpectedly within a single physical or spool
  volume.
- [ ] **Physical LTO hardware regression for recent protocol/format changes**
  Exercise the new behaviors on a real LTO drive and expand
  `tests/hardware/run_lto5.py` to cover:
  - TCP credit pipelining (`next_frame(credit)`, `max_replay_window = 1024`,
    stop-on-`archive_end` with multiple archives on one tape).
  - `--resume-mode` position guard (`MTBSF 1` -> `MTBSR 1` -> `read_record` ->
    `MTFSF 1`) against real Linux `st` driver positioning and `--force`.
  - Plan v2 archives (`-H --hash`, self-contained slices, multi-volume
    `neotape-catalog`).
- [ ] **Optional tape drive hardware compression/encryption status notice**
  Before `neotape-write` writes to a `tape:` target, optionally query and log
  the drive's current hardware compression and encryption state (read-only
  operator sanity check, without modifying drive settings; see
  [docs/spec/08-security.md](docs/spec/08-security.md)).

## Workflow & Tooling Extensions

- [ ] **Off-Media Archive Summary Report**
  Define and implement the report. See
  [docs/spec/11-future-extensions.md](docs/spec/11-future-extensions.md#off-media-archive-summary-report-todo).
- [ ] **Partial Restore tooling (`neotape-extractor` / `neotape-read`)**
  Add slice selection and tape-file seeking. See
  [docs/spec/11-future-extensions.md](docs/spec/11-future-extensions.md#partial-restore-tooling).
- [ ] **High-level multi-volume orchestrator**
  Provide a thin wrapper CLI or script over the composable low-level binaries
  to drive multi-volume exit code `3` loops, resume-file handling, BOT recovery
  bundle installation, and optional tape-changer (`mtx`) hooks.
- [ ] **Offline multi-copy salvage merge/heal tool**
  Build an offline tool that merges two partially damaged copies (tapes or
  spools) of the same `archive_uuid` by matching `global_frame_seq_num` and
  verified `frame_hash` / logical replay equivalence into a complete restored
  stream.
