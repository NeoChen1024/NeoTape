//! Shared CLI argument helpers, signature loading, and exit-code handling for NeoTape binaries.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{ArgMatches, Args, CommandFactory, ValueEnum};
use clap_complete::Shell;
use neotape_core::common::{
    hex_decode_fixed, hex_decode_lower, hex_encode, parse_byte_size, parse_created_utc_arg,
};
use neotape_core::format::{
    ARCHIVE_UID_SIZE, ArchiveUid, ChannelType, MAX_BLOCK_SIZE, MIN_BLOCK_SIZE, PayloadKind,
    derive_archive_uid, derive_random_archive_uid, encode_archive_name, validate_archive_uid,
};
use neotape_core::protocol::SliceSelection;
use neotape_core::signature::{
    SignifySecretKey, TrustedKeyRing, load_signify_public_key, load_signify_secret_key,
    read_passphrase_file,
};
use neotape_core::summary::ArchiveSummary;
use neotape_core::validate::SignaturePolicy;
use neotape_media::spool::scan_spool_files;
use neotape_media::tape::{MediaError, MediaSource};
use neotape_pax::extract::{
    DevicePolicy, ExtractMode, ExtractOptions, OverwritePolicy, OwnerRestorePolicy,
    SparseExtractPolicy, SymlinkPolicy,
};
use neotape_pax::sparse::{
    DEFAULT_MIN_SPARSE_HOLE, MIN_CONFIGURABLE_SPARSE_HOLE, SparseDetectMode, SparseOptions,
};
use neotape_pax::pipeline::PaxProgressState;
use neotape_session::progress::{
    PeriodicProgress, ProgressMode, ProgressRenderMode, RateSampler, TransferCounters,
    buffer_percent, count_rate, fmt_seq_or_dash, format_total_and_timing, humanize_bytes,
    write_diagnostic, write_progress_rendered,
};

/// Shared exit status codes matching the NeoTape CLI contract.
pub const EXIT_OK: u8 = 0;
pub const EXIT_ERROR: u8 = 1;
pub const EXIT_USAGE: u8 = 2;
pub const EXIT_VOLUME_FULL: u8 = 3;
/// Flag bit combined with [`EXIT_OK`] (`4`) or [`EXIT_VOLUME_FULL`] (`7`) when the volume
/// succeeded cleanly but `--eject` failed.
pub const EXIT_EJECT_FAILED_BIT: u8 = 4;

/// Shared `--completions <bash|zsh|fish>` CLI flag enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliShell {
    Bash,
    Zsh,
    Fish,
}

impl From<CliShell> for Shell {
    fn from(value: CliShell) -> Self {
        match value {
            CliShell::Bash => Self::Bash,
            CliShell::Zsh => Self::Zsh,
            CliShell::Fish => Self::Fish,
        }
    }
}

/// Handle `--completions <bash|zsh|fish>` before `clap` enforces required arguments so
/// `neotape-write --completions zsh` works standalone without `--connect` or `--tape`.
///
/// Stops scanning at `--` and yields to `--help` / `-h` / `--version` / `-V` when present.
#[must_use]
pub fn handle_completions_if_requested<T: CommandFactory>(bin_name: &str) -> Option<ExitCode> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let mut shell_arg: Option<Option<String>> = None;
    let mut i = 0;
    while i < args.len() {
        let Some(s) = args[i].to_str() else {
            i += 1;
            continue;
        };
        if s == "--" {
            break;
        }
        if matches!(s, "-h" | "--help" | "-V" | "--version") {
            return None;
        }
        if s == "--completions" {
            let next = args.get(i + 1).and_then(|v| v.to_str()).map(str::to_owned);
            shell_arg = Some(next);
            i += 2;
            continue;
        }
        if let Some(val) = s.strip_prefix("--completions=") {
            shell_arg = Some(Some(val.to_owned()));
        }
        i += 1;
    }

    let requested = shell_arg?;
    let Some(raw) = requested else {
        write_diagnostic(&format!(
            "{bin_name}: --completions requires a value (bash, zsh, or fish)"
        ));
        return Some(ExitCode::from(EXIT_USAGE));
    };
    let Ok(parsed) = CliShell::from_str(&raw, true) else {
        write_diagnostic(&format!(
            "{bin_name}: invalid --completions value '{raw}' (expected bash, zsh, or fish)"
        ));
        return Some(ExitCode::from(EXIT_USAGE));
    };
    let shell = Shell::from(parsed);
    let mut cmd = T::command();
    let mut buf = Vec::new();
    clap_complete::generate(shell, &mut cmd, bin_name, &mut buf);
    let mut out = io::stdout().lock();
    if let Err(err) = out.write_all(&buf).and_then(|()| out.flush()) {
        write_diagnostic(&format!("{bin_name}: error: write completions failed: {err}"));
        return Some(ExitCode::from(EXIT_ERROR));
    }
    Some(ExitCode::from(EXIT_OK))
}

