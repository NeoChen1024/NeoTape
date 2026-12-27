# NeoTape TODO

Actionable follow-ups, tooling improvements, and verification tasks not yet
implemented. Normative format and protocol rules remain in
[docs/spec/](docs/spec/); long-term format extension ideas live in
[docs/spec/11-future-extensions.md](docs/spec/11-future-extensions.md).

## Near-Term Implementation & Verification

- [ ] **Physical LTO-5 hardware regression for the Rust `header_version = 1` rewrite**
  Run [tests/hardware/run_lto5.py](tests/hardware/run_lto5.py) and
  [tests/hardware/audit_run.py](tests/hardware/audit_run.py) against an LTO-5
  test tape with release binaries (`target/release/`), covering:
  - Multi-volume signed Plan v1 archiving with BOT `RECOVERY.TAR` extraction
    and live compilation of `rescue/neotape_rescue.c` on the restored bundle.
  - TCP credit pipelining, lost-ACK replay suppression, and real EOT retry.
  - `--resume` position guard (`MTBSF 1` -> `MTBSR 1` -> `read_record` ->
    `MTFSF 1`) and `--skip-position-check` against real Linux `st` driver
    positioning.
  - Multi-volume `neotape-catalog`, `neotape-inspect`, and `neotape-scan`.
- [ ] **Intra-volume `volume_seq_num` change warning**
  Implement the advisory check from
  [docs/spec/05-volume-layout.md](docs/spec/05-volume-layout.md) in
  `neotape-inspect` (and `FrameValidator` if appropriate) to warn when
  `volume_seq_num` changes unexpectedly inside one physical or spool volume.
- [ ] **Optional tape drive hardware compression/encryption status notice**
  Before `neotape-write` writes to a `--tape` target, optionally query and log
  the drive's current hardware compression and encryption state (read-only
  sanity check, without modifying drive settings; see
  [docs/spec/08-security.md](docs/spec/08-security.md)).

## Workflow & Tooling Extensions

- [ ] **Off-Media Archive Summary Report**
  Define and implement the report. See
  [docs/spec/11-future-extensions.md](docs/spec/11-future-extensions.md#off-media-archive-summary-report-todo).
- [ ] **Partial Restore tooling (`neotape-extractor` / `neotape-read`)**
  Add slice selection and tape-file seeking. See
  [docs/spec/11-future-extensions.md](docs/spec/11-future-extensions.md#partial-restore-tooling).
- [ ] **File-level incremental backup (Plan v2)**
  Design and implement `/base_archive_uid/`, `/delete/`, `/meta/`, external
  plan diffing, and incremental restore application. See
  [docs/spec/11-future-extensions.md](docs/spec/11-future-extensions.md).
- [ ] **High-level multi-volume orchestrator**
  Provide a thin wrapper CLI or script over the composable low-level binaries
  to drive multi-volume exit code `3` loops, resume-file handling, BOT recovery
  bundle installation, and optional tape-changer (`mtx`) hooks.
- [ ] **Offline multi-copy salvage merge/heal tool**
  Build an offline tool that merges two partially damaged copies (tapes or
  spools) of the same `archive_uid` by matching `global_frame_seq_num` and
  verified `frame_hash` / logical replay equivalence into a complete restored
  stream.
