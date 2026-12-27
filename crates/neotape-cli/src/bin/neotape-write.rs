//! `neotape-write`: short-lived per-volume media writer client.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser};
use neotape_cli::{
    CliError, CliProgressMode, CliShell, EXIT_OK, EXIT_VOLUME_FULL, format_media_error_with_hint,
    handle_completions_if_requested, parse_block_size_kib_arg, parse_size_arg, run_cli,
};
use neotape_core::signature::{TrustedKeyRing, load_signify_public_key};
use neotape_core::validate::SignaturePolicy;
use neotape_media::null::NullDevice;
use neotape_media::socket::{SocketStream, parse_endpoint};
use neotape_media::spool::SpoolWriter;
use neotape_media::tape::{LinuxTapeDevice, MediaDevice, MediaTarget};
use neotape_session::progress::write_diagnostic;
use neotape_session::writer::{
    BeforeFirstWrite, RecordSink, WriteStatus, WriteVolumeOptions, authenticate_source_server,
    verify_spool_resume_position, verify_tape_resume_position, write_volume,
};

const DEFAULT_RECOVERY_BUNDLE_BLOCK_SIZE_KIB: u16 = 256;
const MIN_OUTPUT_BUFFER_SIZE: usize = 8 * 1024 * 1024;

fn parse_output_buffer_size(s: &str) -> Result<usize, String> {
    let bytes = parse_size_arg(
        s,
        "output buffer size",
        u64::try_from(MIN_OUTPUT_BUFFER_SIZE).expect("fits"),
        u64::try_from(usize::MAX).unwrap_or(u64::MAX),
    )?;
    usize::try_from(bytes).map_err(|_| "output buffer size out of range".to_owned())
}

fn parse_max_volume_bytes(s: &str) -> Result<u64, String> {
    parse_size_arg(s, "max volume bytes", 1, u64::MAX)
}

#[derive(Debug, Args)]
#[group(required = true, multiple = false)]
struct TargetArgs {
    /// Linux tape device path (for example /dev/nst0).
    #[arg(long, value_name = "DEV", help_heading = "Media Options")]
    tape: Option<PathBuf>,
    /// Spool directory path.
    #[arg(long, value_name = "DIR", help_heading = "Media Options")]
    spool: Option<PathBuf>,
    /// Discard frames after validation without writing media.
    #[arg(long, help_heading = "Media Options")]
    null: bool,
}

impl TargetArgs {
    fn clone_target(&self) -> MediaTarget {
        if self.null {
            MediaTarget::Null
        } else if let Some(ref p) = self.tape {
            MediaTarget::Tape(p.clone())
        } else if let Some(ref p) = self.spool {
            MediaTarget::Spool(p.clone())
        } else {
            unreachable!("clap group guarantees exactly one target")
        }
    }
}

#[derive(Debug, Args)]
#[group(required = false, multiple = false)]
struct PositionMode {
    /// Rewind to BOT and overwrite existing media.
    #[arg(long, help_heading = "Media Options")]
    erase: bool,
    /// Space to end of data and append after existing archives.
    #[arg(long, help_heading = "Media Options")]
    append: bool,
    /// Write from the current medium position to resume an interrupted archive.
    #[arg(long, help_heading = "Media Options")]
    resume: bool,
}