/// Format a [`MediaError`] with an actionable operator recovery hint for common OS error codes.
#[must_use]
pub fn format_media_error_with_hint(err: &MediaError, is_tape: bool) -> String {
    let base = err.to_string();
    let hint = match err.raw_os_error() {
        Some(libc::EROFS) => Some(if is_tape {
            "check the cartridge write-protect switch"
        } else {
            "check that the destination filesystem is writable"
        }),
        Some(libc::ENOMEDIUM) if is_tape => Some("load a cartridge into the drive and retry"),
        Some(libc::EBUSY) if is_tape => Some("check that no other process holds the tape device"),
        Some(libc::EACCES | libc::EPERM) => Some(if is_tape {
            "check device permissions or tape group membership"
        } else {
            "check directory and file permissions"
        }),
        _ => None,
    };
    match hint {
        Some(h) => format!("{base} (hint: {h})"),
        None => base,
    }
}

/// Apply optional `--eject` after a volume has already completed cleanly, preserving
/// completion diagnostics and setting [`EXIT_EJECT_FAILED_BIT`] (`4` or `7`) if eject fails.
#[must_use]
pub fn finalize_eject_after_completion(
    program: &str,
    target_label: &str,
    eject_result: Result<(), MediaError>,
    base_exit_code: u8,
) -> u8 {
    match eject_result {
        Ok(()) => {
            write_diagnostic(&format!("{program}: ejected {target_label}"));
            base_exit_code
        }
        Err(err) => {
            write_diagnostic(&format!(
                "{program}: error: volume completed cleanly, but eject failed: {}",
                format_media_error_with_hint(&err, true)
            ));
            base_exit_code | EXIT_EJECT_FAILED_BIT
        }
    }
}

/// Shared extraction safety and metadata policy flags for `neotape-extractor --extract-dir`
/// and `mt-pax --extract`.
#[derive(Debug, Clone, Args)]
#[expect(clippy::struct_excessive_bools)]
pub struct ExtractCliArgs {
    /// Reject symlinks whose target is absolute or escapes the extraction root.
    #[arg(long, help_heading = "Extraction Policy")]
    pub reject_unsafe_symlinks: bool,

    /// Use numeric `uid`/`gid` instead of `uname`/`gname` lookups when restoring ownership.
    #[arg(long, help_heading = "Extraction Policy")]
    pub numeric_owner: bool,

    /// Do not restore file ownership even when running as root.
    #[arg(long, conflicts_with = "same_owner", help_heading = "Extraction Policy")]
    pub no_same_owner: bool,

    /// Attempt to restore file ownership even when running as non-root.
    #[arg(long, conflicts_with = "no_same_owner", help_heading = "Extraction Policy")]
    pub same_owner: bool,

    /// Allow restoring `setuid`/`setgid` mode bits (stripped by default; sticky bit `1777` is preserved).
    #[arg(long, help_heading = "Extraction Policy")]
    pub preserve_special_bits: bool,

    /// Allow creating character and block device nodes (`c`/`b`; skipped with warning by default).
    #[arg(long, help_heading = "Extraction Policy")]
    pub allow_devices: bool,

    /// Skip entries whose destination path already exists instead of overwriting.
    #[arg(long, help_heading = "Extraction Policy")]
    pub keep_old_files: bool,

    /// Refuse to extract into a non-empty target directory.
    #[arg(long, help_heading = "Extraction Policy")]
    pub require_empty: bool,

    /// Enable sparse file handling (on create: encode filesystem holes in `GNU.sparse` 1.0;
    /// on extract: punch sparse holes for zero runs in dense files).
    #[arg(short = 'S', long, help_heading = "Extraction Policy")]
    pub sparse: bool,
}

impl ExtractCliArgs {
    /// Returns `true` if any extraction-only option (excluding `-S/--sparse`) was set.
    #[must_use]
    pub fn any_extract_only_set(&self) -> bool {
        self.reject_unsafe_symlinks
            || self.numeric_owner
            || self.no_same_owner
            || self.same_owner
            || self.preserve_special_bits
            || self.allow_devices
            || self.keep_old_files
            || self.require_empty
    }

    /// Returns `true` if any extraction policy option (including `-S/--sparse`) was set.
    #[must_use]
    pub fn any_set(&self) -> bool {
        self.any_extract_only_set() || self.sparse
    }

