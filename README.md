# NeoTape

<p align="center">
  <img src="NeoTape-256px.png" alt="NeoTape pixel art logo">
</p>

NeoTape is a multi-volume backup container for LTO tape drives, with tools to
write, verify, and restore archives.

This is an early-stage, single-developer project. The on-media format is
`header_version = 1`. The format and CLI interfaces can still change without
backward compatibility.

## Container Format

NeoTape wraps a payload byte stream, typically a POSIX pax archive, in
fixed-size tape records. NeoTape does not transform the payload bytes: the
concatenated `ch_content` bytes match the original stream, so `bsdtar` or GNU
`tar` reads a restored pax archive directly, and raw streams such as `zfs send`
or `btrfs send` work the same way.

```text
Archive                  one backup set, identified by 32-byte archive_uid
  └─ Volume              one tape cartridge or one spool directory
       ├─ ch_catalog     optional leading Plan v1 tape file (slice 0)
       ├─ ch_content     one or more slices (1-based tape files closed by filemarks)
       └─ archive_end    terminal summary frame (slices, content bytes, digest chain)
            └─ Frame     one fixed-size tape record: 512-byte header + payload
```

| Property | Format mechanism |
| --- | --- |
| Integrity | Every frame carries a single-pass BLAKE3 `frame_hash` covering its canonical record and volume index, plus a chained `archive_digest` in `archive_end`. |
| Authenticity | Every frame can carry an Ed25519 signature using OpenBSD `signify`-compatible keys. Writers authenticate source servers before writing. |
| Seeking | Each slice is a separate tape file, so hardware filemark seeks reach any slice directly. |
| Multiple volumes | Sequence numbers run across volumes. Unconfirmed records at end-of-tape replay on the next volume, and readers verify and suppress duplicates. |
| Catalog | A planned archive writes its Plan v1 file list as a leading `ch_catalog` stream before slice 1 so operators can list contents without restoring. |
| Emergency recovery | A volume can begin with a plain POSIX pax tar (`RECOVERY.TAR`) containing the standalone C99 `neotape_rescue.c` extractor, BLAKE3 C sources, and `docs/spec/`. |

The hash and signature algorithms are fixed. In-volume error correction stays
in the drive, and cross-volume parity is out of scope. The
[specification](docs/spec/) is authoritative; start with
[terminology](docs/spec/01-terminology.md) and the
[frame header](docs/spec/02-frame-header.md).

## Writing and Reading an Archive

Stream production and tape I/O run as separate processes connected by a TCP or
Unix-domain socket. The producer runs across the full archive. A writer or
reader runs once per volume, so changing cartridges starts the next client.

```sh
# Generate a Plan v1 manifest, then serve the archive.
neotape-plan -C /data -o home.plan photos docs
neotape-archiver --listen unix:///run/neotape/home.sock --plan home.plan

# Run one writer per tape. Exit status 3 means the volume is full; load the next tape.
neotape-write --connect unix:///run/neotape/home.sock --tape /dev/nst0 --erase

# Restore: run one extractor for the archive and one reader per tape.
neotape-extractor --listen unix:///run/neotape/restore.sock -o home.pax
mt -f /dev/nst0 rewind
neotape-read --tape /dev/nst0 --connect unix:///run/neotape/restore.sock
```

Tape readers start at the current tape position and never rewind the drive.
Replace `--tape DEV` with `--spool DIR` to use a spool directory anywhere a
tape is accepted.

## Tools

Cargo builds all 11 executables into `target/debug/` or `target/release/`. Run
any executable with `--help` to view its options.

