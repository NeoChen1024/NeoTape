//! `neotape-catalog`: extract or format the leading `ch_catalog` stream or a local Plan v1 file.

use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use clap::{CommandFactory, FromArgMatches, Parser, ValueEnum};
use neotape_cli::{
    AtomicOutputWriter, CliError, CliProgressMode, EXIT_OK, collect_ordered_media_sources,
    load_signature_policy, parse_size_arg, run_cli,
};
use neotape_core::common::{escape_bytes_for_diagnostic, format_utc_iso8601};
use neotape_core::plan::{DEFAULT_METADATA_BUFFER_BYTES, HardlinkBudgetPolicy, PlanReader};
use neotape_media::tape::MediaSource;
use neotape_session::catalog::CatalogReader;
use neotape_session::progress::{
    PeriodicProgress, ProgressRenderMode, RateSampler, TransferCounters, count_rate,
    format_total_and_timing, humanize_bytes, resolve_progress_mode, write_diagnostic,
    write_progress_rendered,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CatalogFormat {
    /// Emit raw catalog / Plan v1 bytes unchanged.
    Raw,
    /// Print one formatted line per entry.
    List,
    /// Print entry and byte totals per slice.
    Summary,
}

fn parse_metadata_budget(s: &str) -> Result<usize, String> {
    let bytes = parse_size_arg(
        s,
        "metadata buffer size",
        1,
        u64::try_from(usize::MAX).unwrap_or(u64::MAX),
    )?;
    usize::try_from(bytes).map_err(|_| "metadata buffer size out of range".to_owned())
}

#[derive(Debug, Parser)]
#[command(
    name = "neotape-catalog",
    version,
    about = "Read or format an archive's leading ch_catalog or a local Plan v1 file"
)]
struct Cli {
    /// Linux tape device path (repeatable in volume order).
    #[arg(long = "tape", id = "tape", value_name = "DEV")]
    tape: Vec<PathBuf>,

    /// Spool directory path (repeatable in volume order).
    #[arg(long = "spool", id = "spool", value_name = "DIR")]
    spool: Vec<PathBuf>,

    /// Local Plan v1 file to format instead of reading media.
    #[arg(short = 'p', long, value_name = "FILE")]
    plan: Option<PathBuf>,

    /// Output format.
    #[arg(long, value_enum, default_value_t = CatalogFormat::Raw)]
    format: CatalogFormat,

    /// Output file path or `-` for stdout.
    #[arg(short = 'o', long, value_name = "FILE|-")]
    output: Option<PathBuf>,

    /// Hardlink-target metadata buffer limit per slice (default 256M).
    #[arg(
        long,
        value_name = "SIZE",
        default_value_t = DEFAULT_METADATA_BUFFER_BYTES,
        value_parser = parse_metadata_budget
    )]
    metadata_buffer_size: usize,

    /// Trusted signify public key file (repeatable; media mode only).
    #[arg(short = 'k', long = "verify-key", value_name = "FILE.pub")]
    verify_keys: Vec<PathBuf>,

    /// Reject unsigned or untrusted catalog frames (requires --verify-key; media mode only).
    #[arg(long)]
    require_signed: bool,

    /// Periodic 1-second progress display mode.
    #[arg(long, value_enum, default_value_t = CliProgressMode::Auto)]
    progress: CliProgressMode,
}

fn format_owner(name: &[u8], id: Option<u32>) -> String {
    if !name.is_empty() {
        escape_bytes_for_diagnostic(name)
    } else if let Some(n) = id {
        n.to_string()
    } else {
        "-".to_owned()
    }
}

fn emit_plan_warnings(warnings: Vec<String>) {
    for w in warnings {
        write_diagnostic(&format!("neotape-catalog: warning: {w}"));
    }
}

