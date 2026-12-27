//! `neotape-catalog`: extract or format the leading `ch_catalog` stream or a local Plan v1 file.

use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use clap::{CommandFactory, FromArgMatches, Parser, ValueEnum};
use neotape_cli::{
    AtomicOutputWriter, CliError, CliProgressMode, CliShell, EXIT_OK,
    collect_ordered_media_sources, handle_completions_if_requested, load_signature_policy,
    parse_size_arg, run_cli,
};
use neotape_core::common::{escape_bytes_for_diagnostic, format_utc_iso8601, json_quote_str};
use neotape_core::plan::{HardlinkBudgetPolicy, PlanReader};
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
    /// Print one formatted line per entry (human-readable sizes by default).
    List,
    /// Print entry and byte totals per slice (human-readable sizes by default).
    Summary,
    /// Emit a streaming JSON document containing header metadata and entries.
    Json,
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
    about = "Read or format an archive's leading ch_catalog or a local Plan v1 file",
    after_help = "Examples:\n  neotape-catalog --tape /dev/nst0 --format summary\n  neotape-catalog -p backup.plan --format list\n  neotape-catalog -p backup.plan --format json -o catalog.json"
)]
struct Cli {
    /// Linux tape device path (repeatable in volume order).
    #[arg(
        long = "tape",
        id = "tape",
        value_name = "DEV",
        help_heading = "Input Options"
    )]
    tape: Vec<PathBuf>,

    /// Spool directory path (repeatable in volume order).
    #[arg(
        long = "spool",
        id = "spool",
        value_name = "DIR",
        help_heading = "Input Options"
    )]
    spool: Vec<PathBuf>,

    /// Local Plan v1 file to format instead of reading media.
    #[arg(short = 'p', long, value_name = "FILE", help_heading = "Input Options")]
    plan: Option<PathBuf>,

    /// Output format.
    #[arg(
        long,
        value_enum,
        default_value_t = CatalogFormat::Raw,
        help_heading = "Output Options"
    )]
    format: CatalogFormat,

    /// Display exact raw byte counts instead of human-readable sizes (`list` / `summary`).
    #[arg(long, help_heading = "Output Options")]
    bytes: bool,

    /// Output file path or `-` for stdout.
    #[arg(short = 'o', long, value_name = "FILE|-", help_heading = "Output Options")]
    output: Option<PathBuf>,

    /// Hardlink-target metadata buffer limit per slice.
    #[arg(
        long,
        value_name = "SIZE",
        default_value = "256M",
        value_parser = parse_metadata_budget,
        help_heading = "Performance & Buffers"
    )]
    metadata_buffer_size: usize,

    /// Trusted signify public key file (repeatable; media mode only).
    #[arg(
        short = 'k',
        long = "verify-key",
        value_name = "FILE.pub",
        help_heading = "Signing & Verification"
    )]
    verify_keys: Vec<PathBuf>,

    /// Reject unsigned or untrusted catalog frames (requires --verify-key; media mode only).
    #[arg(long, help_heading = "Signing & Verification")]
    require_signed: bool,

    /// Periodic 1-second progress display mode.
    #[arg(
        long,
        value_enum,
        default_value_t = CliProgressMode::Auto,
        help_heading = "Output & Diagnostics"
    )]
    progress: CliProgressMode,

    /// Print shell completion script (`bash`, `zsh`, or `fish`) to stdout and exit.
    #[arg(long, value_enum, value_name = "SHELL", help_heading = "Output & Diagnostics")]
    completions: Option<CliShell>,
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

