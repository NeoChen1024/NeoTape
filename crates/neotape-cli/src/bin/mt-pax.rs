//! `mt-pax`: multi-threaded POSIX PAX writer (standalone single-file or per-slice output).

use std::env;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use clap::{ArgAction, Parser};
use neotape_cli::{
    CliError, CliProgressMode, CliShell, EXIT_ERROR, EXIT_OK, ExtractCliArgs,
    handle_completions_if_requested, parse_size_arg, parse_sparse_min_hole, resolve_sparse_options,
    run_cli, start_pax_progress,
};
use neotape_core::plan::validate_and_summarize_plan;
use neotape_pax::extract::PaxExtractor;
use neotape_pax::pipeline::{PaxProgressState, PaxSink, PaxWriterOptions, write_pax};
use neotape_session::progress::{
    PeriodicProgress, ProgressRenderMode, RateSampler, count_rate, finish_progress_line,
    format_total_and_timing, humanize_bytes, resolve_progress_mode, write_diagnostic,
    write_progress_rendered,
};

fn parse_output_buffer_size(s: &str) -> Result<usize, String> {
    let bytes = parse_size_arg(
        s,
        "output buffer size",
        64 * 1024,
        u64::try_from(usize::MAX).unwrap_or(u64::MAX),
    )?;
    usize::try_from(bytes).map_err(|_| "output buffer size out of range".to_owned())
}

fn parse_metadata_buffer_size(s: &str) -> Result<usize, String> {
    let bytes = parse_size_arg(
        s,
        "metadata buffer size",
        1,
        u64::try_from(usize::MAX).unwrap_or(u64::MAX),
    )?;
    usize::try_from(bytes).map_err(|_| "metadata buffer size out of range".to_owned())
}

fn parse_io_threads(s: &str) -> Result<usize, String> {
    let n = neotape_core::common::parse_u64_range(s, "I/O threads", 0, 1024)
        .map_err(|e| e.to_string())?;
    Ok(usize::try_from(n).expect("<= 1024 fits").max(1))
}

fn parse_waterline(s: &str) -> Result<u8, String> {
    let n = neotape_core::common::parse_u64_range(s, "buffer waterline", 0, 100)
        .map_err(|e| e.to_string())?;
    Ok(u8::try_from(n).expect("<= 100 fits"))
}

#[derive(Debug, Parser)]
#[expect(clippy::struct_excessive_bools)]
#[command(
    name = "mt-pax",
    version,
    about = "Multi-threaded POSIX PAX archive writer and safe PAX extractor",
    after_help = "Examples:\n  mt-pax -p backup.plan -f backup.pax -j 4\n  mt-pax -C /data -f - -j 4 . | zstd > backup.pax.zst\n  mt-pax --extract -f backup.pax -C /restore"
)]
struct Cli {
    /// Extract a PAX archive into `-C <DIR>` (default `.`) instead of creating an archive.
    #[arg(long, help_heading = "Mode Options")]
    extract: bool,

    /// PAX file path or `-` for stdout (create) / stdin (extract) [default: `-`].
    #[arg(
        short = 'f',
        long,
        value_name = "FILE|-",
        conflicts_with = "slice_output_prefix",
        help_heading = "Output Options"
    )]
    file: Option<PathBuf>,

    /// Per-slice output prefix (`<PREFIX>.<slice>.pax`, 1-based; requires --plan).
    #[arg(
        long,
        value_name = "PREFIX",
        conflicts_with = "file",
        help_heading = "Output Options"
    )]
    slice_output_prefix: Option<String>,

    /// Plan v1 file path (disables positional sources).
    #[arg(short = 'p', long, value_name = "FILE", help_heading = "Input Options")]
    plan: Option<PathBuf>,

    /// Abort on any source open, read, size, or BLAKE3 mismatch (requires --plan).
    #[arg(long, help_heading = "Input Options")]
    strict: bool,

    /// Change working directory before reading sources, or target directory for --extract.
    #[arg(short = 'C', long, value_name = "DIR", help_heading = "Input Options")]
    directory: Option<OsString>,

    /// Stay on the source filesystem during unplanned traversal.
    #[arg(short = 'x', long, help_heading = "Input Options")]
    one_file_system: bool,

    /// Scan regular-file data for inline zero runs and encode as `GNU.sparse` 1.0 (implies --sparse).
    #[arg(long, help_heading = "Input Options")]
    zero_as_sparse: bool,

    /// Minimum hole size for --sparse / --zero-as-sparse (`>= 4K`, default `64K`).
    #[arg(
        long,
        value_name = "SIZE",
        value_parser = parse_sparse_min_hole,
        help_heading = "Input Options"
    )]
    sparse_min_hole: Option<u64>,

    #[command(flatten)]
    extract_opts: ExtractCliArgs,

    /// Number of parallel I/O worker threads.
    #[arg(
        short = 'j',
        long,
        value_name = "N",
        default_value_t = 1,
        value_parser = parse_io_threads,
        help_heading = "Performance & Buffers"
    )]
    io_threads: usize,

    /// Bounded output buffer capacity.
    #[arg(
        short = 'B',
        long,
        value_name = "SIZE",
        default_value = "256M",
        value_parser = parse_output_buffer_size,
        help_heading = "Performance & Buffers"
    )]
    output_buffer_size: usize,

    /// Output buffer fill waterline percentage (`0..=100`).
    #[arg(
        long,
        value_name = "PCT",
        default_value_t = 0,
        value_parser = parse_waterline,
        help_heading = "Performance & Buffers"
    )]
    buffer_waterline: u8,

    /// Per-slice hardlink-target metadata buffer size.
    #[arg(
        long,
        value_name = "SIZE",
        default_value = "256M",
        value_parser = parse_metadata_buffer_size,
        help_heading = "Performance & Buffers"
    )]
    metadata_buffer_size: usize,

    /// Verbose diagnostics on stderr (`-v` per-slice summary, `-vv` per-entry details).
    #[arg(short = 'v', long, action = ArgAction::Count, help_heading = "Output & Diagnostics")]
    verbose: u8,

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

    /// Source file or directory paths (required when `--plan` is omitted).
    #[arg(value_name = "PATH")]
    sources: Vec<OsString>,
}

