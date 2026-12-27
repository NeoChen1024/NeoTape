//! `neotape-extractor`: long-running server validating frames and reassembling `ch_content`.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use neotape_cli::{
    CliError, CliProgressMode, EXIT_OK, load_signature_policy, open_output_writer, run_cli,
};
use neotape_media::socket::parse_endpoint;
use neotape_session::extractor::{ExtractorOptions, run_tcp_extractor};
use neotape_session::progress::write_diagnostic;

#[derive(Debug, Parser)]
#[command(
    name = "neotape-extractor",
    version,
    about = "Listen for neotape-read connections, validate frames, and write restored ch_content"
)]
struct Cli {
    /// Socket address to listen on (`tcp://host:port` or `unix:///path`).
    #[arg(short = 'l', long, value_name = "ADDR", required = true)]
    listen: String,

    /// Output file path or `-` for stdout.
    #[arg(short = 'o', long, value_name = "FILE|-")]
    output: Option<PathBuf>,

    /// Optional file to write verified leading `ch_catalog` bytes.
    #[arg(long, value_name = "FILE")]
    catalog_output: Option<PathBuf>,

    /// Trusted signify `.pub` key file (repeatable).
    #[arg(short = 'k', long = "verify-key", value_name = "FILE.pub")]
    verify_keys: Vec<PathBuf>,

    /// Reject unsigned or untrusted frames (requires at least one --verify-key).
    #[arg(long)]
    require_signed: bool,

    /// Best-effort recovery: skip damaged frames and relax sequence continuity checks.
    #[arg(long)]
    salvage: bool,

    /// Periodic 1-second progress display mode.
    #[arg(long, value_enum, default_value_t = CliProgressMode::Auto)]
    progress: CliProgressMode,

    /// Enable internal protocol debug diagnostics.
    #[arg(long)]
    debug: bool,
}

fn run(cli: Cli) -> Result<u8, CliError> {
    let listen_addr = parse_endpoint(&cli.listen).map_err(|e| CliError::usage(e.to_string()))?;
    let sig_policy = load_signature_policy(&cli.verify_keys, cli.require_signed)?;

    let output = open_output_writer(cli.output.as_deref())
        .map_err(|e| CliError::runtime(format!("open output failed: {e}")))?;
    if let Some(ref p) = cli.output
        && p.as_os_str() != "-"
    {
        write_diagnostic(&format!("neotape-extractor: writing to {}", p.display()));
    }

    let catalog_output: Option<Box<dyn Write>> = if let Some(ref cat_path) = cli.catalog_output {
        let f = File::create(cat_path).map_err(|e| {
            CliError::runtime(format!("open catalog output {}: {e}", cat_path.display()))
        })?;
        Some(Box::new(BufWriter::new(f)))
    } else {
        None
    };

    let stdout_streams_text = cli
        .output
        .as_deref()
        .is_none_or(|p| p.as_os_str() == "-");
    let opts = ExtractorOptions {
        listen_address: listen_addr,
        listen_display: cli.listen,
        sig_policy,
        salvage: cli.salvage,
        progress_mode: cli.progress.into(),
        stdout_streams_text,
        debug: cli.debug,
    };

    let summary = run_tcp_extractor(opts, output, catalog_output)
        .map_err(|e| CliError::runtime(e.to_string()))?;

    if summary.reached_archive_end {
        write_diagnostic(&format!(
            "neotape-extractor: restore finished at archive_end: processed_frames={}",
            summary.processed_frames
        ));
    } else {
        write_diagnostic(&format!(
            "neotape-extractor: salvage stopped before archive_end: processed_frames={}",
            summary.processed_frames
        ));
    }
    Ok(EXIT_OK)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    run_cli("neotape-extractor", || run(cli))
}