fn format_list_entries<R: Read>(
    budget: usize,
    raw_bytes: bool,
    input: R,
    output: &mut dyn Write,
) -> Result<(), CliError> {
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
        let owner = format!(
            "{}/{}",
            format_owner(&entry.uname, entry.uid),
            format_owner(&entry.gname, entry.gid)
        );
        let path_disp = escape_bytes_for_diagnostic(&entry.path);
        if raw_bytes {
            writeln!(
                output,
                "{:>6} {} {:>14} {} {owner} {path_disp}",
                entry.slice,
                char::from(entry.kind.as_byte()),
                entry.size,
                mtime,
            )
        } else {
            writeln!(
                output,
                "{:>6} {} {:>7} {} {owner} {path_disp}",
                entry.slice,
                char::from(entry.kind.as_byte()),
                humanize_bytes(entry.size),
                mtime,
            )
        }
        .map_err(|e| CliError::runtime(format!("write output failed: {e}")))?;
    }
    emit_plan_warnings(reader.take_warnings());
    Ok(())
}

fn format_summary_entries<R: Read>(
    budget: usize,
    raw_bytes: bool,
    input: R,
    output: &mut dyn Write,
) -> Result<(), CliError> {
    let mut reader = PlanReader::open(
        BufReader::with_capacity(256 * 1024, input),
        budget,
        HardlinkBudgetPolicy::WarnAndSkip,
    )
    .map_err(|e| CliError::runtime(e.to_string()))?;
    if raw_bytes {
        writeln!(output, "{:>6} {:>12} {:>16}", "slice", "entries", "bytes")
    } else {
        writeln!(output, "{:>6} {:>12} {:>10}", "slice", "entries", "size")
    }
    .map_err(|e| CliError::runtime(format!("write output failed: {e}")))?;

    let mut slices = 0u64;
    let mut total_entries = 0u64;
    let mut total_bytes = 0u64;
    let mut cur_slice: Option<u64> = None;
    let mut cur_entries = 0u64;
    let mut cur_bytes = 0u64;

    let write_row = |out: &mut dyn Write, s: u64, ent: u64, bytes: u64| -> Result<(), CliError> {
        if raw_bytes {
            writeln!(out, "{s:>6} {ent:>12} {bytes:>16}")
        } else {
            writeln!(out, "{s:>6} {ent:>12} {:>10}", humanize_bytes(bytes))
        }
        .map_err(|e| CliError::runtime(format!("write output failed: {e}")))
    };

    while let Some(entry) = reader
        .next_entry()
        .map_err(|e| CliError::runtime(e.to_string()))?
    {
        if cur_slice != Some(entry.slice) {
            if let Some(prev) = cur_slice {
                write_row(output, prev, cur_entries, cur_bytes)?;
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
        write_row(output, last, cur_entries, cur_bytes)?;
        slices += 1;
        total_entries += cur_entries;
        total_bytes += cur_bytes;
    }
    if raw_bytes {
        writeln!(
            output,
            "total: slices={slices} entries={total_entries} bytes={total_bytes}"
        )
    } else {
        writeln!(
            output,
            "total: slices={slices} entries={total_entries} size={} ({total_bytes} bytes)",
            humanize_bytes(total_bytes)
        )
    }
    .map_err(|e| CliError::runtime(format!("write output failed: {e}")))?;
    emit_plan_warnings(reader.take_warnings());
    Ok(())
}

fn format_json_entries<R: Read>(
    budget: usize,
    input: R,
    output: &mut dyn Write,
) -> Result<(), CliError> {
    let mut reader = PlanReader::open(
        BufReader::with_capacity(256 * 1024, input),
        budget,
        HardlinkBudgetPolicy::WarnAndSkip,
    )
    .map_err(|e| CliError::runtime(e.to_string()))?;
    let hdr = reader.header().clone();
    let name_json = hdr
        .archive_name
        .as_deref()
        .map_or_else(|| "null".to_owned(), json_quote_str);
    let created_json = hdr.created_utc.map_or_else(
        || "null".to_owned(),
        |ts| json_quote_str(&format_utc_iso8601(ts)),
    );
    let chdir_json = hdr.chdir.as_deref().map_or_else(
        || "null".to_owned(),
        |b| json_quote_str(&escape_bytes_for_diagnostic(b)),
    );
    writeln!(
        output,
        "{{\n  \"header\": {{\"archive_name\": {name_json}, \"created_utc\": {created_json}, \"chdir\": {chdir_json}}},\n  \"entries\": ["
    )
    .map_err(|e| CliError::runtime(format!("write output failed: {e}")))?;

    let mut first = true;
    while let Some(entry) = reader
        .next_entry()
        .map_err(|e| CliError::runtime(e.to_string()))?
    {
        if !first {
            writeln!(output, ",")
                .map_err(|e| CliError::runtime(format!("write output failed: {e}")))?;
        }
        first = false;
        let kind_s = char::from(entry.kind.as_byte()).to_string();
        let mtime_json = entry.mtime.map_or_else(
            || "null".to_owned(),
            |t| json_quote_str(&format_utc_iso8601(t.sec)),
        );
        let uid_json = entry.uid.map_or_else(|| "null".to_owned(), |u| u.to_string());
        let gid_json = entry.gid.map_or_else(|| "null".to_owned(), |g| g.to_string());
        let user_json = if entry.uname.is_empty() {
            "null".to_owned()
        } else {
            json_quote_str(&escape_bytes_for_diagnostic(&entry.uname))
        };
        let group_json = if entry.gname.is_empty() {
            "null".to_owned()
        } else {
            json_quote_str(&escape_bytes_for_diagnostic(&entry.gname))
        };
        let blake3_json = if entry.blake3_hex.is_empty() {
            "null".to_owned()
        } else {
            json_quote_str(&entry.blake3_hex)
        };
        let link_json = entry.link_target.as_deref().map_or_else(
            || "null".to_owned(),
            |b| json_quote_str(&escape_bytes_for_diagnostic(b)),
        );
        write!(
            output,
            "    {{\"slice\":{},\"kind\":{},\"size\":{},\"mtime\":{},\"uid\":{},\"user\":{},\"gid\":{},\"group\":{},\"path\":{},\"blake3\":{},\"link_target\":{}}}",
            entry.slice,
            json_quote_str(&kind_s),
            entry.size,
            mtime_json,
            uid_json,
            user_json,
            gid_json,
            group_json,
            json_quote_str(&escape_bytes_for_diagnostic(&entry.path)),
            blake3_json,
            link_json,
        )
        .map_err(|e| CliError::runtime(format!("write output failed: {e}")))?;
    }
    if !first {
        writeln!(output).map_err(|e| CliError::runtime(format!("write output failed: {e}")))?;
    }
    writeln!(output, "  ]\n}}")
        .map_err(|e| CliError::runtime(format!("write output failed: {e}")))?;
    emit_plan_warnings(reader.take_warnings());
    Ok(())
}

fn process_stream<R: Read>(
    format: CatalogFormat,
    raw_bytes: bool,
    budget: usize,
    mut input: R,
    output: &mut dyn Write,
) -> Result<(), CliError> {
    match format {
        CatalogFormat::Raw => {
            io::copy(&mut input, output)
                .map_err(|e| CliError::runtime(format!("catalog stream failed: {e}")))?;
        }
        CatalogFormat::List => format_list_entries(budget, raw_bytes, input, output)?,
        CatalogFormat::Summary => format_summary_entries(budget, raw_bytes, input, output)?,
        CatalogFormat::Json => format_json_entries(budget, input, output)?,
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
    let _ = cli.completions;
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
        process_stream(
            cli.format,
            cli.bytes,
            cli.metadata_buffer_size,
            counting,
            &mut output,
        )?;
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
        process_stream(
            cli.format,
            cli.bytes,
            cli.metadata_buffer_size,
            wrapped,
            &mut output,
        )?;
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
    if let Some(code) = handle_completions_if_requested::<Cli>("neotape-catalog") {
        return code;
    }
    let matches = Cli::command().get_matches();
    let sources = collect_ordered_media_sources(&matches);
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(c) => c,
        Err(e) => e.exit(),
    };
    run_cli("neotape-catalog", || run(cli, sources))
}
