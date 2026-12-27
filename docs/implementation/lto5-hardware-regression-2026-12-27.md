# LTO-5 Hardware Regression — 2026-12-27

Status: completed hardware regression; empirical observations, not format guarantees.

This report records the first physical LTO-5 hardware regression for the
pure-Rust `header_version = 1` rewrite (`crates/`) and the standalone C99
rescue extractor (`rescue/`). It supersedes the C++20
[2026-10-02 report](lto5-hardware-regression-2026-10-02.md).

The four-cartridge campaign and `--resume` smoke test ran on commit `37d076a`
with `3rdparty/BLAKE3` at `6aab490`. The upgraded C99 `neotape_rescue` readback
ran on commit `b14e85e` against the same four cartridges.

## Environment and Input

- Tape drive: HP Ultrium 5-SCSI, firmware `X6ED`, at `/dev/nst0`.
- Tape host: `x86_64` Debian 13, Linux `6.12.122+deb13-amd64`, `glibc 2.41`,
  `rustc 1.100.1`, Intel Xeon E3-1285L v4.
- Data host: `x86_64` Linux `6.18.71-1-lts`, `glibc 2.44`, `rustc 1.101.0`.
- Transport: 10 GbE LAN over TCP (`tcp://`) between the data host (`neotape-archiver`,
  `neotape-extractor`) and the tape host (`neotape-write`, `neotape-read`,
  `neotape-inspect`, `neotape-scan`, `neotape-catalog`, `neotape_rescue`).
- Media: four freshly `mkltfs`-formatted LTO-5 cartridges. Each volume overwrote
  LTFS Partition 0 (about 32–34 GiB usable per cartridge) with `mt compression 0`
  during writes. No repartitioning or full-tape erase occurred.
- Archive settings: `1 MiB` NeoTape records, Plan v1 `ch_catalog` before slice 1,
  12 slices, Ed25519 signed frames using test-only signify regression keys,
  `--replay-window 64`, `--output-buffer-size 256M`, and `--io-threads 8`.
- Source snapshot: 80,569,877,485 bytes (75.04 GiB) across 9,607 entries
  (4,289 regular files, 2,568 directories, and 2,750 symlinks), hashed
  independently with SHA-256 before archiving.
- Binaries: `cargo build --release --workspace` on both hosts.

## Four-Cartridge Signed Campaign

`run_lto5.py --prompt-cartridge --eject` ran one persistent `neotape-archiver`
and one persistent `neotape-extractor` across all four cartridges.

| Volume | Stop condition | Physical records | 1-based `global_seq` | Frame bytes | Write | Read |
| --- | --- | ---: | --- | ---: | ---: | ---: |
| 1 | 257 MiB software cap (including 260 KiB BOT bundle) | 256 | 1–256 | 0.250 GiB | 20.71 s | 17.27 s |
| 2 | Real EOT (`ENOSPC`) | 34,185 | 255–34,439 | 33.38 GiB | 292.71 s | 259.49 s |
| 3 | Real EOT (`ENOSPC`) | 32,650 | 34,439–67,088 | 31.88 GiB | 290.12 s | 272.37 s |
| 4 | Clean `archive_end` | 9,812 | 67,088–76,899 | 9.58 GiB | 94.83 s | 73.65 s |

Times include drive positioning, filemarks, signing/verification, and network
transfer. Volume 2 and Volume 3 sustained about 113–117 MiB/s on writes and
120–132 MiB/s on readback. No unreadable tape record occurred.

`audit_run.py` confirmed 76,903 physical records and 76,899 unique logical
records (2 `ch_catalog`, 76,896 `ch_content`, and 1 `archive_end`). Four
logical frames were replayed across volume boundaries and suppressed on
readback:

- `255` and `256`: the TCP proxy withheld `ack_frame` for `global_seq = 255`
  on Volume 1; Volume 2 replayed `255` and `256` from the replay window.
- `34,439` and `67,088`: at each physical EOT boundary, the final record stayed
  unacknowledged and the next cartridge reissued it with a rebound
  `volume_seq_num`, `frame_hash`, and Ed25519 signature.

Additional checks in the same run:

- Variable block mode: Volume 1 forced `mt setblk 512` before both write and
  read; both `neotape-write` and `neotape-read` restored variable block mode
  (`Tape block size 0 bytes`).