enum LocalOutputMode {
    SingleFile(PathBuf),
    Stdout,
    SlicePrefix(String),
}

struct LocalPaxSink {
    mode: LocalOutputMode,
    writer: Option<Box<dyn Write + Send>>,
    verbose: u8,
    slice_bytes: u64,
}

impl LocalPaxSink {
    fn open(mode: LocalOutputMode, verbose: u8) -> Result<Self, CliError> {
        let writer: Option<Box<dyn Write + Send>> = match &mode {
            LocalOutputMode::SingleFile(path) => {
                let f = File::create(path)
                    .map_err(|e| CliError::runtime(format!("create {}: {e}", path.display())))?;
                Some(Box::new(BufWriter::with_capacity(256 * 1024, f)))
            }
            LocalOutputMode::Stdout => Some(Box::new(BufWriter::with_capacity(
                256 * 1024,
                io::stdout(),
            ))),
            LocalOutputMode::SlicePrefix(_) => None,
        };
        Ok(Self {
            mode,
            writer,
            verbose,
            slice_bytes: 0,
        })
    }
}

impl PaxSink for LocalPaxSink {
    fn begin_slice(&mut self, slice: u64) -> Result<(), String> {
        self.slice_bytes = 0;
        if let LocalOutputMode::SlicePrefix(ref prefix) = self.mode {
            let path = format!("{prefix}.{slice}.pax");
            let file = File::create(&path).map_err(|e| format!("create {path}: {e}"))?;
            self.writer = Some(Box::new(BufWriter::with_capacity(256 * 1024, file)));
        }
        Ok(())
    }

    fn write_chunk(&mut self, bytes: &[u8]) -> Result<(), String> {
        let Some(ref mut w) = self.writer else {
            return Err("output writer is not open".to_owned());
        };
        w.write_all(bytes)
            .map_err(|e| format!("write pax output: {e}"))?;
        self.slice_bytes = self
            .slice_bytes
            .saturating_add(u64::try_from(bytes.len()).expect("usize fits in u64"));
        Ok(())
    }

    fn end_slice(&mut self, slice: u64) -> Result<(), String> {
        match self.mode {
            LocalOutputMode::SlicePrefix(_) => {
                if let Some(mut w) = self.writer.take() {
                    w.flush()
                        .map_err(|e| format!("flush slice output: {e}"))?;
                }
            }
            LocalOutputMode::SingleFile(_) | LocalOutputMode::Stdout => {
                if let Some(ref mut w) = self.writer {
                    w.flush().map_err(|e| format!("flush output: {e}"))?;
                }
            }
        }
        if self.verbose > 0 {
            write_diagnostic(&format!(
                "mt-pax: slice {slice} complete: pax_bytes={}",
                self.slice_bytes
            ));
        }
        Ok(())
    }

    fn warn(&mut self, msg: &str) {
        write_diagnostic(&format!("mt-pax: warning: {msg}"));
    }
}