    /// Convert CLI flags into [`ExtractOptions`].
    #[must_use]
    pub fn into_options(&self, verbose: u8, log_label: &str) -> ExtractOptions {
        let owner_policy = if self.no_same_owner {
            OwnerRestorePolicy::Never
        } else if self.same_owner {
            OwnerRestorePolicy::Always
        } else {
            OwnerRestorePolicy::Auto
        };
        ExtractOptions {
            mode: ExtractMode::Normal,
            owner_policy,
            device_policy: if self.allow_devices {
                DevicePolicy::Allow
            } else {
                DevicePolicy::SkipWithWarning
            },
            symlink_policy: if self.reject_unsafe_symlinks {
                SymlinkPolicy::RejectUnsafe
            } else {
                SymlinkPolicy::AllowAll
            },
            overwrite_policy: if self.keep_old_files {
                OverwritePolicy::KeepOld
            } else {
                OverwritePolicy::Overwrite
            },
            numeric_owner: self.numeric_owner,
            preserve_special_bits: self.preserve_special_bits,
            require_empty: self.require_empty,
            sparse_extract: if self.sparse {
                SparseExtractPolicy::PunchZeroRuns
            } else {
                SparseExtractPolicy::SparseEntriesOnly
            },
            verbose,
            log_label: log_label.to_owned(),
            progress_bytes: None,
            progress_entries: None,
        }
    }
}

/// Parse `--sparse-min-hole <SIZE>` (`>= 4K`).
pub fn parse_sparse_min_hole(s: &str) -> Result<u64, String> {
    parse_size_arg(s, "sparse min hole", MIN_CONFIGURABLE_SPARSE_HOLE, u64::MAX)
}

/// Validate and construct [`SparseOptions`] from CLI create flags.
pub fn resolve_sparse_options(
    sparse: bool,
    zero_as_sparse: bool,
    min_hole: Option<u64>,
) -> Result<SparseOptions, CliError> {
    if min_hole.is_some() && !sparse && !zero_as_sparse {
        return Err(CliError::usage(
            "--sparse-min-hole requires --sparse or --zero-as-sparse",
        ));
    }
    let mode = if zero_as_sparse {
        SparseDetectMode::ZeroScan
    } else if sparse {
        SparseDetectMode::SeekHole
    } else {
        SparseDetectMode::Disabled
    };
    Ok(SparseOptions {
        mode,
        min_hole_size: min_hole.unwrap_or(DEFAULT_MIN_SPARSE_HOLE),
    })
}

/// Parse `--slices <SPEC>` into a canonical 1-based [`SliceSelection`].
pub fn parse_slices_arg(s: &str) -> Result<SliceSelection, String> {
    SliceSelection::parse_spec(s)
}

/// Validate `--summary-output <FILE>` (rejects `-` so structured summary JSON always writes atomically).
pub fn validate_summary_output_path(path: Option<&Path>) -> Result<(), CliError> {
    if path.is_some_and(|p| p.as_os_str() == "-") {
        return Err(CliError::usage(
            "--summary-output requires a file path, not '-'",
        ));
    }
    Ok(())
}

/// Validated summary output path whose destination directory was write-probed at startup
/// (removing the probe file immediately so SIGTERM/Ctrl-C leaves no stray temporary file).
#[derive(Debug)]
pub struct SummaryOutputHandle {
    path: PathBuf,
}

impl SummaryOutputHandle {
    /// Validate `--summary-output <FILE>` and probe writability at startup without keeping a
    /// temporary file around during long runs.
    pub fn open(path: Option<&Path>) -> Result<Option<Self>, CliError> {
        validate_summary_output_path(path)?;
        let Some(path) = path else {
            return Ok(None);
        };
        // A FIFO or character/block device is opened only once when the report is written,
        // so probing it early would send a premature EOF to a waiting reader. Regular files,
        // new paths, and directories are still write-probed at startup.
        let skip_probe = fs::metadata(path).is_ok_and(|m| !m.is_file() && !m.is_dir());
        if !skip_probe {
            drop(
                AtomicOutputWriter::open(Some(path)).map_err(|e| {
                    CliError::runtime(format!("open summary {}: {e}", path.display()))
                })?,
            );
        }
        Ok(Some(Self {
            path: path.to_path_buf(),
        }))
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Write and atomically publish `summary`. When `archive_committed_on_media` is true,
    /// errors explicitly state that the archive itself already completed on media.
    pub fn finish(
        self,
        summary: &ArchiveSummary,
        archive_committed_on_media: bool,
    ) -> Result<(), CliError> {
        let json = summary.to_json();
        let prefix = if archive_committed_on_media {
            "archive completed on media, but failed to "
        } else {
            "failed to "
        };
        let mut writer = AtomicOutputWriter::open(Some(&self.path)).map_err(|e| {
            CliError::runtime(format!("{prefix}open summary {}: {e}", self.path.display()))
        })?;
        writer.write_all(json.as_bytes()).map_err(|e| {
            CliError::runtime(format!("{prefix}write summary {}: {e}", self.path.display()))
        })?;
        writer.finish().map_err(|e| {
            CliError::runtime(format!(
                "{prefix}publish summary {}: {e}",
                self.path.display()
            ))
        })?;
        Ok(())
    }
}

/// Shared `--progress <auto|always|never>` CLI flag enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum CliProgressMode {
    /// Show 1-second progress on stderr when stderr is a TTY and stdout is not conflicting.
    #[default]
    Auto,
    /// Always show 1-second progress (inline on TTY, newline-terminated otherwise).
    Always,
    /// Disable periodic progress output.
    Never,
}

