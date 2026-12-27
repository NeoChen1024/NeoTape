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
  `volume_seq_num` changes unexpectedly inside one physical or spool volume.
- [ ] **Optional tape drive hardware compression/encryption status notice**
  Before `neotape-write` writes to a `--tape` target, optionally query and log
  the drive's current hardware compression and encryption state (read-only
  sanity check, without modifying drive settings; see
  [docs/spec/08-security.md](docs/spec/08-security.md)).

## CLI Usability Improvements

- [ ] **Interactive multi-volume prompting on `neotape-write` and `neotape-read`**
  Add `--prompt-next` (with optional `--eject`) to `neotape-write` and
  `neotape-read` so multi-cartridge runs do not require a manual shell loop or
  repeated `mt` invocations.
- [ ] **Summary-only mode for `neotape-inspect`**
  Add `--summary` (or `-q`) to omit the per-frame table on large tapes while
  printing the archive summary and compliance result (enabling inline stderr
  progress even when stdout is a terminal).
- [ ] **Cleaner `--help` layout, human-readable defaults, and shell completions**
  Display byte-size defaults in `--help` as `64G` / `256M` instead of raw
  decimal integers, group options with `clap` `help_heading` sections and
  `after_help` examples, and add shell completion generation (`bash`, `zsh`,
  `fish`).
- [ ] **Human-readable and machine-readable listing formats**
  Add `-H` / `--human-readable` sizes and optional `--json` output to
  `neotape-catalog` and `neotape-inspect`.
- [ ] **Consistent `-v` verbosity semantics across `neotape-plan`, `mt-pax`, and `neotape-archiver`**
  Align `-v` and `-vv` levels now that periodic progress is controlled
  independently by `--progress`.
- [ ] **Actionable client-side error propagation and permission preservation**
  Surface producer `error` frames cleanly on `neotape-write` instead of
  reporting `Broken pipe`, add recovery hints to common media/position errors,
  and preserve existing file permissions (for example `0600`) when
  `AtomicOutputWriter` replaces a regular file.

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
