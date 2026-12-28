# Appendix: CLI Reference

Status: non-normative implementation reference (v1 Rust CLI design).

This appendix documents the 11 NeoTape command-line tools, their shared flag
conventions, media and socket options, exit codes, and resume workflow.

## Shared Conventions

### Short and Long Options

Short flags are reserved for high-frequency options with one consistent meaning
across all NeoTape tools:

| Short | Long | Meaning | Tools |
| --- | --- | --- | --- |
| `-h` | `--help` | Print help text and exit 0. | All 11 |
| `-V` | `--version` | Print version and exit 0. | All 11 |
| `-v` | `--verbose` | Enable extra detail (stderr on `plan`, `mt-pax`, `archiver`, `extractor`, `dump`, and `scan -vv`; stdout listing on `scan -v`). | `plan`, `mt-pax`, `archiver`, `extractor`, `scan`, `dump` |
| `-l` | `--listen` | Server socket address (`tcp://host:port` or `unix:///path`). | `archiver`, `raw-store`, `extractor` |
| `-c` | `--connect` | Client socket address (`tcp://host:port` or `unix:///path`). | `write`, `read` |
| `-i` | `--input` | Input regular file or `-` for stdin. | `raw-store` |
| `-o` | `--output` | Output regular file or `-` for stdout. | `plan`, `extractor`, `catalog` |
| `-f` | `--file` | Output pax file or `-` for stdout (`tar` convention). | `mt-pax` |
| `-C` | `--directory` | Change working directory before reading sources. | `plan`, `mt-pax`, `archiver` |
| `-x` | `--one-file-system` | Stay on the source filesystem during traversal. | `plan`, `mt-pax`, `archiver` |
| `-j` | `--io-threads` | Number of parallel I/O worker threads. | `plan`, `mt-pax`, `archiver` |
| `-p` | `--plan` | Plan v1 file path. | `mt-pax`, `archiver`, `catalog` |
| `-n` | `--archive-name` | UTF-8 archive label (at most 63 bytes). | `plan`, `archiver`, `raw-store` |
| `-b` | `--block-size` | NeoTape record size (`4K` through `8M`). | `archiver`, `raw-store` |
| `-k` | `--sign-key` / `--verify-key` | Signify `.sec` key on producers or `.pub` key on consumers. | `archiver`, `raw-store`, `write`, `extractor`, `inspect`, `catalog` |
| `-B` | `--output-buffer-size` | Output buffer capacity. | `mt-pax`, `archiver`, `write` |

All media selectors (`--tape`, `--spool`, `--null`), destructive modes,
security flags, `--progress <auto|always|never>`, `--completions <bash|zsh|fish>`,
and advanced options are long-only. `--debug` enables internal protocol and
validation diagnostics separately from `-v, --verbose`.

Every tool accepts `--completions <bash|zsh|fish>` to print a shell completion
script to stdout and exit `0` without requiring other options.

### Media and Socket Options

Media tools select their medium with typed flags instead of string prefixes so
shell path completion works directly:

- `--tape <DEV>`: Linux `st` tape device (such as `/dev/nst0`).
- `--spool <DIR>`: Spool directory holding numbered `NT<file-num>.NTS` files.
- `--null`: Discard frames after validation (`neotape-write` only).

Multi-volume tools (`neotape-catalog` and `neotape-scan` with `--resume-output`
or `--summary-output`) accept repeatable `--tape` and `--spool` flags and read
them in exact command-line order.

Socket endpoints use URI syntax:

- `tcp://host:port`
- `unix:///path/to/socket`

Tools that read `--tape` (`neotape-read`, `neotape-inspect`, `neotape-scan`,
`neotape-dump`, `neotape-catalog`) start at the current tape position. They do
not rewind before reading, and only `neotape-read --eject` rewinds and ejects
after reading. Position the tape first, for example with
`mt -f /dev/nst0 rewind`.

Opening a `--tape` device first requests variable block mode (`MTSETBLK 0`), so
each NeoTape record is one physical tape block. If a drive refuses variable
block mode, the tool warns and keeps the drive's current mode; it then works
only when that fixed block size equals every record size used.

### Value Parsing and Exit Codes

- Byte-size arguments accept case-insensitive binary `K`, `M`, `G`, and `T`
  suffixes (for example `4M` or `16G`); an unsuffixed value is bytes. Byte
  sizes must be positive and within each option's range.
