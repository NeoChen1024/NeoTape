# Build System Notes

Status: implementation note. NeoTape builds as a pure-Rust Cargo workspace
under `crates/`, paired with a standalone C99 rescue extractor under `rescue/`.

## Dependencies

- Rust toolchain supporting Edition 2024 (`cargo`, `rustc`, `clippy`).
- Standard C99 compiler (`cc`), `make`, and `tar` for `rescue/` and BOT
  recovery bundle packaging.
- Submodule `3rdparty/BLAKE3` for the C99 BLAKE3 sources (portable + C SIMD
  intrinsics) bundled into `rescue/`.
- For integration tests and vector checks: `bsdtar`, GNU `tar`, `b3sum`,
  `mkfifo`, and Python 3.11+. OpenBSD `signify` (`signify-openbsd`) is needed
  only when regenerating or re-signing committed golden vectors.

## Workspace Crates

| Crate | Role | `unsafe` policy |
| --- | --- | --- |
| `neotape-core` | 512-byte header codec, single-pass BLAKE3, signify Ed25519, `FrameValidator`, wire protocol, Plan v1, `.resume`, and common utilities | `deny` (zero `unsafe`) |
| `neotape-media` | Linux `st` `ioctl` wrappers, `MediaDevice`, `LinuxTapeDevice`, `SpoolReader`, `SpoolWriter`, `NullDevice`, TCP/UDS sockets | Isolated FFI with `#[expect(unsafe_code)]` |
| `neotape-pax` | Pure-Rust POSIX PAX encoder (`pax_codec`), opaque path rules (`source_spec`), walker, parallel `planner`, and 5-role `pipeline` | Isolated POSIX `open`/`fcntl` with `#[expect(unsafe_code)]` |
| `neotape-session` | `FrameBuilder`, `VolumeServer`, `writer`, `extractor`, `CatalogReader`, and stderr `progress` | Isolated signal self-pipe with `#[expect(unsafe_code)]` |
| `neotape-cli` | All 11 public CLI binaries using `clap` | `deny` (zero `unsafe`) |

Cargo builds these 11 executables into `target/debug/` or `target/release/`:

- `mt-pax`
- `neotape-plan`
- `neotape-archiver`
- `neotape-raw-store`
- `neotape-write`
- `neotape-read`
- `neotape-extractor`
- `neotape-inspect`
- `neotape-scan`
- `neotape-catalog`
- `neotape-dump`

## Developer Workflow

Initialize the BLAKE3 submodule, run strict lints, and execute all workspace
tests:

```sh
git submodule update --init --recursive
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Verify committed golden vectors against the independent Python reference
generator:

```sh
python3 tests/vectors/gen_vectors.py --check
```

Build optimized binaries before physical tape streaming:

```sh
cargo build --release --workspace
```

Build the standalone C99 rescue binary or create a BOT recovery bundle:

```sh
make -C rescue
rescue/build_bundle.sh output/bot.tar
```

Hardware regression scripts under `tests/hardware/` are excluded from
`cargo test`. See [tests/hardware/README.md](../../tests/hardware/README.md)
before running them against a test tape.