#[derive(Debug, Parser)]
#[command(
    name = "neotape-write",
    version,
    about = "Receive NeoTape frames from neotape-archiver or neotape-raw-store and write one volume",
    after_help = "Examples:\n  neotape-write -c tcp://127.0.0.1:9000 --tape /dev/nst0 -k backup.pub --eject\n  neotape-write -c unix:///tmp/nt.sock --spool ./vol1 --max-volume-bytes 4G\n  neotape-write -c tcp://host:9000 --tape /dev/nst0 --erase --recovery-bundle bot.tar"
)]
struct Cli {
    /// Archiver or raw-store socket address (`tcp://host:port` or `unix:///path`).
    #[arg(
        short = 'c',
        long,
        value_name = "ADDR",
        required = true,
        help_heading = "Connection Options"
    )]
    connect: String,

    #[command(flatten)]
    target: TargetArgs,

    #[command(flatten)]
    mode: PositionMode,

    /// Rewind and eject the tape cartridge after a completed or full volume (`--tape` only).
    #[arg(long, help_heading = "Media Options")]
    eject: bool,

    /// Skip the media resume position check (requires --resume).
    #[arg(long, help_heading = "Media Options")]
    skip_position_check: bool,

    /// Plain POSIX tar recovery bundle to write at BOT ahead of the archive.
    #[arg(long, value_name = "FILE.tar", help_heading = "Recovery Bundle")]
    recovery_bundle: Option<PathBuf>,

    /// Physical record size for tape recovery bundles (`4K` through `8M`, default `256K`).
    #[arg(
        long,
        value_name = "SIZE",
        value_parser = parse_block_size_kib_arg,
        help_heading = "Recovery Bundle"
    )]
    recovery_bundle_block_size: Option<u16>,

    /// Output buffer capacity (minimum `8M`).
    #[arg(
        short = 'B',
        long,
        value_name = "SIZE",
        default_value = "256M",
        value_parser = parse_output_buffer_size,
        help_heading = "Performance & Buffers"
    )]
    output_buffer_size: usize,

    /// Software capacity limit per volume (exits with status 3 when reached).
    #[arg(
        long,
        value_name = "SIZE",
        value_parser = parse_max_volume_bytes,
        help_heading = "Performance & Buffers"
    )]
    max_volume_bytes: Option<u64>,

    /// Trusted signify `.pub` key (repeatable; enables challenge-response auth and requires signed frames).
    #[arg(
        short = 'k',
        long = "verify-key",
        value_name = "FILE.pub",
        help_heading = "Signing & Verification"
    )]
    verify_keys: Vec<PathBuf>,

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

fn validate_cli_semantics(cli: &Cli, target: &MediaTarget) -> Result<(), CliError> {
    if cli.eject && !matches!(target, MediaTarget::Tape(_)) {
        return Err(CliError::usage("--eject is only valid with --tape"));
    }
    if cli.skip_position_check && !cli.mode.resume {
        return Err(CliError::usage("--skip-position-check requires --resume"));
    }
    if (cli.mode.append || cli.mode.resume) && cli.recovery_bundle.is_some() {
        return Err(CliError::usage(
            "--recovery-bundle cannot be used with --append or --resume",
        ));
    }
    if matches!(target, MediaTarget::Null) {
        if cli.mode.erase || cli.mode.append || cli.mode.resume {
            return Err(CliError::usage(
                "--erase, --append, and --resume are not valid with --null",
            ));
        }
        if cli.recovery_bundle.is_some() {
            return Err(CliError::usage(
                "--recovery-bundle is not valid with --null",
            ));
        }
    }
    if cli.recovery_bundle_block_size.is_some() && cli.recovery_bundle.is_none() {
        return Err(CliError::usage(
            "--recovery-bundle-block-size requires --recovery-bundle",
        ));
    }
    if cli.recovery_bundle_block_size.is_some() && !matches!(target, MediaTarget::Tape(_)) {
        return Err(CliError::usage(
            "--recovery-bundle-block-size is only valid with --tape",
        ));
    }
    if let Some(ref bundle) = cli.recovery_bundle {
        let meta = fs::metadata(bundle).map_err(|e| {
            CliError::usage(format!("cannot stat recovery bundle {}: {e}", bundle.display()))
        })?;
        if !meta.is_file() {
            return Err(CliError::usage(format!(
                "recovery bundle is not a regular file: {}",
                bundle.display()
            )));
        }
        if meta.len() == 0 {
            return Err(CliError::usage("recovery bundle must not be empty"));
        }
    }
    Ok(())
}

fn install_spool_recovery_bundle(root: &Path, source: &Path) -> Result<u64, CliError> {
    fs::create_dir_all(root)
        .map_err(|e| CliError::runtime(format!("create spool {}: {e}", root.display())))?;
    let dest = root.join("RECOVERY.TAR");
    let tmp = root.join("RECOVERY.TMP");
    let _ = fs::remove_file(&tmp);
    let copied = fs::copy(source, &tmp)
        .map_err(|e| CliError::runtime(format!("copy recovery bundle: {e}")))?;
    if let Err(e) = fs::rename(&tmp, &dest) {
        let _ = fs::remove_file(&tmp);
        return Err(CliError::runtime(format!("install recovery bundle: {e}")));
    }
    write_diagnostic(&format!(
        "neotape-write: installed recovery bundle {} ({copied} bytes)",
        dest.display()
    ));
    Ok(copied)
}