impl From<CliProgressMode> for ProgressMode {
    fn from(value: CliProgressMode) -> Self {
        match value {
            CliProgressMode::Auto => Self::Auto,
            CliProgressMode::Always => Self::Always,
            CliProgressMode::Never => Self::Never,
        }
    }
}

/// Sum total byte size across `.NTS` spool files when all `sources` are spools (for % / ETA).
/// Returns `None` if any source is a tape device or the total size is 0.
#[must_use]
pub fn spool_total_bytes(sources: &[MediaSource]) -> Option<u64> {
    if sources.is_empty() {
        return None;
    }
    let mut total = 0u64;
    for src in sources {
        let MediaSource::Spool(dir) = src else {
            return None;
        };
        let Ok(scan) = scan_spool_files(dir) else {
            return None;
        };
        for (_, path) in scan.files {
            if let Ok(meta) = fs::metadata(path) {
                total = total.saturating_add(meta.len());
            }
        }
    }
    (total > 0).then_some(total)
}

/// Scale apparent source input bytes by the fraction of produced PAX bytes already flushed
/// downstream so `%` and ETA do not jump ahead while buffers or queues are still waiting.
#[must_use]
pub fn effective_flushed_apparent_bytes(
    input_bytes: u64,
    flushed_pax_bytes: u64,
    produced_pax_bytes: u64,
    buffered_pax_bytes: u64,
) -> u64 {
    if flushed_pax_bytes == 0 {
        return 0;
    }
    let denom = produced_pax_bytes
        .max(flushed_pax_bytes)
        .saturating_add(buffered_pax_bytes);
    if denom == 0 {
        return 0;
    }
    let scaled = (u128::from(input_bytes) * u128::from(flushed_pax_bytes)) / u128::from(denom);
    u64::try_from(scaled).unwrap_or(input_bytes).min(input_bytes)
}

/// Start a 1-second mbuffer-style progress reporter for `mt-pax`.
///
/// When `plan_totals` is `Some((total_apparent_bytes, total_slices))`, reports `sN/M`,
/// percentage, and ETA scaled by bytes actually flushed to the output sink.
#[must_use]
pub fn start_pax_progress(
    stats: Arc<PaxProgressState>,
    render_mode: ProgressRenderMode,
    plan_totals: Option<(u64, u64)>,
) -> Option<PeriodicProgress> {
    let mut sampler = RateSampler::new();
    PeriodicProgress::start_if_enabled(render_mode, move || {
        let input = stats.input_bytes.load(Ordering::Relaxed);
        let source = stats.source_bytes.load(Ordering::Relaxed);
        let output = stats.output_bytes.load(Ordering::Relaxed);
        let entries = stats.walked_entries.load(Ordering::Relaxed);
        let slice = stats.current_slice.load(Ordering::Relaxed);
        let used = stats.buffer_used.load(Ordering::Relaxed);
        let cap = stats.buffer_capacity.load(Ordering::Relaxed);
        let used_u64 = u64::try_from(used).unwrap_or(u64::MAX);
        let rates = sampler.sample(input, output, entries);
        let (slice_label, timing) = match plan_totals {
            Some((total_bytes, total_slices)) if total_bytes > 0 => {
                let sl = if total_slices > 0 {
                    format!("{slice}/{total_slices}")
                } else {
                    slice.to_string()
                };
                let done = effective_flushed_apparent_bytes(source, output, output, used_u64);
                (
                    sl,
                    format_total_and_timing(done, Some(total_bytes), sampler.elapsed()),
                )
            }
            _ => (
                slice.to_string(),
                format_total_and_timing(output, None, sampler.elapsed()),
            ),
        };
        write_progress_rendered(
            render_mode,
            &format!(
                "in {:>5}/s out {:>5}/s | {timing} | buf {:>3}% | s{slice_label} {}/s",
                humanize_bytes(rates.input_bps),
                humanize_bytes(rates.output_bps),
                buffer_percent(used, cap),
                count_rate(rates.items_per_sec),
            ),
        );
    })
}