- Read-only CLI checks: `neotape-inspect --require-signed` and `neotape-scan -v`
  passed on Volume 1 (17.15 s / 5.28 s) and Volume 4 (86.55 s / 68.47 s).
  `neotape-catalog --require-signed --format summary` passed on Volume 1
  (2.17 s).
- Catalog and content equality: `restored.plan` matched `source.plan`
  byte-for-byte (2,024,568 bytes). External `LC_ALL=C.UTF-8 bsdtar -xpf`
  unpacked all 9,607 entries (179.09 s), matching every path, file type, mode,
  symlink target, size, and SHA-256 digest.
- Independent BLAKE3 check: `neotape-archiver`'s reported `pax_blake3` and
  `b3sum restored.pax` (80,585,891,840 bytes) both produced
  `8b8bc98df1fb0bcf6029c5c8ee9f1bcb8b1a739f48ec88970a47e2d43e0b07aa`.

## Physical `--resume` Position Guard Smoke Test

`test_tape_resume.py` tested Linux `st` `--resume` positioning against a
three-slice, 18 MiB signed Plan v1 archive with a BOT recovery bundle (64 s
total):

1. Volume 1 stopped at `--max-volume-bytes 11M` (exit `3`) after writing BOT,
   `ch_catalog`, slice 1, and a partial slice 2.
2. `neotape-write --resume` rejected BOT (`file 0`), `file 1` (`ch_catalog`),
   and `file 2` (before slice 1) with exit `1` without overwriting data.
3. After positioning at `file 3` (`mt fsf 3`), `neotape-write --resume`
   verified the preceding slice 1 boundary via `MTBSF`/`MTBSR` and completed
   slices 2–3 through `archive_end`.
4. `neotape-inspect --require-signed`, `neotape-catalog --require-signed`,
   Rust `neotape-extractor`, live BOT-compiled C99 `neotape_rescue`, and
   `bsdtar` all verified and matched byte-for-byte.

`--skip-position-check` was verified in automated tests and was not exercised
on physical tape.

## Standalone C99 `neotape_rescue` Four-Cartridge Readback

The four intact cartridges from the campaign were read back directly on the
tape host into `b3sum` using `./neotape_rescue --tape /dev/nst0 --prompt-next`:

1. **Scalar single-threaded BOT build (`37d076a`, `performance` governor)**:
   extracted from Cartridge 1 BOT via `tar -b 512 -xf /dev/nst0` and compiled
   offline with `make`. Under `schedutil` governor, scalar BLAKE3 fell slightly
   behind LTO-5 streaming speed on the Xeon E3-1285L v4. Switching to
   `performance` completed all four cartridges in `18:38.51` wall time
   (including manual swaps), reporting `207.86s user / 40.08s system` versus
   `46.84s user / 20.97s system` for `b3sum` (`4.44x` user CPU ratio).
2. **AVX2 SIMD + 3-stage `pthread` build (`b14e85e`, `schedutil` governor)**:
   compiled with default `make` and run with the CPU deliberately switched back
   to `schedutil`. All four cartridges streamed without observable drive
   slowdown in `20:53.39` wall time (including manual swaps), reporting
   `136.34s user / 105.25s system` versus `118.08s user / 48.66s system` for
   `b3sum` (`1.15x` user CPU ratio, about `3.85x` less user CPU per clock than
   the scalar build).

Both runs verified `slices=12`, `content_bytes=80585891840`,
`content_frames=76896`, `catalog_frames=2`, `dropped_catalog_frames=0`, and
`suppressed_replays=4` (`255`, `256`, `34439`, `67088`), and both emitted the
exact `b3sum` digest
`8b8bc98df1fb0bcf6029c5c8ee9f1bcb8b1a739f48ec88970a47e2d43e0b07aa`.

## Hardware Discovery: BOT Bundle Block Size

`neotape-write --recovery-bundle` defaults to `256 KiB` tape records for the
BOT tar file. On Linux `st` in variable-block mode, plain `tar -xf /dev/nst0`
uses a `10 KiB` read buffer and fails with `ENOMEM`. Operators must pass
`tar -b 512 -xf /dev/nst0` or `dd if=/dev/nst0 bs=1M | tar -xf -`.
[rescue/README.md](../../rescue/README.md),
[recovery-bundle.md](recovery-bundle.md), and `tests/hardware/` were updated
accordingly.

## Limitations

No physical media read error was manufactured during this campaign. Spool-based
fault injection and `--salvage` tests do not certify recovery from an
uncorrectable physical tape read failure.