fn process_stream<R: Read>(
    format: CatalogFormat,
    budget: usize,
    mut input: R,
    output: &mut dyn Write,
) -> Result<(), CliError> {
    match format {
        CatalogFormat::Raw => {
            io::copy(&mut input, output)
                .map_err(|e| CliError::runtime(format!("catalog stream failed: {e}")))?;
        }
        CatalogFormat::List => {
            let mut reader = PlanReader::open(
                BufReader::with_capacity(256 * 1024, input),
                budget,
                HardlinkBudgetPolicy::WarnAndSkip,
            )
            .map_err(|e| CliError::runtime(e.to_string()))?;
            while let Some(entry) = reader
                .next_entry()
                .map_err(|e| CliError::runtime(e.to_string()))?
            {
                let mtime = entry
                    .mtime
                    .map_or_else(|| "unspecified".to_owned(), |t| format_utc_iso8601(t.sec));
                writeln!(
                    output,
                    "{:>6} {} {:>14} {} {}/{} {}",
                    entry.slice,
                    char::from(entry.kind.as_byte()),
                    entry.size,
                    mtime,
                    format_owner(&entry.uname, entry.uid),
                    format_owner(&entry.gname, entry.gid),
                    escape_bytes_for_diagnostic(&entry.path),
                )
                .map_err(|e| CliError::runtime(format!("write output failed: {e}")))?;
            }
            emit_plan_warnings(reader.take_warnings());
        }
        CatalogFormat::Summary => {
            let mut reader = PlanReader::open(
                BufReader::with_capacity(256 * 1024, input),
                budget,
                HardlinkBudgetPolicy::WarnAndSkip,
            )
            .map_err(|e| CliError::runtime(e.to_string()))?;
            writeln!(output, "{:>6} {:>12} {:>16}", "slice", "entries", "bytes")
                .map_err(|e| CliError::runtime(format!("write output failed: {e}")))?;
            let mut slices = 0u64;
            let mut total_entries = 0u64;
            let mut total_bytes = 0u64;
            let mut cur_slice: Option<u64> = None;
            let mut cur_entries = 0u64;
            let mut cur_bytes = 0u64;

            while let Some(entry) = reader
                .next_entry()
                .map_err(|e| CliError::runtime(e.to_string()))?
            {
                if cur_slice != Some(entry.slice) {
                    if let Some(prev) = cur_slice {
                        writeln!(output, "{prev:>6} {cur_entries:>12} {cur_bytes:>16}")
                            .map_err(|e| CliError::runtime(format!("write output failed: {e}")))?;
                        slices += 1;
                        total_entries += cur_entries;
                        total_bytes += cur_bytes;
                    }
                    cur_slice = Some(entry.slice);
                    cur_entries = 0;
                    cur_bytes = 0;
                }
                cur_entries += 1;
                cur_bytes += entry.size;
            }
            if let Some(last) = cur_slice {
                writeln!(output, "{last:>6} {cur_entries:>12} {cur_bytes:>16}")
                    .map_err(|e| CliError::runtime(format!("write output failed: {e}")))?;
                slices += 1;
                total_entries += cur_entries;
                total_bytes += cur_bytes;
            }
            writeln!(
                output,
                "total: slices={slices} entries={total_entries} bytes={total_bytes}"
            )
            .map_err(|e| CliError::runtime(format!("write output failed: {e}")))?;
            emit_plan_warnings(reader.take_warnings());
        }
    }
    output
        .flush()
        .map_err(|e| CliError::runtime(format!("flush output failed: {e}")))?;
    Ok(())
}

/// Wrapper that flushes `CatalogReader` warnings to stderr on drop / after reading.
struct WarningDrainingCatalog {
    inner: CatalogReader,
}

impl WarningDrainingCatalog {
    fn emit_warnings(&mut self) {
        for w in self.inner.take_warnings() {
            write_diagnostic(&format!("neotape-catalog: warning: {w}"));
        }
    }
}

impl Read for WarningDrainingCatalog {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let res = self.inner.read(buf);
        self.emit_warnings();
        res
    }
}

impl Drop for WarningDrainingCatalog {
    fn drop(&mut self) {
        self.emit_warnings();
    }
}