- Unsigned numeric arguments use decimal digits without signs or whitespace.
- `--created-utc <EPOCH|YYYY-MM-DDTHH:MM:SSZ|none>` sets the UTC creation
  timestamp (`none` encodes `-2^63`, rendered as `unspecified`). Human-readable
  timestamps always use locale-independent UTC ISO-8601 `%FT%TZ`.
- `--uid-salt <STR>` sets deterministic salt bytes for `archive_uid`
  derivation. A value beginning with `hex:` is decoded as hexadecimal raw
  bytes; any other value uses its raw UTF-8 bytes. `--uid-salt` and
  `--archive-uid <HEX64>` are mutually exclusive.
- Exit codes:
  - `0`: success.
  - `1`: runtime or validation error.
  - `2`: invalid CLI usage.
  - `3`: (`neotape-write` only) volume capacity reached; another volume is
    required.
  - `4`: (`neotape-write` and `neotape-read` with `--eject`) volume completed,
    but eject failed.
  - `7`: (`neotape-write` with `--eject`) volume capacity reached, but eject
    failed (`3 | 4`).

Bit `4` marks an eject failure on a valid volume result. Scripts must compare
exact exit codes, not `rc & 3`. For example, `SIGTERM` exits with `143`, whose
low two bits also equal `3`.

## TCP Archive Pipeline

`neotape-archiver` (long-running server) and `neotape-write` (short-lived
per-volume client) transfer a NeoTape stream over a TCP or Unix-domain socket:

```sh
# Start the archiver server:
neotape-archiver --listen tcp://0.0.0.0:9000 -C /data photos docs

# Write one volume to tape with a BOT recovery bundle:
neotape-write --connect tcp://tapehost:9000 --tape /dev/nst0 --erase \
  --recovery-bundle output/bot.tar

# Write to a spool directory:
neotape-write --connect tcp://tapehost:9000 --spool ./out

# Validate the stream without retaining frame data:
neotape-write --connect tcp://tapehost:9000 --null --max-volume-bytes 1T
```

### `neotape-archiver` Options

- `-l, --listen <tcp://|unix://>` (required): socket to bind.
- `-b, --block-size <SIZE>`: record size from `4K` to `8M` (default `4M`).
- `-n, --archive-name <NAME>`: UTF-8 archive label (max 63 bytes).
- `--created-utc <EPOCH|ISO8601|none>`: creation timestamp (default current UTC
  time in unplanned mode; copied from the plan in `--plan` mode).
- `--archive-uid <HEX64>` | `--uid-salt <STR>`: explicit 32-byte `archive_uid`
  or deterministic derivation salt (default: 32 random CSPRNG bytes).
- `-p, --plan <FILE>`: read entries from a Plan v1 file instead of walking
  positional `<PATH>` arguments.
- `--catalog <leading|none>`: control whether `--plan` writes the Plan v1
  stream as a leading `ch_catalog` tape file ahead of slice 1 (default
  `leading`; requires `--plan`).
- `--resume-file <FILE>`: create or continue a resume log (requires `--plan`).
- `--summary-output <FILE>`: write a `neotape-summary/1` JSON report atomically
  after `archive_end` commits (rejects `-`).
- `--strict`: abort on any source open, read, size, or BLAKE3 mismatch
  (requires `--plan`).
- `-C, --directory <DIR>`, `-x, --one-file-system`, `-j, --io-threads <N>`.
- `-S, --sparse`: encode regular files with filesystem holes (`SEEK_DATA` /
  `SEEK_HOLE`) in POSIX PAX `GNU.sparse` 1.0 format.
- `--zero-as-sparse`: scan regular-file data for inline zero runs (implies
  `--sparse`). This reads each qualifying file twice, which can pause tape
  streaming on multi-terabyte files on slow disks.
- `--sparse-min-hole <SIZE>`: minimum hole size for `--sparse` and
  `--zero-as-sparse` (default `64K`, minimum `4K`).
- `-B, --output-buffer-size <SIZE>`, `--buffer-waterline <PCT>` (`0..=100`),
  `--metadata-buffer-size <SIZE>` (default `256M`).
- `--replay-window <N>`: retained unacknowledged frames (`1..=1024`, default
  `256`).
- `-k, --sign-key <FILE.sec>`, `--sign-passphrase-file <FILE>`.
- `-v, --verbose` (repeatable), `--debug`.
- `[PATH]...`: source paths (required when `--plan` is omitted).

