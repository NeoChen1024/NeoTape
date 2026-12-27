//! `neotape-extractor`: long-running server validating frames and reassembling or extracting `ch_content`.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{ArgAction, Parser};
use neotape_cli::{
    CliError, CliProgressMode, CliShell, EXIT_OK, ExtractCliArgs, handle_completions_if_requested,
    load_signature_policy, open_output_writer, run_cli,
};
use neotape_core::format::PayloadKind;
use neotape_media::socket::parse_endpoint;
use neotape_pax::extract::PaxExtractor;
use neotape_session::extractor::{ExtractorOptions, run_tcp_extractor};
use neotape_session::progress::{humanize_bytes, write_diagnostic};

#[derive(Debug, Parser)]
#[command(
    name = "neotape-extractor",
    version,
    about = "Listen for neotape-read connections, validate frames, and write or extract ch_content",
    after_help = "Examples:\n  neotape-extractor -l tcp://0.0.0.0:9001 --extract-dir /restore -k backup.pub --require-signed\n  neotape-extractor -l tcp://0.0.0.0:9001 -k backup.pub --require-signed | bsdtar -xpf - -C /restore\n  neotape-extractor -l unix:///tmp/ext.sock -o restored.img --catalog-output catalog.plan"
)]
struct Cli {
    /// Socket address to listen on (`tcp://host:port` or `unix:///path`).
    #[arg(
        short = 'l',
        long,
        value_name = "ADDR",
        required = true,
        help_heading = "Connection Options"
    )]
    listen: String,

    /// Output file path or `-` for stdout (raw stream mode).
    #[arg(
        short = 'o',
        long,
        value_name = "FILE|-",
        conflicts_with = "extract_dir",
        help_heading = "Output Options"
    )]
    output: Option<PathBuf>,

    /// Extract a verified `payload_pax` archive directly into this target directory.
    #[arg(
        long,
        value_name = "DIR",
        conflicts_with = "output",
        help_heading = "Output Options"
    )]
    extract_dir: Option<PathBuf>,

    /// Optional file to write verified leading `ch_catalog` bytes.
    #[arg(long, value_name = "FILE", help_heading = "Output Options")]
    catalog_output: Option<PathBuf>,

    #[command(flatten)]
    extract_opts: ExtractCliArgs,

    /// Trusted signify `.pub` key file (repeatable).
    #[arg(
        short = 'k',
        long = "verify-key",
        value_name = "FILE.pub",
        help_heading = "Signing & Verification"
    )]
    verify_keys: Vec<PathBuf>,

    /// Reject unsigned or untrusted frames (requires at least one --verify-key).
    #[arg(long, help_heading = "Signing & Verification")]
    require_signed: bool,

    /// Best-effort recovery: skip damaged frames and relax sequence continuity checks.
    #[arg(long, help_heading = "Recovery Options")]
    salvage: bool,

    /// Verbose extraction diagnostics on stderr (`-v` paths, `-vv` kind/mode/size/path).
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

    /// Enable internal protocol debug diagnostics.
    #[arg(long, help_heading = "Output & Diagnostics")]
    debug: bool,

    /// Print shell completion script (`bash`, `zsh`, or `fish`) to stdout and exit.
    #[arg(long, value_enum, value_name = "SHELL", help_heading = "Output & Diagnostics")]
    completions: Option<CliShell>,
}

fn run(cli: Cli) -> Result<u8, CliError> {
    let _ = cli.completions;
    let listen_addr = parse_endpoint(&cli.listen).map_err(|e| CliError::usage(e.to_string()))?;
    let sig_policy = load_signature_policy(&cli.verify_keys, cli.require_signed)?;
    if cli.extract_dir.is_none() && cli.extract_opts.any_set() {
        return Err(CliError::usage(
            "extraction policy options require --extract-dir",
        ));
    }

    let catalog_output: Option<Box<dyn Write>> = if let Some(ref cat_path) = cli.catalog_output {
        let f = File::create(cat_path).map_err(|e| {
            CliError::runtime(format!("open catalog output {}: {e}", cat_path.display()))
        })?;
        Some(Box::new(BufWriter::new(f)))
    } else {
        None
    };

    if let Some(ref target_dir) = cli.extract_dir {
        let ext_opts = cli
            .extract_opts
            .into_options(cli.verbose, "neotape-extractor");
        let mut pax_extractor =
            PaxExtractor::open(target_dir, ext_opts).map_err(|e| CliError::runtime(e.to_string()))?;
        write_diagnostic(&format!(
            "neotape-extractor: extracting payload_pax into {}",
            target_dir.display()
        ));
        let opts = ExtractorOptions {
            listen_address: listen_addr,
            listen_display: cli.listen,
            sig_policy,
            require_payload_kind: Some(PayloadKind::Pax),
            salvage: cli.salvage,
            progress_mode: cli.progress.into(),
            stdout_streams_text: false,
            debug: cli.debug,
        };
        let summary = run_tcp_extractor(opts, &mut pax_extractor, catalog_output)
            .map_err(|e| CliError::runtime(e.to_string()))?;
        let ext_sum = pax_extractor
            .finish(!summary.reached_archive_end)
            .map_err(|e| CliError::runtime(e.to_string()))?;
        let prefix = if summary.reached_archive_end {
            "restore finished at archive_end"
        } else {
            "salvage stopped before archive_end"
        };
        write_diagnostic(&format!(
            "neotape-extractor: {prefix}: processed_frames={} entries={} bytes={} warnings={} skipped={}",
            summary.processed_frames,
            ext_sum.entries_extracted,
            humanize_bytes(ext_sum.bytes_written),
            ext_sum.warnings,
            ext_sum.skipped_entries
        ));
        return Ok(EXIT_OK);
    }

    let mut output = open_output_writer(cli.output.as_deref())
        .map_err(|e| CliError::runtime(format!("open output failed: {e}")))?;
    if let Some(ref p) = cli.output
        && p.as_os_str() != "-"
    {
        write_diagnostic(&format!("neotape-extractor: writing to {}", p.display()));
    }

    let stdout_streams_text = cli
        .output
        .as_deref()
        .is_none_or(|p| p.as_os_str() == "-");
    let opts = ExtractorOptions {
        listen_address: listen_addr,
        listen_display: cli.listen,
        sig_policy,
        require_payload_kind: None,
        salvage: cli.salvage,
        progress_mode: cli.progress.into(),
        stdout_streams_text,
        debug: cli.debug,
    };

    let summary = run_tcp_extractor(opts, &mut *output, catalog_output)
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
    if let Some(code) = handle_completions_if_requested::<Cli>("neotape-extractor") {
        return code;
    }
    let cli = Cli::parse();
    run_cli("neotape-extractor", || run(cli))
}
