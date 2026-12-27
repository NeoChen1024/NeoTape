# Opt-in LTO Regression Harness

These scripts are excluded from default `cargo test` runs. `run_lto5.py` and
`test_tape_resume.py` **overwrite Partition 0 of the named test tape(s)**. Run
them only after the operator authorizes destroying Partition 0 on those test
cartridges. The scripts never reformat a tape or change partition sizes.

The scripts require Python 3.11 or newer, `mt`, `tar`, `cc`, and `bsdtar`.

Build release binaries on every participating host before streaming:

```sh
cargo build --release --workspace
```

## 1. Prepare Source Snapshot

`prepare_source.py` builds a clean readable snapshot, an independent SHA-256
manifest (`source-manifest.json`), a 1-based Plan v1 (`source.plan`), and a
BOT recovery bundle (`recovery.tar` via `rescue/build_bundle.sh`). It accepts
one or more source directories and skips unreadable entries or special files:

```sh
python3 tests/hardware/prepare_source.py \
  --root RUN_DIR --planner target/release/neotape-plan \
  --target-gib 80 SOURCE1 [SOURCE2 ...]
```

Pass `--in-place` with a single source directory to hash and plan in place
without copying (keep the source unmodified until verification finishes).

## 2. Run Multi-Volume LTO-5 Regression

`run_lto5.py` supports both single-host Unix-domain sockets and cross-host
SSH + TCP execution (`--tape-host`, `--tape-bin-dir`, `--listen-host`,
`--connect-host`, optional `--base-port` for fixed firewall ports), as well as
single-cartridge overwrite or operator-prompted multi-cartridge swaps
(`--prompt-cartridge`, optional `--eject`):

```sh
# Cross-host TCP with multi-cartridge swaps:
python3 tests/hardware/run_lto5.py \
  --device /dev/nst0 --root RUN_DIR --repo . \
  --tape-host TAPE_HOST --tape-bin-dir '$HOME/vcs/NeoTape/target/release' \
  --listen-host DATA_HOST_IP --prompt-cartridge
```

Each run performs these checks:

1. Verifies Partition 0 and `ONLINE`, disables hardware compression (`mt
   compression 0`), and sets fixed 512-byte blocks before Volume 1 write and
   read to confirm both `neotape-write` and `neotape-read` restore variable
   block mode (`block size 0`).
2. Writes Volume 1 with `recovery.tar` at BOT and a software cap (default
   `257M`) through a proxy withholding ACK `255` (configurable via
   `--drop-ack-seq`).
3. Reads each written volume back into a persistent `neotape-extractor` (also
   capturing `--catalog-output`), runs `neotape-inspect`, `neotape-scan`, and
   `neotape-catalog` on Volume 1 (plus `inspect` and `scan` on the final
   volume), and extracts `recovery.tar` from tape to compile `neotape_rescue.c`
   with `cc -O2 -std=c99 -Wall -Wextra -Werror`.
4. Loops across remaining volumes (prompting for the next cartridge when
   `--prompt-cartridge` is set) until `archive_end`.
5. Unpacks `restored.pax` with `LC_ALL=C.UTF-8 bsdtar -xpf`, compares every
   manifest entry's path, type, mode, symlink target, and SHA-256 digest, and
   verifies `restored.plan` matches `source.plan` byte-for-byte.
6. Restores `mt compression 1` in `finally`, including on error or signal.

## 3. Audit the Run

Run `audit_run.py RUN_DIRECTORY` after `run_lto5.py` completes to cross-check
producer ACKs (`archiver.log`), 1-based readback sequences (`v*-read.log` or
captured `records.tsv`), suppressed replays (`extractor.log`), and the source
comparison result.

## 4. Physical Tape `--resume` & C99 Rescue Smoke Test

`test_tape_resume.py` writes a small 3-slice Plan v1 archive (~18 MiB) with a
BOT recovery bundle, interrupts after slice 1, verifies `--resume` rejects BOT
and mid-tape non-EOD positions, resumes cleanly at slice 2 to `archive_end`,
and verifies byte-identical restoration between Rust `neotape-extractor` and
the live-compiled C99 `neotape_rescue` read directly from `/dev/nst0`:

```sh
python3 tests/hardware/test_tape_resume.py \
  --device /dev/nst0 --repo . \
  --tape-host TAPE_HOST --listen-host DATA_HOST_IP
```

## 5. Additional Fault & Filesystem Scripts

- `replay_cases.py REPO CASE_DIR [--bin-dir DIR] [--verify-key PUB]`: checks
  baseline restore and fault rejections against signed spool fixtures.
- `spool_enospc.sh BIN_DIR`: requires `sudo` for small tmpfs mounts verifying
  exit status `3` and crash-tail partial-record recovery.
- `spool_fat_iso.sh BIN_DIR`: requires `sudo`, `mkfs.fat`, and `xorriso` to
  verify FAT12 8.3 short names and ISO 9660 Level 1 readback.