### `neotape-write` Options

- `-c, --connect <tcp://|unix://>` (required): archiver or raw-store socket.
- `--tape <DEV>` | `--spool <DIR>` | `--null` (exactly one required).
- `--erase` | `--append` | `--resume` (mutually exclusive; default refuses to
  overwrite non-empty media).
- `--eject`: rewind and eject the tape cartridge (`MTOFFL`) after a completed
  or full volume (`--tape` only; sets exit bit `4` if eject fails).
- `--skip-position-check`: bypass the media position check (requires
  `--resume`).
- `--recovery-bundle <FILE.tar>`: write a BOT tar bundle before the first
  NeoTape frame (not valid with `--append`, `--resume`, or `--null`).
- `--recovery-bundle-block-size <SIZE>`: physical record size for tape recovery
  bundles (`4K` through `8M`, multiple of `1K`, default `256K`; `--tape` only).
- `-B, --output-buffer-size <SIZE>` (default `256M`, minimum `8M`).
- `--max-volume-bytes <SIZE>`: software capacity limit per volume (recovery
  bundle padding counts toward this limit).
- `-k, --verify-key <FILE.pub>` (repeatable): authenticate the server via
  104-byte challenge-response before touching media, pin the connection to the
  authenticated `archive_uid`, and require valid signatures on every frame.
- `--debug`.

On `--tape`, `neotape-write` runs a read-only SCSI `SG_IO` query before
writing to log the drive's current hardware compression and encryption state.
The query does not modify drive settings and never fails the write if
unavailable (Linux `st` devices require `CAP_SYS_RAWIO` for `SG_IO`). If
hardware encryption is active and `--recovery-bundle` is set, `neotape-write`
notes that the BOT bundle will also be encrypted on tape.

On `--tape`, `--recovery-bundle` writes the tar using its own record size, pads
the final record, writes a filemark, and then writes NeoTape records at the
archive's block size. On `--spool`, the writer copies the tar to
`RECOVERY.TAR` outside the numbered `NT<file-num>.NTS` stream.

When physical EOT, `--max-volume-bytes`, or spool `ENOSPC` stops a volume,
`neotape-write` does not acknowledge the incomplete record. It exits with status
`3`, or `7` if `--eject` fails.

## Resuming an Interrupted Archive

A plan-driven archive can continue from the start of any 1-based content slice
(`1`, `2`, and so on). Because the leading `ch_catalog` stream occupies its own
tape file before slice 1, even slice 1 can resume cleanly without rewriting the
catalog.

```sh
# First run creates home.resume:
neotape-archiver --listen unix:///tmp/neotape.sock \
  --plan home.plan --resume-file home.resume

# After interruption, position after the filemark ending the previous tape file
# (the catalog tape file for slice 1, or slice S-1 for slice S > 1):
neotape-archiver --listen unix:///tmp/neotape.sock \
  --plan home.plan --resume-file home.resume
neotape-write --connect unix:///tmp/neotape.sock --tape /dev/nst0 --resume
```

An existing resume file continues from its last `/slice/` record, reusing
`archive_uid`, `volume_seq_num`, `global_frame_seq_num`, `content_bytes`, and
the `archive_digest` chain state. A file with no `/slice/` record restarts from
global frame 1 under the same `archive_uid`. Once `/archive_end/` is recorded,
the archiver refuses to reuse that resume file.

If `--archive-name`, `--created-utc`, `--block-size`, `--archive-uid`, or
`--sign-key` is supplied on a resumed run, it must match the resume file. The
plan's BLAKE3 hash must also match.

### Position Check

`neotape-write --resume` checks the medium before writing unless
`--skip-position-check` is given.

On `--spool`, remove any partial or interrupted slice files first; the writer
checks the last record of the highest-numbered `.NTS` file (or accepts an empty
spool as start of volume).

On `--tape`, the tape must sit at the start of a tape file and the drive must
report the tape file number. The writer inspects the needed records and returns
to the start of that tape file. If it cannot confirm the returned position, it
aborts.

For a resumed frame with `global_frame_seq_num > 1`, the check accepts:

