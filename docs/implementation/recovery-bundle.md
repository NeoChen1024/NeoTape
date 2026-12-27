# Recovery Bundle Implementation

Status: implemented in `rescue/`.

## Strategy

NeoTape packages a standalone, minimal C99 restore utility inside the optional
BOT recovery bundle (`RECOVERY.TAR` / `bot.tar`).

This separates long-term emergency disaster recovery from the main Rust
toolchain:

- The **main Rust workspace** provides the day-to-day CLI tools, multi-threaded
  archiving, signing, catalog inspection, and socket pipelines.
- The **minimal C99 rescue extractor** (`rescue/neotape_rescue.c`) requires
  only a standard C99 compiler and the bundled BLAKE3 C files from
  `3rdparty/BLAKE3/c/`. Running `make` enables runtime-dispatched BLAKE3 C SIMD
  intrinsics and a 3-stage POSIX `pthread` pipeline to match LTO streaming
  rates, while `make PORTABLE=1 THREADS=0` (or one offline `cc -O2 -std=c99`
  command with `-DNEOTAPE_RESCUE_NO_THREADS` and portable BLAKE3 macros) builds
  a zero-SIMD, single-threaded fallback decades later.

## Scope of `rescue/neotape_rescue.c`

The rescue tool stays intentionally narrow so it remains small, auditable, and
easy to verify:

- Reads NeoTape records from a tape device (handling filemarks and skipping an
  optional BOT tar prefix until NeoTape magic matches) or from a spool
  directory (`NT<file-num>.NTS` sorted numerically).
- Validates the 512-byte `header_version = 1` fixed header, reserved zero
  fields, zero payload padding, and single-pass BLAKE3 `logical_frame_hash` and
  `frame_hash`.
- Verifies archive identity consistency, warns prominently on stderr if
  `base_archive_uid` is non-zero, and suppresses equivalent physical replays by
  `global_frame_seq_num` and `logical_frame_hash`.
- Requires a valid `archive_end` frame before reporting success, verifies
  `total_slices`, `total_content_bytes`, and the `"NeoTape-chain\0"`
  `archive_digest`, and exits non-zero if input ends before `archive_end`.
- Applies the Advisory Catalog Exception by default so a damaged `ch_catalog`
  frame does not block disaster recovery of intact `ch_content` data; passing
  `--strict` rejects damaged `ch_catalog` frames instead.
- Emits verified `ch_content` payload bytes to stdout so an operator pipes the
  stream directly to `bsdtar -xf -` or `tar -xf -` (using a UTF-8 locale such
  as `LC_ALL=C.UTF-8` when extracting with `bsdtar`).
- Supports multi-volume continuation across ordered `--tape` / `--spool` inputs
  or sequential cartridges on one tape drive (`--prompt-next`).

It intentionally omits archive creation, socket networking, catalog parsing,
and signing creation.

## Continuous Cross-Implementation Verification

To prevent drift between the main Rust implementation and the C99 rescue
extractor, the automated test suite compiles `rescue/neotape_rescue.c` from an
extracted recovery bundle and executes it against Rust-generated multi-volume,
replayed, and BOT-prefixed archives as well as independent golden vectors.

## Bundle Contents and Format

The bundle builder (`rescue/build_bundle.sh`) creates a POSIX pax tar archive
(`--format=pax`) rooted at `neotape-rescue/` containing:

- `neotape_rescue.c`, `Makefile`, and `README.md` (documenting the exact
  portable `cc -O2` command, BLAKE3 flags, and UTF-8 locale note for `bsdtar`)
- BLAKE3 C sources copied from `3rdparty/BLAKE3/c/` into `blake3/`
  (`blake3.c`, `blake3_dispatch.c`, `blake3_portable.c`, `blake3_sse2.c`,
  `blake3_sse41.c`, `blake3_avx2.c`, `blake3_avx512.c`, `blake3_neon.c`,
  `blake3.h`, `blake3_impl.h`)
- Normative format specification documents copied from `docs/spec/` into
  `spec/`

## Writing the Bundle

Pass the generated tar to a non-append `neotape-write` invocation:

```sh
neotape-write --connect unix:///run/neotape/archive.sock \
  --tape /dev/nst0 --erase \
  --recovery-bundle output/bot.tar
```

For physical tape, recovery-bundle records use a separate block size (default
256 KiB). The writer zero-pads only the final bundle record and writes a
filemark before switching to the archive's `volume_block_size_kib * 1024`
record size. When extracting the bundle from a variable-block tape device, pass
`tar -b 512 -xf /dev/nst0` (or `dd if=/dev/nst0 bs=1M | tar -xf -`) so `tar`'s
default 10 KiB read buffer does not trigger `ENOMEM`.

For a spool target, the writer stores the tar byte-for-byte as `RECOVERY.TAR`
at the spool root. Readers ignore `RECOVERY.TAR` because it sits outside the
numbered `NT<file-num>.NTS` stream. `--recovery-bundle` is incompatible with
`--append`.
