//! `neotape-plan`: parallel streaming Plan v1 metadata generator.

use std::env;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use neotape_cli::{
    CliError, EXIT_OK, current_utc_seconds, parse_created_utc_cli, parse_size_arg, run_cli,
};
use neotape_core::common::{CREATED_UTC_UNSPECIFIED, escape_bytes_for_diagnostic};
use neotape_core::format::encode_archive_name;
use neotape_core::plan::DEFAULT_METADATA_BUFFER_BYTES;
use neotape_pax::planner::{
    DEFAULT_SLICE_SIZE_BYTES, PlanReporter, PlannerConfig, generate_plan,
};
use neotape_pax::walker::{ScannedEntry, display_path};
use neotape_session::progress::{humanize_bytes, write_diagnostic};

fn parse_slice_size(s: &str) -> Result<u64, String> {
    parse_size_arg(s, "slice size", 1, u64::MAX)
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

#[derive(Debug, Parser)]
#[command(
    name = "neotape-plan",
    version,
    about = "Scan source filesystem trees and emit a deterministic 1-based Plan v1 stream"
)]
struct Cli {
    /// Output Plan v1 file path or `-` for stdout.
    #[arg(short = 'o', long, value_name = "FILE|-", default_value = "-")]
    output: PathBuf,

    /// Optional UTF-8 archive label recorded as `/archive_name/` (max 63 bytes).
    #[arg(short = 'n', long, value_name = "NAME")]
    archive_name: Option<String>,

    /// Creation UTC timestamp recorded as `/created_utc/` (`EPOCH`, ISO-8601, or `none` to omit).
    #[arg(long, value_name = "TIME", value_parser = parse_created_utc_cli)]
    created_utc: Option<i64>,

    /// Change working directory before scanning (recorded verbatim as `/chdir/`).
    #[arg(short = 'C', long, value_name = "DIR")]
    directory: Option<OsString>,

    /// Target apparent byte size per slice (default `64G`).
    #[arg(
        long,
        value_name = "SIZE",
        default_value_t = DEFAULT_SLICE_SIZE_BYTES,
        value_parser = parse_slice_size
    )]
    slice_size: u64,

    /// Metadata memory budget per slice for intra-slice hardlink grouping (default `256M`).
    #[arg(
        long,
        value_name = "SIZE",
        default_value_t = DEFAULT_METADATA_BUFFER_BYTES,
        value_parser = parse_metadata_buffer_size
    )]
    metadata_buffer_size: usize,

    /// Compute and record full-file BLAKE3 digests for regular files.
    #[arg(long)]
    hash: bool,

    /// Stay on the source filesystem during directory traversal.
    #[arg(short = 'x', long)]
    one_file_system: bool,

    /// Number of parallel I/O worker threads for `lstat` and optional `--hash` (default `1`).
    #[arg(short = 'j', long, value_name = "N", default_value_t = 1, value_parser = parse_io_threads)]
    io_threads: usize,

    /// Print every planned entry to stderr.
    #[arg(short = 'v', long)]
    verbose: bool,

    /// Source file or directory paths to scan.
    #[arg(value_name = "PATH", required = true)]
    sources: Vec<OsString>,
}

struct CliPlanReporter;

impl PlanReporter for CliPlanReporter {
    fn warn(&mut self, msg: &str) {
        write_diagnostic(&format!("neotape-plan: warning: {msg}"));
    }

    fn slice_emitted(&mut self, slice_num: u64, entry_count: usize, apparent_bytes: u64) {
        write_diagnostic(&format!(
            "neotape-plan: slice: id={slice_num} entries={entry_count} size={}",
            humanize_bytes(apparent_bytes)
        ));
    }

    fn entry_emitted(&mut self, entry: &ScannedEntry) {
        write_diagnostic(&format!(
            "neotape-plan: entry: kind={} size={} uid={} user={} gid={} group={} path={}",
            char::from(entry.kind.as_byte()),
            humanize_bytes(entry.size),
            entry.uid,
            escape_bytes_for_diagnostic(&entry.uname),
            entry.gid,
            escape_bytes_for_diagnostic(&entry.gname),
            display_path(&entry.source_path)
        ));
    }
}

fn run(cli: &Cli) -> Result<u8, CliError> {
    if let Some(ref name) = cli.archive_name {
        if name.is_empty() {
            return Err(CliError::usage("--archive-name must not be empty"));
        }
        encode_archive_name(name).map_err(|e| CliError::usage(e.to_string()))?;
    }

    let created_utc = match cli.created_utc {
        Some(CREATED_UTC_UNSPECIFIED) => None,
        Some(ts) => Some(ts),
        None => Some(current_utc_seconds()),
    };

    let chdir = cli
        .directory
        .as_ref()
        .map(|d| d.as_os_str().as_bytes().to_vec());

    let cfg = PlannerConfig {
        archive_name: cli.archive_name.clone(),
        created_utc,
        chdir,
        sources: cli.sources.clone(),
        slice_size: cli.slice_size,
        metadata_buffer_size: cli.metadata_buffer_size,
        one_file_system: cli.one_file_system,
        hash_files: cli.hash,
        io_threads: cli.io_threads,
        verbose: cli.verbose,
    };

    let cwd = env::current_dir().map_err(|e| CliError::runtime(format!("current_dir: {e}")))?;
    let mut writer: Box<dyn Write> = if cli.output.as_os_str() == "-" {
        Box::new(BufWriter::with_capacity(256 * 1024, io::stdout().lock()))
    } else {
        let file = File::create(&cli.output)
            .map_err(|e| CliError::runtime(format!("create {}: {e}", cli.output.display())))?;
        Box::new(BufWriter::with_capacity(256 * 1024, file))
    };

    let mut reporter = CliPlanReporter;
    let summary = generate_plan(&cfg, &cwd, &mut writer, &mut reporter)
        .map_err(|e| CliError::runtime(e.to_string()))?;
    writer
        .flush()
        .map_err(|e| CliError::runtime(format!("flush {}: {e}", cli.output.display())))?;

    write_diagnostic(&format!(
        "neotape-plan: scan complete: entries={} total_size={} target_slice={} buffer_size={}",
        summary.total_entries,
        humanize_bytes(summary.total_apparent_bytes),
        humanize_bytes(cli.slice_size),
        humanize_bytes(u64::try_from(cli.metadata_buffer_size).expect("usize fits"))
    ));

    if !summary.slice_sizes.is_empty() {
        let min_sz = summary.slice_sizes.iter().copied().min().unwrap_or(0);
        let max_sz = summary.slice_sizes.iter().copied().max().unwrap_or(0);
        let sum_sz: u128 = summary.slice_sizes.iter().map(|&s| u128::from(s)).sum();
        let count = u128::try_from(summary.slice_sizes.len()).expect("fits");
        let avg_u64 = u64::try_from(sum_sz / count).unwrap_or(u64::MAX);
        write_diagnostic(&format!(
            "neotape-plan: slice summary: slices={} min={} avg={} max={}",
            summary.slice_sizes.len(),
            humanize_bytes(min_sz),
            humanize_bytes(avg_u64),
            humanize_bytes(max_sz),
        ));
    }

    Ok(EXIT_OK)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    run_cli("neotape-plan", || run(&cli))
}