| Position | Condition |
| --- | --- |
| After a tape file of this archive | The last record of that tape file has the same `archive_uid`, sets `END = 1`, has `global_frame_seq_num` equal to `first_resumed_global_seq - 1`, and is `ch_catalog` (when resuming slice 1) or `ch_content` of `slice - 1` (when resuming slice `S > 1`). |
| Start of a volume | The volume number is 2 or more, and the medium is blank or starts with the interrupted copy of the first resumed frame. |

For `global_frame_seq_num = 1` (restarting from the start of the archive), the
check requires EOD at the current tape position so later archives on the same
cartridge are never silently overwritten. It accepts EOD at BOT, or EOD after a
complete archive with another `archive_uid`, or EOD after a non-NeoTape tape
file.

If the archiver sends a slice boundary (`tape_eof`) before the first frame,
`neotape-write --resume` discards it because the tape is already positioned at
a tape-file boundary.

### Resume File Format

Resume files use NUL+LF record framing (`\0\n`), identical to Plan v1:

| Record | Meaning |
| --- | --- |
| `/neotape-resume/1` | Format version header; always first. |
| `/header/archive_uid/<64-hex>` | Archive UID to reuse. |
| `/header/base_archive_uid/<64-hex>` | Optional parent archive UID (omitted when all zero). |
| `/header/payload_kind/<raw\|pax>` | Archive payload kind. |
| `/header/block_size_kib/<4..=8192>` | Record size in KiB. |
| `/header/created_utc/<int64>` | Optional creation time in UTC seconds (omitted when `-2^63`). |
| `/header/sign_key_id/<16-hex>` | Optional 8-byte signing key ID (omitted when unsigned). |
| `/header/plan_blake3/<64-hex>` | Optional 32-byte BLAKE3 digest of the plan file (omitted when unknown). |
| `/header/archive_name/<utf8>` | Optional archive name (omitted when empty). |
| `/slice/<slice>/<global_seq>/<volume>/<content_bytes>/<chain_blake3>` | 1-based content `<slice>` starts at 1-based `<global_seq>` on `<volume>` after `<content_bytes>` content bytes and digest chain `<chain_blake3>`. |
| `/archive_end/<global_seq>` | Acknowledged `archive_end` frame sequence number (1-based). Always last. |

Records are append-only. A `/slice/` record is appended and synced when the
first frame of that slice is acknowledged. A later `/slice/` record for slice
`S` supersedes earlier records for `>= S`. An unterminated trailing record
after a crash is ignored.

`neotape-scan --resume-output <FILE>` rebuilds a resume file from media volumes
passed in order starting at `global_frame_seq_num = 1`. It leaves `plan_blake3`
absent.

## Raw Byte-Stream Store (`neotape-raw-store`)

Reads one uninterpreted byte stream from stdin (`-`) or `-i, --input <FILE>`
and serves `payload_raw` frames (`slice_seq_num = 1`, no catalog) to
`neotape-write`:

```sh
neotape-raw-store --listen tcp://0.0.0.0:9000 \
  --archive-name disk-image --input image.raw

zfs send -i @snap1 @snap2 | \
  neotape-raw-store --listen unix:///tmp/raw-store.sock \
    --archive-name pool-inc --base-archive-uid <64-hex-parent-uid>
```

Options:
- `-l, --listen <tcp://|unix://>` (required).
- `-i, --input <FILE|->` (default `-`).
- `-b, --block-size <SIZE>` (default `4M`), `-n, --archive-name <NAME>`
  (default `raw`), `--created-utc <EPOCH|ISO8601|none>`.
- `--archive-uid <HEX64>` | `--uid-salt <STR>`.
- `--base-archive-uid <HEX64>`: optional parent `archive_uid` (default all-zero
  standalone).
- `--summary-output <FILE>`: write a `neotape-summary/1` JSON report atomically
  after `archive_end` commits (rejects `-`).
- `--replay-window <N>` (`1..=1024`, default `256`).
- `-k, --sign-key <FILE.sec>`, `--sign-passphrase-file <FILE>`, `--debug`.

## Standalone PAX Tool (`mt-pax`)

```sh
mt-pax -f output.pax -j 4 --buffer-waterline 50 ./source
mt-pax --plan home.plan --slice-output-prefix ./slices/home -j 4
mt-pax --extract -f output.pax -C /restore
```

`mt-pax` creates NeoTape-profile POSIX PAX archives by default. Pass `--extract`
to unpack a PAX archive directly into `-C <DIR>` (default `.`) using the native
`O_NOFOLLOW` extractor.

