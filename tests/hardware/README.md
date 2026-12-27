# Opt-in LTO regression

These scripts are excluded from default `cargo test` runs. `run_lto5.py`
**overwrites Partition 0 of the named test tape**. Run it only after the
operator authorizes destroying that partition. It does not reformat the tape or
change partition sizes.

The scripts require Python 3.11 or newer, `mt`, and `bsdtar`.

Build release binaries for streaming. A debug build can starve the drive:

```sh
cargo build --release --workspace
```

`prepare_source.py SOURCE NEW_RUN_DIRECTORY PLANNER` copies a 36.5 GiB subset
without modifying the source. It records independent SHA-256 digests, builds a
Plan v1 file (`source.plan`), and generates `recovery.tar` with
`rescue/build_bundle.sh`. Allow approximately 160 GiB in the run directory.
With `--in-place`, it hashes and plans `SOURCE` directly; keep `SOURCE`
unmodified until comparison finishes.

`run_lto5.py --device DEVICE --root RUN_DIRECTORY --repo REPOSITORY
[--bin-dir target/release]` performs these steps:

1. Disables hardware compression (`mt compression 0`), sets fixed 512-byte
   blocks, and writes a 257 MiB volume with `recovery.tar` while a proxy
   withholds ACK 255.
2. Reads the volume back into a persistent `neotape-extractor`, then runs
   `neotape-inspect` and `neotape-scan` to verify BOT prefix skipping.
3. Repeats partition overwrites until the archive completes, reading each
   volume back before the next overwrite.
4. Extracts the restored PAX archive with `LC_ALL=C.UTF-8 bsdtar -xpf` and
   compares every entry against `source-manifest.json`.
5. Restores `mt compression 1` in `finally`, including on failure or signal.

The controller checks Partition 0 and `ONLINE` before starting. Do not run
other tape commands concurrently. If `SIGKILL` or host failure bypasses
cleanup, restore compression manually after stopping all tape processes.

Run `audit_run.py RUN_DIRECTORY` after `run_lto5.py` finishes. It cross-checks
producer ACKs (`archiver.log`), 1-based readback sequences (`v*-read.log` or
captured `records.tsv`), suppressed replays (`extractor.log`), and the source
comparison result.

`replay_cases.py REPOSITORY CASE_DIRECTORY [--bin-dir DIR] [--verify-key PUB]`
verifies that the baseline case restores cleanly and that fault cases
(`missing-content`, `damaged-header`, `bad-signature`, `conflicting-replay`)
are rejected by `neotape-read` and `neotape-extractor --require-signed`.

`spool_enospc.sh BIN_DIRECTORY` requires `sudo` for three small tmpfs mounts
whose capacities are not multiples of 1 MiB. It writes across them, verifies
exit status `3` on full volumes, restores and compares against source, then
appends a partial tail record and verifies identical recovery.

`spool_fat_iso.sh BIN_DIRECTORY` requires `sudo`, `mkfs.fat`, and `xorriso`. It
writes across two short-name-only `msdos` FAT12 mounts, restores them, then
images both spools as ISO 9660 Level 1 without Rock Ridge or Joliet and
verifies identical readback.