fn write_tape_recovery_bundle(
    dev: &mut dyn MediaDevice,
    source: &Path,
    record_size: usize,
) -> Result<u64, CliError> {
    let mut input = File::open(source).map_err(|e| {
        CliError::runtime(format!("cannot open recovery bundle {}: {e}", source.display()))
    })?;
    let mut record = vec![0u8; record_size];
    let mut source_bytes = 0u64;
    let mut record_count = 0u64;
    loop {
        record.fill(0);
        let mut got = 0usize;
        while got < record_size {
            match input.read(&mut record[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    return Err(CliError::runtime(format!(
                        "read recovery bundle failed: {e}"
                    )));
                }
            }
        }
        if got == 0 {
            break;
        }
        source_bytes += u64::try_from(got).expect("usize fits in u64");
        dev.write_record(&record)
            .map_err(|e| CliError::runtime(e.to_string()))?;
        record_count += 1;
        if got < record_size {
            break;
        }
    }
    dev.write_filemark(1)
        .map_err(|e| CliError::runtime(e.to_string()))?;
    write_diagnostic(&format!(
        "neotape-write: wrote recovery bundle {} ({source_bytes} source bytes, {record_count} tape records of {record_size} bytes)",
        source.display()
    ));
    Ok(record_count * u64::try_from(record_size).expect("usize fits in u64"))
}

fn open_target_device(
    target: &MediaTarget,
    cli: &Cli,
) -> Result<(Box<dyn MediaDevice>, bool), CliError> {
    match target {
        MediaTarget::Tape(path) => {
            let mut tape = LinuxTapeDevice::open(path, true)
                .map_err(|e| CliError::runtime(format_media_error_with_hint(&e)))?;
            tape.set_blocking()
                .map_err(|e| CliError::runtime(format_media_error_with_hint(&e)))?;
            if let Err(err) = tape.set_variable_block_mode() {
                write_diagnostic(&format!(
                    "neotape-write: warning: variable block mode unavailable: {err}"
                ));
            }
            Ok((Box::new(tape), true))
        }
        MediaTarget::Spool(root) => {
            let bundle_dest = root.join("RECOVERY.TAR");
            if !cli.mode.erase && !cli.mode.append && !cli.mode.resume && bundle_dest.exists() {
                return Err(CliError::runtime(
                    "spool appears to contain a recovery bundle (hint: pass --erase to overwrite or --append to write after existing data)",
                ));
            }
            let spool = SpoolWriter::open(root)
                .map_err(|e| CliError::runtime(format_media_error_with_hint(&e)))?;
            Ok((Box::new(spool), false))
        }
        MediaTarget::Null => Ok((Box::new(NullDevice::new()), false)),
    }
}

fn prepare_target_sink(
    target: &MediaTarget,
    cli: &Cli,
) -> Result<(RecordSink, Option<BeforeFirstWrite>), CliError> {
    let mut recovery_bundle_bytes = 0u64;
    let (mut device, is_tape) = open_target_device(target, cli)?;

    // Refuse to overwrite existing content unless --erase, --append, or --resume was requested.
    if !matches!(target, MediaTarget::Null)
        && !cli.mode.erase
        && !cli.mode.append
        && !cli.mode.resume
    {
        let st = device
            .status()
            .map_err(|e| CliError::runtime(format_media_error_with_hint(&e)))?;
        if !st.bot() {
            return Err(CliError::runtime(
                "medium is not at BOT (hint: pass --erase to rewind and overwrite, --append to space to EOD, or --resume to continue from this position)",
            ));
        }
        if !st.eod() {
            return Err(CliError::runtime(
                "medium appears to contain data (hint: pass --erase to overwrite from BOT or --append to write after existing archives)",
            ));
        }
    }

    if !matches!(target, MediaTarget::Null) {
        if cli.mode.append {
            device
                .space_to_eod()
                .map_err(|e| CliError::runtime(format_media_error_with_hint(&e)))?;
        } else if !cli.mode.resume {
            device
                .rewind()
                .map_err(|e| CliError::runtime(format_media_error_with_hint(&e)))?;
        }
    }

    match target {
        MediaTarget::Tape(_) => {
            if let Some(ref bundle) = cli.recovery_bundle {
                let kib = cli
                    .recovery_bundle_block_size
                    .unwrap_or(DEFAULT_RECOVERY_BUNDLE_BLOCK_SIZE_KIB);
                recovery_bundle_bytes =
                    write_tape_recovery_bundle(&mut *device, bundle, usize::from(kib) * 1024)?;
            }
        }
        MediaTarget::Spool(root) => {
            if let Some(ref bundle) = cli.recovery_bundle {
                recovery_bundle_bytes = install_spool_recovery_bundle(root, bundle)?;
            } else if cli.mode.erase {
                let stale = root.join("RECOVERY.TAR");
                if stale.exists() {
                    fs::remove_file(&stale).map_err(|e| {
                        CliError::runtime(format!("remove stale recovery bundle: {e}"))
                    })?;
                }
            }
        }
        MediaTarget::Null => {}
    }

    let sink = RecordSink::new(device, is_tape, cli.max_volume_bytes, recovery_bundle_bytes)
        .map_err(|e| CliError::runtime(e.to_string()))?;

    let before_first_write: Option<BeforeFirstWrite> =
        if cli.mode.resume && !cli.skip_position_check {
            match target {
                MediaTarget::Tape(_) => Some(Box::new(|hdr, dev| {
                    verify_tape_resume_position(dev, hdr)
                })),
                MediaTarget::Spool(root) => {
                    let root_clone = root.clone();
                    Some(Box::new(move |hdr, _dev| {
                        verify_spool_resume_position(&root_clone, hdr)
                    }))
                }
                MediaTarget::Null => None,
            }
        } else {
            None
        };

    Ok((sink, before_first_write))
}