/// Start a 1-second mbuffer-style progress reporter for frame-reading tools
/// (`neotape-read`, `neotape-inspect`, `neotape-scan --resume-output`).
#[must_use]
pub fn start_frame_read_progress(
    counters: Arc<TransferCounters>,
    render_mode: ProgressRenderMode,
    total_bytes: Option<u64>,
    show_output_rate: bool,
) -> Option<PeriodicProgress> {
    let mut sampler = RateSampler::new();
    PeriodicProgress::start_if_enabled(render_mode, move || {
        let input = counters.input_bytes.load(Ordering::Relaxed);
        let output = counters.output_bytes.load(Ordering::Relaxed);
        let frames = counters.items.load(Ordering::Relaxed);
        let vol = counters.volume.load(Ordering::Relaxed);
        let slice = counters.slice.load(Ordering::Relaxed);
        let gseq = counters.frame.load(Ordering::Relaxed);
        let rates = sampler.sample(input, output, frames);
        let timing = format_total_and_timing(input, total_bytes, sampler.elapsed());
        let line = if show_output_rate {
            format!(
                "in {:>5}/s out {:>5}/s | {timing} | v{} s{} f{} {}/s",
                humanize_bytes(rates.input_bps),
                humanize_bytes(rates.output_bps),
                fmt_seq_or_dash(vol),
                fmt_seq_or_dash(slice),
                fmt_seq_or_dash(gseq),
                count_rate(rates.items_per_sec),
            )
        } else {
            format!(
                "read {:>5}/s | {timing} | v{} s{} f{} {}/s",
                humanize_bytes(rates.input_bps),
                fmt_seq_or_dash(vol),
                fmt_seq_or_dash(slice),
                fmt_seq_or_dash(gseq),
                count_rate(rates.items_per_sec),
            )
        };
        write_progress_rendered(render_mode, &line);
    })
}

/// Structured CLI error distinguishing exit status 2 (usage) from status 1 (runtime).
#[derive(Debug)]
pub enum CliError {
    Usage(String),
    Runtime(String),
}

impl CliError {
    pub fn usage(msg: impl Into<String>) -> Self {
        Self::Usage(msg.into())
    }

    pub fn runtime(msg: impl Into<String>) -> Self {
        Self::Runtime(msg.into())
    }
}

/// Run a CLI body and map [`CliError`] to standardized stderr diagnostics and exit codes.
pub fn run_cli(program: &str, body: impl FnOnce() -> Result<u8, CliError>) -> ExitCode {
    match body() {
        Ok(code) => ExitCode::from(code),
        Err(CliError::Usage(msg)) => {
            write_diagnostic(&format!("{program}: {msg}"));
            ExitCode::from(EXIT_USAGE)
        }
        Err(CliError::Runtime(msg)) => {
            write_diagnostic(&format!("{program}: error: {msg}"));
            ExitCode::from(EXIT_ERROR)
        }
    }
}

/// Extract repeatable `--tape` and `--spool` arguments in exact command-line order.
#[must_use]
pub fn collect_ordered_media_sources(matches: &ArgMatches) -> Vec<MediaSource> {
    let mut indexed: Vec<(usize, MediaSource)> = Vec::new();
    if let (Some(indices), Some(values)) = (
        matches.indices_of("tape"),
        matches.get_many::<PathBuf>("tape"),
    ) {
        for (idx, path) in indices.zip(values) {
            indexed.push((idx, MediaSource::Tape(path.clone())));
        }
    }
    if let (Some(indices), Some(values)) = (
        matches.indices_of("spool"),
        matches.get_many::<PathBuf>("spool"),
    ) {
        for (idx, path) in indices.zip(values) {
            indexed.push((idx, MediaSource::Spool(path.clone())));
        }
    }
    indexed.sort_by_key(|(idx, _)| *idx);
    indexed.into_iter().map(|(_, src)| src).collect()
}

/// Build a [`SignaturePolicy`] from repeatable `--verify-key` paths and `--require-signed`.
pub fn load_signature_policy(
    verify_keys: &[PathBuf],
    require_signed: bool,
) -> Result<SignaturePolicy, CliError> {
    if require_signed && verify_keys.is_empty() {
        return Err(CliError::usage(
            "--require-signed requires at least one --verify-key",
        ));
    }
    if verify_keys.is_empty() {
        return Ok(SignaturePolicy::IntegrityOnly);
    }
    let mut ring = TrustedKeyRing::new();
    for path in verify_keys {
        let key = load_signify_public_key(path)
            .map_err(|e| CliError::runtime(format!("load verify key {}: {e}", path.display())))?;
        ring.insert(key)
            .map_err(|e| CliError::runtime(format!("load verify key {}: {e}", path.display())))?;
    }
    if require_signed {
        Ok(SignaturePolicy::RequireSigned(ring))
    } else {
        Ok(SignaturePolicy::Verify(ring))
    }
}

/// `clap`-compatible value parser for positive byte-size strings (`K`/`M`/`G`/`T`).
pub fn parse_size_arg(text: &str, name: &str, min: u64, max: u64) -> Result<u64, String> {
    parse_byte_size(text, name, min, max).map_err(|e| e.to_string())
}