struct CountingReader<R> {
    inner: R,
    counters: Arc<TransferCounters>,
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.counters
            .input_bytes
            .fetch_add(u64::try_from(n).expect("usize fits in u64"), Ordering::Relaxed);
        Ok(n)
    }
}

fn start_catalog_progress(
    counters: Arc<TransferCounters>,
    render_mode: ProgressRenderMode,
    total_bytes: Option<u64>,
    media_mode: bool,
) -> Option<PeriodicProgress> {
    let mut sampler = RateSampler::new();
    PeriodicProgress::start_if_enabled(render_mode, move || {
        let input = counters.input_bytes.load(Ordering::Relaxed);
        let frames = counters.items.load(Ordering::Relaxed);
        let rates = sampler.sample(input, 0, frames);
        let timing = format_total_and_timing(input, total_bytes, sampler.elapsed());
        let line = if media_mode {
            format!(
                "read {:>5}/s | {timing} | {}/s",
                humanize_bytes(rates.input_bps),
                count_rate(rates.items_per_sec),
            )
        } else {
            format!("read {:>5}/s | {timing}", humanize_bytes(rates.input_bps))
        };
        write_progress_rendered(render_mode, &line);
    })
}

fn run(cli: Cli, sources: Vec<MediaSource>) -> Result<u8, CliError> {
    let has_media = !sources.is_empty();
    let has_plan = cli.plan.is_some();
    if has_media == has_plan {
        return Err(CliError::usage(
            "exactly one of --tape/--spool and --plan is required",
        ));
    }
    if !has_media && (cli.require_signed || !cli.verify_keys.is_empty()) {
        return Err(CliError::usage(
            "--verify-key and --require-signed require --tape or --spool",
        ));
    }

    let stdout_output = cli
        .output
        .as_deref()
        .is_none_or(|p| p.as_os_str() == "-");
    let render_mode = resolve_progress_mode(cli.progress.into(), stdout_output);
    let counters = Arc::new(TransferCounters::default());

    let mut output = AtomicOutputWriter::open(cli.output.as_deref())
        .map_err(|e| CliError::runtime(format!("open output failed: {e}")))?;

    if let Some(plan_path) = cli.plan {
        let file = File::open(&plan_path)
            .map_err(|e| CliError::runtime(format!("open {}: {e}", plan_path.display())))?;
        let total_bytes = if render_mode == ProgressRenderMode::Disabled {
            None
        } else {
            file.metadata()
                .ok()
                .filter(std::fs::Metadata::is_file)
                .map(|m| m.len())
                .filter(|&n| n > 0)
        };
        let mut progress =
            start_catalog_progress(Arc::clone(&counters), render_mode, total_bytes, false);
        let counting = CountingReader {
            inner: file,
            counters: Arc::clone(&counters),
        };
        process_stream(cli.format, cli.metadata_buffer_size, counting, &mut output)?;
        if let Some(ref mut p) = progress {
            p.stop();
        }
    } else {
        let sig_policy = load_signature_policy(&cli.verify_keys, cli.require_signed)?;
        let cat = CatalogReader::from_sources(sources, sig_policy)
            .map_err(|e| CliError::runtime(e.to_string()))?
            .with_progress_counters(Arc::clone(&counters));
        let mut progress = start_catalog_progress(Arc::clone(&counters), render_mode, None, true);
        let wrapped = WarningDrainingCatalog { inner: cat };
        process_stream(cli.format, cli.metadata_buffer_size, wrapped, &mut output)?;
        if let Some(ref mut p) = progress {
            p.stop();
        }
    }

    output
        .finish()
        .map_err(|e| CliError::runtime(format!("publish output failed: {e}")))?;
    Ok(EXIT_OK)
}

fn main() -> ExitCode {
    let matches = Cli::command().get_matches();
    let sources = collect_ordered_media_sources(&matches);
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(c) => c,
        Err(e) => e.exit(),
    };
    run_cli("neotape-catalog", || run(cli, sources))
}