fn run(cli: &Cli) -> Result<u8, CliError> {
    let target = cli.target.clone_target();
    validate_cli_semantics(cli, &target)?;

    let connect_addr = parse_endpoint(&cli.connect).map_err(|e| CliError::usage(e.to_string()))?;

    // Load trusted keys before connecting or touching media.
    let mut keyring = TrustedKeyRing::new();
    for path in &cli.verify_keys {
        let key = load_signify_public_key(path)
            .map_err(|e| CliError::runtime(format!("load verify key {}: {e}", path.display())))?;
        keyring
            .insert(key)
            .map_err(|e| CliError::runtime(format!("load verify key {}: {e}", path.display())))?;
    }

    let mut stream =
        SocketStream::connect(&connect_addr).map_err(|e| CliError::runtime(e.to_string()))?;
    let (sig_policy, pinned_uid) = if keyring.is_empty() {
        (SignaturePolicy::IntegrityOnly, None)
    } else {
        let uid = authenticate_source_server(&mut stream, &keyring)
            .map_err(|e| CliError::runtime(e.to_string()))?;
        (SignaturePolicy::RequireSigned(keyring), Some(uid))
    };

    let _ = cli.completions;
    let (sink, before_first_write) = prepare_target_sink(&target, cli)?;
    let (mut returned_sink, result) = write_volume(
        stream,
        sink,
        WriteVolumeOptions {
            sig_policy,
            pinned_uid,
            buffer_capacity: cli.output_buffer_size,
            resume_mode: cli.mode.resume,
            before_first_write,
            progress_mode: cli.progress.into(),
            total_bytes: cli.max_volume_bytes,
            debug: cli.debug,
        },
    )
    .map_err(|e| CliError::runtime(e.to_string()))?;

    if cli.eject {
        returned_sink
            .eject()
            .map_err(|e| CliError::runtime(format_media_error_with_hint(&e)))?;
        write_diagnostic(&format!(
            "neotape-write: ejected {}",
            target.display_label()
        ));
    }
    drop(returned_sink);

    if result.status == WriteStatus::VolumeFull {
        write_diagnostic(&format!(
            "neotape-write: volume capacity reached: target={} committed_frames={}",
            target.display_label(),
            result.frames
        ));
        return Ok(EXIT_VOLUME_FULL);
    }

    write_diagnostic(&format!(
        "neotape-write: archive complete: target={} volume_frames={} final_global_seq={}",
        target.display_label(),
        result.frames,
        result.final_global_seq
    ));
    Ok(EXIT_OK)
}

fn main() -> ExitCode {
    if let Some(code) = handle_completions_if_requested::<Cli>("neotape-write") {
        return code;
    }
    let cli = Cli::parse();
    run_cli("neotape-write", || run(&cli))
}