Create options:
- `-f, --file <FILE|->`: output pax file (or `-` for stdout). Mutually
  exclusive with `--slice-output-prefix`.
- `-p, --plan <FILE>` and `--slice-output-prefix <PREFIX>`: plan-driven
  per-slice output (`<PREFIX>.<slice>.pax`, 1-based slice numbers).
- `--strict` (requires `--plan`).
- `-C, --directory <DIR>`, `-x, --one-file-system`, `-j, --io-threads <N>`.
- `-S, --sparse`: encode regular files with filesystem holes (`SEEK_DATA` /
  `SEEK_HOLE`) in POSIX PAX `GNU.sparse` 1.0 format.
- `--zero-as-sparse`: scan regular-file data for inline zero runs (implies
  `--sparse`). This reads each qualifying file twice, which can pause tape
  streaming on multi-terabyte files on slow disks.
- `--sparse-min-hole <SIZE>`: minimum hole size for `--sparse` and
  `--zero-as-sparse` (default `64K`, minimum `4K`).
- `-B, --output-buffer-size <SIZE>`, `--buffer-waterline <PCT>` (`0..=100`),
  `--metadata-buffer-size <SIZE>` (default `256M`).
- `-v, --verbose` (repeatable).
- `[PATH]...`: source paths (required when `--plan` is omitted).

Extract options (`--extract`):
- `-f, --file <FILE|->`: input pax archive or `-` for stdin (default `-`).
- `-C, --directory <DIR>`: target directory (default `.`).
- `-v, --verbose` (repeatable: `-v` paths, `-vv` kind/mode/size/path).
- Shared extraction policy flags listed under `neotape-extractor`.

## Planner (`neotape-plan`)

```sh
neotape-plan -C /data -n home-2026 -o home.plan photos docs
```

Writes a Plan v1 stream ([09-plan-metadata.md](../spec/09-plan-metadata.md))
with 1-based `<slice>` and `<file_num>` ordinals, freezing standard POSIX
permissions, `mtime`, ownership, device numbers, symlinks, and intra-slice
hardlink targets (skipping Unix sockets with a warning).

Options:
- `-o, --output <FILE|->` (default `-`).
- `-n, --archive-name <NAME>`: optional `/archive_name/` header record.
- `--created-utc <EPOCH|ISO8601|none>`: `/created_utc/` header record (default
  current UTC time; `none` omits `/created_utc/`).
- `-C, --directory <DIR>` (at most once; emits `/chdir/`).
- `--slice-size <SIZE>` (default `64G`).
- `--metadata-buffer-size <SIZE>` (default `256M`).
- `--hash`: compute and record full-file BLAKE3 digests for regular files.
- `-x, --one-file-system`, `-j, --io-threads <N>`, `-v, --verbose` (repeatable:
  `-v` per-slice summary, `-vv` per-entry details).
- `<PATH>...` (required).

## Catalog Preview (`neotape-catalog`)

```sh
# Extract raw Plan v1 catalog bytes from tape:
neotape-catalog --tape /dev/nst0 > home.plan

# Read a multi-volume catalog in order:
neotape-catalog --spool ./vol1 --spool ./vol2 > home.plan

# Format entries or per-slice totals:
neotape-catalog --spool ./in --format list
neotape-catalog --plan home.plan --format summary
```

Reads the leading `ch_catalog` tape file from media (stopping at `END = 1`) or
reads a local Plan v1 file. Fails if the archive has no leading catalog or any
catalog frame fails validation. Emits a prominent stderr warning if the archive
carries a non-zero `base_archive_uid`.

Options:
- `--tape <DEV>` / `--spool <DIR>` (repeatable in volume order) |
  `-p, --plan <FILE>` (exactly one source mode required).
- `--format <raw|list|summary>` (default `raw`).
- `--bytes`: show exact decimal byte counts instead of human-readable sizes in
  `list` and `summary` formats.
- `-o, --output <FILE|->` (default `-`).
- `--metadata-buffer-size <SIZE>` (default `256M`).
- `-k, --verify-key <FILE.pub>` (repeatable), `--require-signed` (media only).

## Extractor and Reader (`neotape-extractor`, `neotape-read`)

```sh
# Start the extractor server (stream to file/stdout, or extract payload_pax directly):
neotape-extractor --listen tcp://0.0.0.0:9000 -o restore.pax \
  --catalog-output restored.plan
neotape-extractor --listen tcp://0.0.0.0:9000 --extract-dir /restore \
  --require-empty

# Feed one volume from tape or spool:
neotape-read --tape /dev/nst0 --connect tcp://tapehost:9000
neotape-read --spool ./in --connect unix:///tmp/extractor.sock
```