fn validate_cli(
    cli: &Cli,
) -> Result<(LocalOutputMode, neotape_pax::sparse::SparseOptions), CliError> {
    if cli.extract_opts.any_extract_only_set() {
        return Err(CliError::usage(
            "extraction policy options require --extract",
        ));
    }
    let sparse_opts = resolve_sparse_options(
        cli.extract_opts.sparse,
        cli.zero_as_sparse,
        cli.sparse_min_hole,
    )?;
    let has_plan = cli.plan.is_some();
    let has_sources = !cli.sources.is_empty();
    if has_plan && has_sources {
        return Err(CliError::usage(
            "positional sources cannot be used with --plan",
        ));
    }
    if !has_plan && !has_sources {
        return Err(CliError::usage(
            "at least one source path or --plan is required",
        ));
    }
    if !has_plan && cli.strict {
        return Err(CliError::usage("--strict requires --plan"));
    }
    if !has_plan && cli.slice_output_prefix.is_some() {
        return Err(CliError::usage("--slice-output-prefix requires --plan"));
    }

    let mode = if let Some(ref prefix) = cli.slice_output_prefix {
        LocalOutputMode::SlicePrefix(prefix.clone())
    } else {
        match cli.file.as_ref() {
            None => LocalOutputMode::Stdout,
            Some(p) if p.as_os_str() == "-" => LocalOutputMode::Stdout,
            Some(p) => LocalOutputMode::SingleFile(p.clone()),
        }
    };
    Ok((mode, sparse_opts))
}

fn validate_extract_cli(cli: &Cli) -> Result<(), CliError> {
    if cli.plan.is_some() {
        return Err(CliError::usage("--plan cannot be used with --extract"));
    }
    if cli.strict {
        return Err(CliError::usage("--strict cannot be used with --extract"));
    }
    if cli.slice_output_prefix.is_some() {
        return Err(CliError::usage(
            "--slice-output-prefix cannot be used with --extract",
        ));
    }
    if cli.one_file_system {
        return Err(CliError::usage(
            "--one-file-system cannot be used with --extract",
        ));
    }
    if cli.zero_as_sparse {
        return Err(CliError::usage(
            "--zero-as-sparse cannot be used with --extract",
        ));
    }
    if cli.sparse_min_hole.is_some() {
        return Err(CliError::usage(
            "--sparse-min-hole cannot be used with --extract",
        ));
    }
    if !cli.sources.is_empty() {
        return Err(CliError::usage(
            "positional source paths cannot be used with --extract",
        ));
    }
    Ok(())
}

fn run_extract(cli: &Cli) -> Result<u8, CliError> {
    validate_extract_cli(cli)?;
    // Open the input archive BEFORE creating target_dir so a typo in `-f` leaves no empty dir.
    let (mut input, total_bytes): (Box<dyn Read>, Option<u64>) = match cli.file.as_ref() {
        None => (Box::new(io::stdin().lock()), None),
        Some(p) if p.as_os_str() == "-" => (Box::new(io::stdin().lock()), None),
        Some(path) => {
            let f = File::open(path)
                .map_err(|e| CliError::runtime(format!("open {}: {e}", path.display())))?;
            let total = f
                .metadata()
                .ok()
                .filter(std::fs::Metadata::is_file)
                .map(|m| m.len())
                .filter(|&n| n > 0);
            (Box::new(f), total)
        }
    };

    let target_dir = cli
        .directory
        .as_ref()
        .map_or_else(|| PathBuf::from("."), PathBuf::from);
    let in_bytes = Arc::new(AtomicU64::new(0));
    let out_bytes = Arc::new(AtomicU64::new(0));
    let entries = Arc::new(AtomicU64::new(0));

    let mut ext_opts = cli.extract_opts.into_options(cli.verbose, "mt-pax");
    ext_opts.progress_bytes = Some(Arc::clone(&out_bytes));
    ext_opts.progress_entries = Some(Arc::clone(&entries));

    let mut extractor =
        PaxExtractor::open(&target_dir, ext_opts).map_err(|e| CliError::runtime(e.to_string()))?;

    let render_mode = resolve_progress_mode(cli.progress.into(), false);
    let p_in = Arc::clone(&in_bytes);
    let p_out = Arc::clone(&out_bytes);
    let p_ent = Arc::clone(&entries);
    let mut sampler = RateSampler::new();
    let mut progress = PeriodicProgress::start_if_enabled(render_mode, move || {
        let i = p_in.load(Ordering::Relaxed);
        let o = p_out.load(Ordering::Relaxed);
        let e = p_ent.load(Ordering::Relaxed);
        let rates = sampler.sample(i, o, e);
        let timing = format_total_and_timing(i, total_bytes, sampler.elapsed());
        write_progress_rendered(
            render_mode,
            &format!(
                "in {:>5}/s out {:>5}/s | {timing} | {} {}/s",
                humanize_bytes(rates.input_bps),
                humanize_bytes(rates.output_bps),
                count_rate(e),
                count_rate(rates.items_per_sec),
            ),
        );
    });

    let mut buf = vec![0u8; 256 * 1024];
    let mut loop_res: Result<(), CliError> = Ok(());
    loop {
        match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                in_bytes.fetch_add(u64::try_from(n).expect("usize fits u64"), Ordering::Relaxed);
                if let Err(e) = extractor.write_all(&buf[..n]) {
                    loop_res = Err(CliError::runtime(e.to_string()));
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                loop_res = Err(CliError::runtime(format!("read PAX input failed: {e}")));
                break;
            }
        }
    }

    if let Some(ref mut p) = progress {
        p.stop();
        finish_progress_line();
    }
    if let Err(err) = loop_res {
        // Finalize deferred directories even when extraction failed mid-stream.
        let _ = extractor.finish(true);
        return Err(err);
    }

    let summary = extractor
        .finish(false)
        .map_err(|e| CliError::runtime(e.to_string()))?;
    if !summary.saw_eoa && summary.entries_extracted > 0 {
        write_diagnostic(
            "mt-pax: note: input ended cleanly at entry boundary without 1024-byte tar EOA marker (normal for isolated non-final slice)",
        );
    }
    write_diagnostic(&format!(
        "mt-pax: extract complete: entries={} bytes={} warnings={} skipped={} errors={}",
        summary.entries_extracted,
        humanize_bytes(summary.bytes_written),
        summary.warnings,
        summary.skipped_entries,
        summary.errors
    ));
    Ok(if summary.errors > 0 {
        EXIT_ERROR
    } else {
        EXIT_OK
    })
}