enum AtomicOutputInner {
    Stdout(BufWriter<io::StdoutLock<'static>>),
    Direct(BufWriter<File>),
    Atomic {
        writer: BufWriter<File>,
        temp_path: PathBuf,
        final_path: PathBuf,
    },
}

/// Output writer that publishes regular files atomically via a sibling temp file + rename
/// (preventing truncated outputs on error and avoiding in-place self-truncation such as `-p X -o X`).
pub struct AtomicOutputWriter {
    inner: Option<AtomicOutputInner>,
}

impl std::fmt::Debug for AtomicOutputWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.inner {
            Some(AtomicOutputInner::Stdout(_)) => f.write_str("AtomicOutputWriter(Stdout)"),
            Some(AtomicOutputInner::Direct(_)) => f.write_str("AtomicOutputWriter(Direct)"),
            Some(AtomicOutputInner::Atomic {
                temp_path,
                final_path,
                ..
            }) => f
                .debug_struct("AtomicOutputWriter")
                .field("temp_path", temp_path)
                .field("final_path", final_path)
                .finish_non_exhaustive(),
            None => f.write_str("AtomicOutputWriter(Closed)"),
        }
    }
}

static ATOMIC_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Follow a symlink chain to its final target path even when the ultimate target does not
/// exist yet, preserving the symlink itself while publishing atomically in the target's directory.
fn resolve_dangling_symlink_target(path: &Path) -> io::Result<PathBuf> {
    const MAX_SYMLINK_HOPS: usize = 40;
    let mut current = path.to_path_buf();
    for _ in 0..MAX_SYMLINK_HOPS {
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link = fs::read_link(&current)?;
                current = if link.is_absolute() {
                    link
                } else {
                    current
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .map_or(link.clone(), |parent| parent.join(&link))
                };
            }
            Ok(_) => return Ok(current),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(current),
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("too many symbolic links while resolving {}", path.display()),
    ))
}