### `neotape-extractor` Options

- `-l, --listen <tcp://|unix://>` (required).
- `-o, --output <FILE|->` (default `-`, writes verified `ch_content` bytes;
  mutually exclusive with `--extract-dir`).
- `--extract-dir <DIR>`: extract verified `payload_pax` entries directly into
  `<DIR>` via `openat` + `O_NOFOLLOW` containment (rejects `payload_raw`).
- `--catalog-output <FILE>`: write leading `ch_catalog` payload bytes to a
  file (omitting damaged frames with a warning under the Advisory Catalog
  Exception; incompatible with `--slices`).
- `--slices <SPEC>`: restore only the specified 1-based slice numbers or ranges
  (for example `3`, `2,5-7`, or `1,4-6`; incompatible with `--catalog-output`).
- `--archive-uid <HEX64>`: restore only the archive matching this 32-byte UID
  (useful on multi-archive media).
- `-k, --verify-key <FILE.pub>` (repeatable), `--require-signed`.
- `--salvage`: skip invalid records and relax sequence checks (output is
  reported as not fully verified). If `archive_end` is missing or damaged, send
  `SIGINT` or `SIGTERM` to flush recovered bytes and stop (a second signal
  terminates immediately). `--salvage` exits with status `1` if zero valid
  NeoTape frames are recovered without reaching `archive_end`.
- `-v, --verbose` (repeatable; `--extract-dir` diagnostics), `--debug`.

Extraction policy flags (`neotape-extractor --extract-dir` and `mt-pax --extract`):

By default, the extractor restores `01777` mode bits and strips `setuid` and
`setgid` bits. If ownership restoration fails with `--preserve-special-bits`,
the extractor strips `setuid` and `setgid` bits and logs a warning. The
extractor overwrites existing entries without following symlinks. It allows
symlink targets, skips `c` and `b` device nodes with a warning, and restores
ownership only when running as root.

In `--salvage --extract-dir` mode, intra-slice frame gaps inside a file leave
a sparse zero-filled hole and preserve remaining bytes. If a gap crosses a
header or slice boundary, the extractor sparse-extends any interrupted file,
logs its name, and resyncs on 512-byte blocks. If a `GNU.sparse` 1.0 file
loses its sparse map during salvage, the extractor logs its name and skips that
file. If a `GNU.sparse` 1.0 file loses its PAX `'x'` header, salvage logs a
warning and extracts the raw placeholder entry. If a nested tar file loses its
own header, 512-byte resync can extract inner entries and overwrite matching
paths.

Extraction stops immediately on storage faults (`ENOSPC`, `EDQUOT`, `EIO`,
`EROFS`). Outside `--salvage`, extraction also stops on PAX decode errors,
unsafe paths, and `--reject-unsafe-symlinks` violations. On other per-entry OS
errors (such as `EACCES`, `EINVAL`, `EPERM`, or `EXDEV`), the extractor logs
the error and continues. If any per-entry error occurs, the extractor exits
with status `1` after finalizing directories.

- `--reject-unsafe-symlinks`: reject symlinks (and hardlinks to symlinks) whose
  target is absolute, contains `..` after a name, or escapes the root.
- `--numeric-owner`: use numeric `uid`/`gid` instead of `uname`/`gname` lookups.
- `--no-same-owner` / `--same-owner`: disable or force ownership restoration.
- `--preserve-special-bits`: restore `setuid` and `setgid` mode bits (`07777`).
- `--allow-devices`: create `c`/`b` device nodes via `mknodat`.
- `--keep-old-files`: skip entries whose destination path exists or has a
  parent blocked by a non-directory or symlink. Hardlinks with a free
  destination and unreachable link target still report an entry error and exit
  with status `1`.
- `-S, --sparse`: punch sparse holes for zero-filled runs when extracting dense
  regular files (`GNU.sparse` 1.0 entries always extract sparsely).
- `--require-empty`: fail immediately if the target directory is not empty.

If a wrong volume connects before the connection mutates validator state,
`neotape-extractor` rejects only that reader connection and keeps listening. This
recovery applies after a prior volume, or on volume 1 in `--slices` mode.

