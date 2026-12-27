# NeoTape Minimal C99 Rescue Extractor

`neotape_rescue.c` is a standalone C99 disaster-recovery extractor for NeoTape
`header_version = 1` archives. It reads tape devices and spool directories,
checks frame integrity and archive completion, and writes verified `ch_content`
bytes to stdout.

## Build

On a host with GNU `make` and a C99 compiler, run `make` in the extracted
bundle directory or in `rescue/`:

```sh
make
```

By default, `make` enables runtime-dispatched BLAKE3 C SIMD intrinsics
(`SSE2`/`SSE4.1`/`AVX2`/`AVX-512` on `x86_64`, `NEON` on `aarch64`) and a
3-stage POSIX `pthread` pipeline (reader, verifier, writer) so restore keeps up
with high-speed LTO drives.

To build without SIMD or without `pthreads`, pass `PORTABLE=1` and/or
`THREADS=0`:

```sh
make PORTABLE=1 THREADS=0
```

This `Makefile` requires GNU `make`. If GNU `make` is not available, compile a
portable single-threaded binary directly with one offline command from the
extracted bundle directory:

```sh
cc -O2 -std=c99 -Iblake3 -DNEOTAPE_RESCUE_NO_THREADS \
  -DBLAKE3_NO_SSE2 -DBLAKE3_NO_SSE41 -DBLAKE3_NO_AVX2 -DBLAKE3_NO_AVX512 \
  -DBLAKE3_USE_NEON=0 \
  neotape_rescue.c blake3/blake3.c blake3/blake3_dispatch.c blake3/blake3_portable.c \
  -o neotape_rescue
```

## Restore from Tape

Rewind the tape first. If the tape holds a BOT recovery bundle, extract the
bundle before you restore the archive (`neotape-write` defaults to 256 KiB
bundle records, so pass `-b 512` or pipe through `dd bs=1M` in variable block
mode to avoid `ENOMEM` from tar's 10 KiB default buffer):

```sh
mt -f /dev/nst0 rewind
tar -b 512 -xf /dev/nst0
# Or, independent of bundle block size (up to 1 MiB):
# dd if=/dev/nst0 bs=1M | tar -xf -
cd neotape-rescue
make
```

Position the tape at BOT or directly after the bundle, then extract the archive
stream into `bsdtar` or `tar`:

```sh
mt -f /dev/nst0 rewind
./neotape_rescue --tape /dev/nst0 --prompt-next | LC_ALL=C.UTF-8 bsdtar -xpf - -C /restore
```

Set `LC_ALL=C.UTF-8` when you unpack with `bsdtar` so UTF-8 pathnames decode
correctly in non-UTF-8 shells.

If an archive spans multiple cartridges on one drive, `--prompt-next` pauses on
`/dev/tty` at end-of-data so the operator can load the next cartridge. Use
`-B SIZE` (default `64M`, for example `-B 256M` on LTO-8/9) to adjust the
total pipeline buffer budget, or `-B 0` to run synchronously on one thread.
Use `--progress auto|always|never` (default `auto`) to control the 1-second
stderr status line. The status line shows rates, elapsed time, buffer usage, and
volume, slice, and frame numbers. For `--spool` reads, it also shows completion
percentage and ETA, assuming one archive per spool set.

## Restore from Spool Directories

Pass each spool directory in volume order with `--spool`:

```sh
./neotape_rescue --spool ./vol1 --spool ./vol2 | LC_ALL=C.UTF-8 bsdtar -xpf - -C /restore
```

Use `-o FILE` to write the verified stream to a regular file instead of stdout.

## Verification Scope

`neotape_rescue` checks these conditions before reporting exit status `0`:

- 512-byte `header_version = 1` fixed header layout, reserved zero fields,
  zero payload padding, and UTF-8 `archive_name`.
- Single-pass BLAKE3 `logical_frame_hash` and `frame_hash` on every frame.
- Constant archive prefix across all frames and non-interleaved channel order.
- Equivalent replay suppression within the 1024-frame replay window.
- Final `archive_end` frame matching `total_slices`, `total_content_bytes`,
  and the `"NeoTape-chain\0"` `archive_digest`.

If the input ends before `archive_end`, `neotape_rescue` exits with status `1`.
By default, `neotape_rescue` applies the Advisory Catalog Exception from
`04-validation.md`: if a `ch_catalog` frame fails payload padding or
`frame_hash` verification, the tool prints a warning, drops the catalog
payload, and downgrades a cascading `archive_digest` mismatch while enforcing
all `ch_content` frames, `total_slices`, and `total_content_bytes`. Pass
`--strict` to reject damaged `ch_catalog` frames instead.

If `base_archive_uid` is non-zero, `neotape_rescue` prints a warning to stderr
that only this archive's `ch_content` stream is emitted without applying parent
deltas. `neotape_rescue` checks BLAKE3 integrity only and does not verify
Ed25519 signatures.

## Building the BOT Recovery Bundle

From the NeoTape repository root, run `rescue/build_bundle.sh` to generate a
POSIX pax tarball (`bot.tar`) that contains this tool, the BLAKE3 C sources,
and `docs/spec/*.md`:

```sh
rescue/build_bundle.sh output/bot.tar
```