impl AtomicOutputWriter {
    /// Open stdout (`None` or `"-"`), a non-regular device directly, or a sibling temp file
    /// that will be atomically renamed to `path` on [`Self::finish`].
    ///
    /// Symlinks to regular files (including dangling symlinks) are followed so the symlink
    /// itself is preserved and the target is replaced atomically without leaving stale tail bytes.
    pub fn open(path: Option<&Path>) -> io::Result<Self> {
        let Some(dest) = path.filter(|p| p.as_os_str() != "-") else {
            return Ok(Self {
                inner: Some(AtomicOutputInner::Stdout(BufWriter::with_capacity(
                    256 * 1024,
                    io::stdout().lock(),
                ))),
            });
        };

        let (final_path, existing_perms) = match fs::metadata(dest) {
            Ok(meta) if !meta.is_file() => {
                // Non-regular destination (e.g. /dev/null or a FIFO); open directly.
                let file = OpenOptions::new().write(true).open(dest)?;
                return Ok(Self {
                    inner: Some(AtomicOutputInner::Direct(BufWriter::with_capacity(
                        256 * 1024,
                        file,
                    ))),
                });
            }
            Ok(meta) => {
                let perms = meta.permissions();
                let resolved = if fs::symlink_metadata(dest)
                    .is_ok_and(|m| m.file_type().is_symlink())
                {
                    fs::canonicalize(dest)?
                } else {
                    dest.to_path_buf()
                };
                (resolved, Some(perms))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                (resolve_dangling_symlink_target(dest)?, None)
            }
            Err(e) => return Err(e),
        };

        let parent = final_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = final_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("neotape");
        let pid = std::process::id();
        let mut attempt = 0u64;
        loop {
            let seq = ATOMIC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let tmp = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));
            let mut open_opts = OpenOptions::new();
            open_opts.write(true).create_new(true);
            if let Some(ref perms) = existing_perms {
                // Create the sibling temp file directly with the existing file's mode bits so
                // sensitive files (e.g. 0600) are never briefly exposed under a looser umask.
                open_opts.mode(perms.mode() & 0o777);
            }
            match open_opts.open(&tmp) {
                Ok(file) => {
                    if let Some(perms) = existing_perms {
                        // Also apply exact permissions after open in case process umask masked bits.
                        if let Err(err) = file.set_permissions(perms) {
                            drop(file);
                            let _ = fs::remove_file(&tmp);
                            return Err(err);
                        }
                    }
                    return Ok(Self {
                        inner: Some(AtomicOutputInner::Atomic {
                            writer: BufWriter::with_capacity(256 * 1024, file),
                            temp_path: tmp,
                            final_path,
                        }),
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempt < 32 => {
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Flush buffered bytes, `fsync`, and atomically rename the temporary file to its destination.
    pub fn finish(mut self) -> io::Result<()> {
        match self.inner.take() {
            None => Ok(()),
            Some(AtomicOutputInner::Stdout(mut w)) => w.flush(),
            Some(AtomicOutputInner::Direct(mut w)) => w.flush(),
            Some(AtomicOutputInner::Atomic {
                writer,
                temp_path,
                final_path,
            }) => {
                let file = match writer.into_inner() {
                    Ok(f) => f,
                    Err(e) => {
                        let err = e.into_error();
                        let _ = fs::remove_file(&temp_path);
                        return Err(err);
                    }
                };
                if let Err(err) = file.sync_all() {
                    drop(file);
                    let _ = fs::remove_file(&temp_path);
                    return Err(err);
                }
                drop(file);
                if let Err(err) = fs::rename(&temp_path, &final_path) {
                    let _ = fs::remove_file(&temp_path);
                    return Err(err);
                }
                Ok(())
            }
        }
    }
}

impl Write for AtomicOutputWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.inner.as_mut().expect("writer open") {
            AtomicOutputInner::Stdout(w) => w.write(buf),
            AtomicOutputInner::Direct(w) | AtomicOutputInner::Atomic { writer: w, .. } => {
                w.write(buf)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.inner.as_mut().expect("writer open") {
            AtomicOutputInner::Stdout(w) => w.flush(),
            AtomicOutputInner::Direct(w) | AtomicOutputInner::Atomic { writer: w, .. } => {
                w.flush()
            }
        }
    }
}

impl Drop for AtomicOutputWriter {
    fn drop(&mut self) {
        if let Some(AtomicOutputInner::Atomic {
            writer, temp_path, ..
        }) = self.inner.take()
        {
            drop(writer);
            let _ = fs::remove_file(temp_path);
        }
    }
}

/// Open an output file or stdout (`None` or `"-"`).
pub fn open_output_writer(path: Option<&Path>) -> io::Result<Box<dyn Write>> {
    match path {
        None => Ok(Box::new(BufWriter::new(io::stdout().lock()))),
        Some(p) if p.as_os_str() == "-" => Ok(Box::new(BufWriter::new(io::stdout().lock()))),
        Some(p) => Ok(Box::new(BufWriter::new(File::create(p)?))),
    }
}

/// Canonical display name for `payload_kind`.
#[must_use]
pub fn payload_kind_name(kind: PayloadKind) -> &'static str {
    match kind {
        PayloadKind::Raw => "payload_raw",
        PayloadKind::Pax => "payload_pax",
    }
}

/// Canonical display name for `channel_type`.
#[must_use]
pub fn channel_type_name(ch: ChannelType) -> &'static str {
    match ch {
        ChannelType::Content => "ch_content",
        ChannelType::Catalog => "ch_catalog",
        ChannelType::ArchiveEnd => "archive_end",
    }
}

/// Format a 32-byte UID as `"none"` when all zero, or 64 lowercase hex digits otherwise.
#[must_use]
pub fn format_uid_or_none(uid: &[u8; 32]) -> String {
    if uid.iter().all(|&b| b == 0) {
        "none".to_owned()
    } else {
        hex_encode(uid)
    }
}

/// Return current UTC Unix epoch seconds.
#[must_use]
pub fn current_utc_seconds() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        Err(e) => -i64::try_from(e.duration().as_secs()).unwrap_or(0),
    }
}

/// Parse `--block-size <SIZE>` (`4K..=8M`, multiple of 1 KiB) into `volume_block_size_kib`.
pub fn parse_block_size_kib_arg(text: &str) -> Result<u16, String> {
    let min = u64::try_from(MIN_BLOCK_SIZE).expect("fits");
    let max = u64::try_from(MAX_BLOCK_SIZE).expect("fits");
    let bytes = parse_byte_size(text, "block size", min, max).map_err(|e| e.to_string())?;
    if !bytes.is_multiple_of(1024) {
        return Err("block size must be a multiple of 1 KiB".to_owned());
    }
    u16::try_from(bytes / 1024).map_err(|_| "block size KiB out of range".to_owned())
}

/// Parse `--created-utc <EPOCH|YYYY-MM-DDTHH:MM:SSZ|none>`.
pub fn parse_created_utc_cli(text: &str) -> Result<i64, String> {
    parse_created_utc_arg(text).map_err(|e| e.to_string())
}

/// Parse a 64-character lowercase hexadecimal 32-byte UID argument.
pub fn parse_uid_hex_arg(text: &str) -> Result<ArchiveUid, String> {
    hex_decode_fixed::<ARCHIVE_UID_SIZE>(text, "archive UID").map_err(|e| e.to_string())
}

/// Raw salt bytes parsed from `--uid-salt` (wrapped in a newtype so `clap` does not
/// interpret `Option<Vec<u8>>` as a repeatable `u8` option).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UidSalt(pub Vec<u8>);

impl UidSalt {
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// Parse `--uid-salt <STR>`: `hex:<HEX>` decodes raw bytes; any other value uses raw UTF-8 bytes.
pub fn parse_uid_salt_arg(text: &str) -> Result<UidSalt, String> {
    if let Some(hex_str) = text.strip_prefix("hex:") {
        hex_decode_lower(hex_str, "uid-salt")
            .map(UidSalt)
            .map_err(|e| e.to_string())
    } else {
        Ok(UidSalt(text.as_bytes().to_vec()))
    }
}

/// Resolve the 32-byte `archive_uid` from explicit `--archive-uid`, `--uid-salt`, or CSPRNG.
pub fn resolve_archive_uid(
    explicit_uid: Option<ArchiveUid>,
    uid_salt: Option<&[u8]>,
    payload_kind: PayloadKind,
    block_size_kib: u16,
    archive_name: &str,
    base_archive_uid: &ArchiveUid,
    created_utc: i64,
) -> Result<ArchiveUid, CliError> {
    encode_archive_name(archive_name).map_err(|e| CliError::usage(e.to_string()))?;
    if explicit_uid.is_some() && uid_salt.is_some() {
        return Err(CliError::usage(
            "--archive-uid and --uid-salt are mutually exclusive",
        ));
    }
    if let Some(uid) = explicit_uid {
        validate_archive_uid(&uid, base_archive_uid)
            .map_err(|e| CliError::usage(e.to_string()))?;
        return Ok(uid);
    }
    if let Some(salt) = uid_salt {
        derive_archive_uid(
            payload_kind,
            block_size_kib,
            archive_name,
            base_archive_uid,
            created_utc,
            salt,
        )
        .map_err(|e| CliError::runtime(e.to_string()))
    } else {
        derive_random_archive_uid(
            payload_kind,
            block_size_kib,
            archive_name,
            base_archive_uid,
            created_utc,
        )
        .map_err(|e| CliError::runtime(e.to_string()))
    }
}

/// Load an optional signify secret signing key (`--sign-key` + optional `--sign-passphrase-file`).
pub fn load_optional_signer(
    sign_key: Option<&Path>,
    passphrase_file: Option<&Path>,
) -> Result<Option<SignifySecretKey>, CliError> {
    if passphrase_file.is_some() && sign_key.is_none() {
        return Err(CliError::usage(
            "--sign-passphrase-file requires --sign-key",
        ));
    }
    let Some(key_path) = sign_key else {
        return Ok(None);
    };
    let pass = if let Some(pf) = passphrase_file {
        Some(
            read_passphrase_file(pf).map_err(|e| {
                CliError::runtime(format!("read passphrase file {}: {e}", pf.display()))
            })?,
        )
    } else {
        None
    };
    let key = load_signify_secret_key(key_path, pass.as_ref().map(|z| z.as_slice()))
        .map_err(|e| CliError::runtime(format!("load sign key {}: {e}", key_path.display())))?;
    Ok(Some(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finalize_eject_sets_bit_4_without_losing_base_code() {
        let eio = MediaError::io(
            "/dev/nst0",
            "ioctl(MTOFFL)",
            io::Error::from_raw_os_error(libc::EIO),
        );
        assert_eq!(
            finalize_eject_after_completion("neotape-write", "/dev/nst0", Ok(()), EXIT_OK),
            0
        );
        assert_eq!(
            finalize_eject_after_completion(
                "neotape-write",
                "/dev/nst0",
                Ok(()),
                EXIT_VOLUME_FULL
            ),
            3
        );
        assert_eq!(
            finalize_eject_after_completion(
                "neotape-write",
                "/dev/nst0",
                Err(eio),
                EXIT_OK
            ),
            4
        );
        let eio2 = MediaError::io(
            "/dev/nst0",
            "ioctl(MTOFFL)",
            io::Error::from_raw_os_error(libc::EIO),
        );
        assert_eq!(
            finalize_eject_after_completion(
                "neotape-write",
                "/dev/nst0",
                Err(eio2),
                EXIT_VOLUME_FULL
            ),
            7
        );
        let eio3 = MediaError::io(
            "/dev/nst0",
            "ioctl(MTOFFL)",
            io::Error::from_raw_os_error(libc::EIO),
        );
        assert_eq!(
            finalize_eject_after_completion(
                "neotape-read",
                "/dev/nst0",
                Err(eio3),
                EXIT_OK
            ),
            4
        );
    }

    #[test]
    fn media_error_hints_differentiate_tape_and_spool() {
        let eacces = MediaError::io(
            "/tmp/spool",
            "open",
            io::Error::from_raw_os_error(libc::EACCES),
        );
        let spool_hint = format_media_error_with_hint(&eacces, false);
        assert!(
            spool_hint.contains("directory and file permissions")
                && !spool_hint.contains("tape group"),
            "unexpected spool EACCES hint: {spool_hint}"
        );
        let tape_hint = format_media_error_with_hint(&eacces, true);
        assert!(
            tape_hint.contains("tape group"),
            "expected tape group hint for tape EACCES: {tape_hint}"
        );

        let erofs = MediaError::io(
            "/tmp/spool",
            "open",
            io::Error::from_raw_os_error(libc::EROFS),
        );
        let spool_ro = format_media_error_with_hint(&erofs, false);
        assert!(
            spool_ro.contains("filesystem is writable") && !spool_ro.contains("cartridge"),
            "unexpected spool EROFS hint: {spool_ro}"
        );
        let tape_ro = format_media_error_with_hint(&erofs, true);
        assert!(
            tape_ro.contains("write-protect switch"),
            "expected write-protect hint for tape EROFS: {tape_ro}"
        );
    }
}