When `--slices` or `--archive-uid` is set, `neotape-extractor` sends a
`select_slices` (`0x08`) request to `neotape-read` on each volume connection.
`neotape-read` skips BOT files, foreign archives, `ch_catalog`, and unselected
slices with forward tape-file jumps (`MTFSF` or spool index skips). While
searching for an explicit `--archive-uid`, `neotape-read` skips corrupt foreign
tape files with a warning. Partial restore verifies per-frame hashes,
signatures, constant identity fields, and intra-slice frame order, but skips
whole-archive `archive_digest` validation. For `payload_pax` partial restores,
`neotape-extractor` appends a 1024-byte zero end-of-archive marker so isolated
slices unpack cleanly in native and external `tar` tools. `--salvage --slices
<SPEC>` recovers damaged selected slices while skipping unselected slices.

### `neotape-read` Options

- `--tape <DEV>` | `--spool <DIR>` (exactly one required).
- `-c, --connect <tcp://|unix://>` (required).
- `--eject`: rewind and eject the tape cartridge (`MTOFFL`) after reading the
  volume (`--tape` only; exits with status `4` if eject fails).
- `--debug`.

`neotape-read` follows `select_slices` requests sent by `neotape-extractor`
automatically and needs no separate slice or archive-UID flags.

## Inspect (`neotape-inspect`)

```sh
neotape-inspect --spool ./out
neotape-inspect --tape /dev/nst0 -k trusted.pub --require-signed
neotape-inspect --spool ./out --no-summary
neotape-inspect --spool ./out --json
```

Reads every record from the current medium position and enforces the full
conformance rules from [04-validation.md](../spec/04-validation.md). By
default, `neotape-inspect` prints the archive summary with human-readable sizes
and allows inline stderr progress on a terminal. Pass `--no-summary` to print
the per-frame table. Skips non-NeoTape prefix records (such as a BOT recovery
bundle) without reporting an error. Advisory warnings appear on stderr, in the
summary, and in the JSON `warnings` array without failing compliance. Examples
include intra-volume `volume_seq_num` changes, non-zero `base_archive_uid`, and
unauthenticated unsigned frames.

Options:
- `--tape <DEV>` | `--spool <DIR>` (exactly one required).
- `-k, --verify-key <FILE.pub>` (repeatable), `--require-signed`.
- `--no-summary`: print the per-frame table (or include `frames` in `--json`).
- `--bytes`: display exact raw byte counts instead of human-readable sizes.
- `--json`: emit machine-readable JSON output.
- `--debug`.

## Scan (`neotape-scan`)

```sh
neotape-scan --spool ./out
neotape-scan --tape /dev/nst0 -v
neotape-scan --spool ./vol1 --spool ./vol2 --resume-output rebuilt.resume
neotape-scan --spool ./vol1 --spool ./vol2 --summary-output archive.summary.json
```

Reads only the first NeoTape frame of each tape file, deduplicates archives by
`archive_uid`, and prints each discovered archive identity. With `-v`, also
prints every tape file's first frame. With `--resume-output` or
`--summary-output`, scans all records from global frame 1 across ordered
volumes; `-vv` also prints every validated frame.

Options:
- `--tape <DEV>` / `--spool <DIR>` (at least one required; multiple volumes
  require `--resume-output` or `--summary-output`).
- `--resume-output <FILE>` (rejects `-`).
- `--summary-output <FILE>`: write a `neotape-summary/1` JSON report for a
  single complete archive (rejects `-`).
- `-v, --verbose` (repeatable: `-v` per-tapefile, `-vv` per-frame in full-scan
  mode).

## Off-Media Summary Report (`neotape-summary/1`)

`neotape-archiver`, `neotape-raw-store`, and `neotape-scan` write an off-media
JSON summary report when `--summary-output <FILE>` is passed. The tool publishes
the report atomically after `archive_end` commits (or is validated on media).
Top-level fields are `format` (`neotape-summary/1`), `source`,
`partial_history`, `archive`, `volumes`, `catalog`, `slices`, and `archive_end`.