fn run(cli: &Cli) -> Result<u8, CliError> {
    let _ = cli.completions;
    if cli.extract {
        return run_extract(cli);
    }
    let (mode, sparse) = validate_cli(cli)?;
    let stdout_output = matches!(mode, LocalOutputMode::Stdout);
    let render_mode = resolve_progress_mode(cli.progress.into(), stdout_output);
    // Only pre-scan regular plan files for % / ETA; never consume a pipe or FIFO before write_pax.
    let plan_totals = if render_mode != ProgressRenderMode::Disabled
        && let Some(ref plan_path) = cli.plan
        && std::fs::metadata(plan_path).is_ok_and(|m| m.is_file())
    {
        validate_and_summarize_plan(plan_path, cli.metadata_buffer_size)
            .ok()
            .map(|s| (s.total_apparent_bytes, s.total_slices))
    } else {
        None
    };
    let sink = LocalPaxSink::open(mode, cli.verbose)?;

    let opts = PaxWriterOptions {
        chdir: cli
            .directory
            .as_ref()
            .map(|d| d.as_os_str().as_bytes().to_vec()),
        plan_path: cli.plan.clone(),
        sources: cli.sources.clone(),
        first_slice: 1,
        strict: cli.strict,
        one_file_system: cli.one_file_system,
        sparse,
        io_threads: cli.io_threads,
        output_buffer_size: cli.output_buffer_size,
        buffer_waterline_pct: cli.buffer_waterline,
        metadata_buffer_size: cli.metadata_buffer_size,
        verbose: cli.verbose,
        log_label: "mt-pax".to_owned(),
    };

    let cwd = env::current_dir().map_err(|e| CliError::runtime(format!("current_dir: {e}")))?;
    let stats = Arc::new(PaxProgressState::default());
    let progress = start_pax_progress(Arc::clone(&stats), render_mode, plan_totals);

    let result = write_pax(&opts, &cwd, Box::new(sink), stats)
        .map_err(|e| CliError::runtime(e.to_string()));

    if let Some(mut p) = progress {
        p.stop();
        finish_progress_line();
    }

    let result = result?;
    write_diagnostic(&format!(
        "mt-pax: complete: slices={} entries={} input={} output={} warnings={} skipped={} blake3={}",
        result.slices_emitted,
        result.walked_entries,
        humanize_bytes(result.input_bytes),
        humanize_bytes(result.output_bytes),
        result.warning_count,
        result.skipped_entries,
        result.blake3_hex
    ));
    Ok(EXIT_OK)
}

fn main() -> ExitCode {
    if let Some(code) = handle_completions_if_requested::<Cli>("mt-pax") {
        return code;
    }
    let cli = Cli::parse();
    run_cli("mt-pax", || run(&cli))
}