| Command | Description |
| --- | --- |
| [neotape-plan](docs/implementation/cli-tooling.md#planner-neotape-plan) | Scan source trees and assign entries to 1-based Plan v1 slices. |
| [neotape-archiver](docs/implementation/cli-tooling.md#tcp-archive-pipeline) | Serve a `payload_pax` archive as NeoTape frames, with optional catalog, signing, and resume checkpoints. |
| [neotape-raw-store](docs/implementation/cli-tooling.md#raw-byte-stream-store-neotape-raw-store) | Serve an arbitrary byte stream from stdin or a file as a single-slice `payload_raw` archive. |
| [neotape-write](docs/implementation/cli-tooling.md#tcp-archive-pipeline) | Verify incoming frames and write one volume to `--tape`, `--spool`, or `--null`. |
| [neotape-read](docs/implementation/cli-tooling.md#extractor-and-reader-neotape-extractor-neotape-read) | Read one volume from `--tape` or `--spool` and forward records to an extractor. |
| [neotape-extractor](docs/implementation/cli-tooling.md#extractor-and-reader-neotape-extractor-neotape-read) | Validate frames across volumes and write or directly extract `ch_content`; `--salvage` extracts around damage. |
| [neotape-catalog](docs/implementation/cli-tooling.md#catalog-preview-neotape-catalog) | Extract or format an archive's leading `ch_catalog` stream or a local Plan v1 file. |
| [neotape-inspect](docs/implementation/cli-tooling.md#inspect-neotape-inspect) | Display frame headers and a format compliance report for one volume. |
| [neotape-scan](docs/implementation/cli-tooling.md#scan-neotape-scan) | List archives on a medium by reading the first frame of each tape file, or rebuild a `.resume` file. |
| [neotape-dump](docs/implementation/cli-tooling.md#raw-tape-dump-neotape-dump) | Copy raw tape records and filemarks to a spool directory without parsing frames. |
| [mt-pax](docs/implementation/cli-tooling.md#standalone-pax-tool-mt-pax) | Standalone multi-threaded POSIX pax writer and safe `O_NOFOLLOW` extractor. |

See [Signing and verification](docs/implementation/cli-tooling.md#signing-and-verification)
for Ed25519 options and
[Resuming an interrupted archive](docs/implementation/cli-tooling.md#resuming-an-interrupted-archive)
for slice-level resume workflows.

## Building

Requires a Rust toolchain supporting Edition 2024, plus a C99 compiler (`cc`) and
`tar` for the standalone BOT rescue extractor (`rescue/`). Integration tests
also use `bsdtar` and GNU `tar`.

```sh
git submodule update --init --recursive
cargo build --release --workspace
cargo test --workspace
```

Build the standalone C99 rescue extractor or package a BOT recovery bundle:

```sh
make -C rescue
rescue/build_bundle.sh output/bot.tar
```

See [build system notes](docs/implementation/build-system.md) and
[recovery bundle notes](docs/implementation/recovery-bundle.md) for details.

## Documentation

- [Documentation index](docs/README.md): map of specification and
  implementation documents.
- [Specification](docs/spec/): frame header, slices and channels, validation,
  volume and spool layout, socket protocol, security, and Plan v1 metadata.
- [CLI reference](docs/implementation/cli-tooling.md): options, workflows,
  exit codes, and output formats.
- [LTO behavior notes](docs/implementation/lto-behavior-notes.md) and
  [LTO-5 regression report](docs/implementation/lto5-hardware-regression-2026-12-27.md):
  physical tape drive behavior and hardware tests.
- [mt-pax architecture](docs/implementation/mt-pax-architecture.md): thread
  roles, queues, and memory bounds of the Rust PAX pipeline.

## License

GNU General Public License v3.0 or later. See [LICENSE](LICENSE). Third-party
components retain their own licenses.

## Credits

- [BLAKE3](https://github.com/BLAKE3-team/BLAKE3) for frame hashing (pure Rust
  crate in the workspace and C sources in `3rdparty/BLAKE3` for
  `rescue/neotape_rescue.c`).
- OpenBSD `signify` key and signature format, implemented in Rust via
  `ed25519-dalek` and `bcrypt-pbkdf`.