Each entry in `slices` maps one 1-based `slice_seq` to its `start_volume_seq`,
`end_volume_seq`, `start_archive_file_offset`, `start_media_file_num`,
`start_global_seq`, `end_global_seq`, logical `frames`, and `payload_bytes`.
`neotape-scan` populates exact physical `start_media_file_num` values from the
scanned volumes, while producers leave `start_media_file_num` as `null`. If a resumed `neotape-archiver` writes a summary report, it sets
`partial_history: true`. It reconstructs pre-resume slices from the resume file
and leaves unknown pre-resume offsets as `null`. If lost ACKs trigger replays,
producer reports count acknowledged frames per volume while `neotape-scan`
counts every physical frame on media. Run `neotape-scan --summary-output`
across all volumes to obtain complete physical placement offsets.

## Raw Tape Dump (`neotape-dump`)

```sh
neotape-dump --tape /dev/nst0 --spool ./raw-dump -v
```

Copies every physical record from the tape's current position into numerically
ordered `NT<file-num>.NTS` spool files, preserving filemark boundaries without
parsing headers. The destination directory must be empty.

Options:
- `--tape <DEV>` (required).
- `--spool <DIR>` (required).
- `-v, --verbose` (repeatable: `-v` per completed file, `-vv` per physical
  record).

## Signing and Verification

NeoTape does not generate keypairs. Create one with OpenBSD `signify` or a
compatible implementation and pass the resulting `.sec` and `.pub` files:

| Tool | Option | Effect |
| --- | --- | --- |
| `neotape-archiver`, `neotape-raw-store` | `-k, --sign-key <FILE.sec>` | Sign every frame; `--sign-passphrase-file` unlocks an encrypted key. |
| `neotape-write` | `-k, --verify-key <FILE.pub>` | Authenticate server by 104-byte challenge-response (pinning `archive_uid`) before touching media, and verify every signed frame. |
| `neotape-extractor`, `neotape-inspect`, `neotape-catalog` | `-k, --verify-key <FILE.pub>` | Verify frame signatures. Without a key, signed frames are accepted as unverified. |
| same | `--require-signed` | Reject unsigned or untrusted frames. Requires at least one `--verify-key`. |

See [08-security.md](../spec/08-security.md) for the trust model.

## Output Conventions

| Stream | Content |
| --- | --- |
| stdout | Pure payload bytes (readers) or structured output (inspect/scan/catalog/plan). |
| stderr | Diagnostics, progress, warnings, `base_archive_uid` notices, and BLAKE3 output hashes. |
| `/dev/tty` | Interactive prompts when required. |

Every diagnostic line starts with the executable name. Default output reports
lifecycle events, warnings, errors, and one completion summary per process.
`mt-pax` and `neotape-archiver` always report `warnings=<N> skipped=<M>` in
their completion summary (non-zero when non-fatal source warnings occur, such
as missing planned files when `--strict` is not set). Connection-local protocol
details require `--debug`.

Frame counters use explicit names:

- `committed_frames`: unique frames acknowledged by the writer.
- `frame_transmissions`: all frame records sent, including retransmits.
- `forwarded_frames`: records sent by one reader invocation.
- `processed_frames`: records handled by the extractor, excluding suppressed
  replays.

All 11 tools accept `--progress <auto|always|never>` (default `auto`). In `auto`
mode, a tool updates one status line on stderr every second when stderr is a
terminal. If stdout writes conflicting output to the same terminal, `auto` mode
stays silent. If stderr is not a terminal, `auto` mode stays silent. With
`--progress=always`, a tool updates in place on a terminal or writes one line
per second otherwise. With `--progress=never`, a tool disables periodic status
lines.

In a multi-process pipeline on one terminal, pass `--progress=never` to tools
whose status line you want to hide. Every status line shows elapsed time
(`MM:SS` or `H:MM:SS`) and truncates to the terminal width on TTY stderr. When
the total size is known, the line also shows completion percentage and ETA.
Known totals apply to `--plan` runs, regular-file `-i`, `--spool` reads, and
`--max-volume-bytes`. For `--spool` reads, the percentage assumes one archive
per spool set:

```text
in  136M/s out  133M/s | 32.7G 04:12 | buf  82% | v4 s21 f33520 133/s
in  140M/s out  138M/s | 33.4G/75.0G (44.5%) 04:12 eta 05:14 | buf  94% | v1 s4/12 f34202 136/s
```

Paths in diagnostics and listings keep printable ASCII and valid UTF-8 as-is,
escaping `\`, control bytes, invalid UTF-8 bytes, and text-reordering Unicode
controls (bidirectional controls, zero-width characters, tag characters) as
`\xNN`. Archived and planned pathnames remain byte-opaque.
