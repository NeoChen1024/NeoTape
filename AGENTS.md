# NeoTape — Agent guide

NeoTape is a pure-Rust, LTO-oriented multi-volume backup container with a
standalone C99 disaster-recovery extractor under `rescue/`.

## Sources of truth

- [Documentation index](docs/README.md): routes format/protocol questions to
  `docs/spec/` and implementation questions to `docs/implementation/`.
- [Build system notes](docs/implementation/build-system.md): workspace crate
  layout, Cargo commands, and C99 rescue bundle builds.
- [CLI reference](docs/implementation/cli-tooling.md): options, exit codes, and
  operator workflows; executable `--help` lists the implemented options.
- [Pax architecture](docs/implementation/mt-pax-architecture.md): pipeline
  thread ownership and memory bounds.
- [Path handling](docs/implementation/path-pitfalls.md): opaque pathname
  preservation.
- [Streaming boundaries](docs/implementation/streaming-boundaries.md): media,
  writer session, and positioning boundaries.

Keep this guide about engineering workflow. Update the owning document when a
rule changes; link to it instead of duplicating specs, CLI tables, defaults,
thread diagrams, or lifecycle descriptions here. Historical notes are not specs.

## Build and verification

```sh
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
make -C rescue && make -C rescue clean
python3 tests/vectors/gen_vectors.py --check
```

Release binaries live under `target/release/`. Use `cargo build --release
--workspace` before streaming to physical tape drives.

## Workspace layout and conventions

- `crates/neotape-core/`: safe Rust (`unsafe_code = "deny"`), zero OS/socket/
  tape dependencies. Owns `format`, `signature`, `validate`, `protocol`,
  `plan`, `resume`, `summary`, and `common`.
- `crates/neotape-media/`: Linux `st` `ioctl`/`SG_IO` wrappers, read-only SCSI
  drive status queries (`scsi`), `MediaDevice`, `LinuxTapeDevice`,
  `SpoolReader`/`SpoolWriter`, `NullDevice`, and TCP/UDS sockets. Isolate
  `unsafe` FFI calls here with `#[expect(unsafe_code)]` and a `// SAFETY:`
  comment.
- `crates/neotape-pax/`: pure-Rust POSIX PAX encoder (`pax_codec`), push-based
  decoder (`pax_decode`), safe `O_NOFOLLOW` extractor (`extract`,
  `extract_sys`), opaque `OsStr` path rules (`source_spec`), filesystem scanner
  (`walker`), parallel slice packer (`planner`), and 5-role pipeline (`pipeline`).
- `crates/neotape-session/`: `FrameBuilder`, `VolumeServer`, `writer`,
  `extractor`, `CatalogReader`, and stderr `progress`.
- `crates/neotape-cli/`: 11 binaries parsed with `clap` (`OsString` for paths,
  unified exit codes `0`/`1`/`2`/`3`/`4`/`7`).
- `rescue/`: standalone C99 `neotape_rescue.c` using `3rdparty/BLAKE3/c/`
  C sources (runtime-dispatched SIMD intrinsics + POSIX `pthreads` by default,
  with `PORTABLE=1 THREADS=0` scalar fallback). Keep it free of Cargo/Rust or
  non-POSIX dependencies.
- Comments explain intent, invariants, or non-obvious control flow, not the
  next statement.

## Dependencies

- Keep `rescue/` strictly free of external dependencies (pure C99, POSIX, and
  vendored `3rdparty/BLAKE3/c/`).
- In the Rust workspace, use mainstream, well-maintained crates for standard
  formats and utilities (such as `serde`/`serde_json` for JSON, `jiff` for UTC
  timestamps, `clap`, and cryptography) instead of hand-rolling replacements.
- Hand-write code only for NeoTape-specific formats and protocols, or where
  ecosystem crates cannot enforce NeoTape's exact semantics and safety
  boundaries (such as `neotape-pax` and Linux `st` `ioctl`/`SG_IO` wrappers).

## Code sharing

- Search existing crate APIs before adding parsers, codecs, I/O, progress, or
  test helpers.
- Share mechanisms with identical semantics; keep caller policy separate. Tape
  record I/O is not byte-stream I/O. Do not merge them because their syscall
  loops look similar.
- Put shared logic in its owning crate; keep `neotape-core::common` for small,
  domain-independent utilities rather than a catch-all.
- Migrate applicable callers when extracting shared logic; avoid parallel old
  and new implementations of the same rule.
- Header layout, parsing, and BLAKE3 hashing belong to
  `neotape_core::format`; do not add another Rust codec. Keep
  `rescue/neotape_rescue.c` independently verified against the golden vectors and
  Rust outputs.

## Tests

- Verify external contracts, data integrity, failure behavior, and resource
  bounds, not incidental internal structure or diagnostic formatting.
- Fixed on-media/wire values and byte offsets are compatibility contracts:
  retain independent checks (`tests/vectors/gen_vectors.py`, `b3sum`, C99
  `neotape_rescue`, `bsdtar`, and GNU `tar`), not only encoder/decoder round
  trips.
- Expected results must not come solely from the implementation under test.
- A regression test must trigger the condition it claims to cover and identify
  the failure it detects.
- Concurrent tests need deadlines and cleanup (`ChildGuard` or bounded joins).
  Do not rely on unbounded waits; use process isolation when a failure could
  deadlock.
- Do not claim spool or mock-device tests verify physical tape semantics.
