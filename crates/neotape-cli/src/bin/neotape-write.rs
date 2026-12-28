//! `neotape-write`: short-lived per-volume media writer client.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser};
use neotape_cli::{
    CliError, CliProgressMode, CliShell, EXIT_OK, EXIT_VOLUME_FULL,
    finalize_eject_after_completion, format_media_error_with_hint, handle_completions_if_requested,
    parse_block_size_kib_arg, parse_size_arg, run_cli,
};
use neotape_core::signature::{TrustedKeyRing, load_signify_public_key};
use neotape_core::validate::SignaturePolicy;
use neotape_media::null::NullDevice;
use neotape_media::scsi::DriveHardwareStatus;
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
                .map_err(|e| CliError::runtime(format_media_error_with_hint(&e, true)))?;
            tape.set_blocking()
                .map_err(|e| CliError::runtime(format_media_error_with_hint(&e, true)))?;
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
                .map_err(|e| CliError::runtime(format_media_error_with_hint(&e, false)))?;
            Ok((Box::new(spool), false))
        }
        MediaTarget::Null => Ok((Box::new(NullDevice::new()), false)),
    }
}

fn format_tape_hardware_notices(
    hw: DriveHardwareStatus,
    has_recovery_bundle: bool,
    debug: bool,
) -> Vec<String> {
    match hw {
        DriveHardwareStatus::Queried {
            compression,
            encryption,
        } => {
            let mut out = vec![format!(
                "neotape-write: tape drive status: compression={compression} encryption={encryption}"
            )];
            if hw.is_write_encryption_active() && has_recovery_bundle {
                out.push(
                    "neotape-write: notice: drive hardware encryption is active; the BOT recovery bundle will also be encrypted on tape (store encryption keys and unencrypted recovery tooling off tape)"
                        .to_owned(),
                );
            }
            out
        }
        DriveHardwareStatus::PermissionDenied => vec![
            "neotape-write: tape drive hardware status unavailable (SG_IO requires CAP_SYS_RAWIO)"
                .to_owned(),
        ],
        DriveHardwareStatus::Unsupported => {
            if debug {
                vec![
                    "neotape-write: tape drive hardware status unavailable (SG_IO unsupported on device)"
                        .to_owned(),
                ]
            } else {
                Vec::new()
            }
        }
    }
}

fn log_tape_hardware_status(dev: &dyn MediaDevice, has_recovery_bundle: bool, debug: bool) {
    let Some(hw) = dev.hardware_status() else {
        return;
    };
    for msg in format_tape_hardware_notices(hw, has_recovery_bundle, debug) {
        write_diagnostic(&msg);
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
            .map_err(|e| CliError::runtime(format_media_error_with_hint(&e, is_tape)))?;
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
                .map_err(|e| CliError::runtime(format_media_error_with_hint(&e, is_tape)))?;
        } else if !cli.mode.resume {
            device
                .rewind()
                .map_err(|e| CliError::runtime(format_media_error_with_hint(&e, is_tape)))?;
        }
    }

    match target {
        MediaTarget::Tape(_) => {
            log_tape_hardware_status(&*device, cli.recovery_bundle.is_some(), cli.debug);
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
    let (returned_sink, result) = write_volume(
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

    let final_code = complete_write_volume(
        &target.display_label(),
        &result,
        cli.eject,
        returned_sink,
    );
    Ok(final_code)
}

fn complete_write_volume(
    target_label: &str,
    result: &neotape_session::writer::WriteResult,
    eject_requested: bool,
    mut returned_sink: RecordSink,
) -> u8 {
    let base_code = if result.status == WriteStatus::VolumeFull {
        write_diagnostic(&format!(
            "neotape-write: volume capacity reached: target={target_label} committed_frames={}",
            result.frames
        ));
        EXIT_VOLUME_FULL
    } else {
        write_diagnostic(&format!(
            "neotape-write: archive complete: target={target_label} volume_frames={} final_global_seq={}",
            result.frames, result.final_global_seq
        ));
        EXIT_OK
    };

    let final_code = if eject_requested {
        finalize_eject_after_completion(
            "neotape-write",
            target_label,
            returned_sink.eject(),
            base_code,
        )
    } else {
        base_code
    };
    drop(returned_sink);
    final_code
}

fn main() -> ExitCode {
    if let Some(code) = handle_completions_if_requested::<Cli>("neotape-write") {
        return code;
    }
    let cli = Cli::parse();
    run_cli("neotape-write", || run(&cli))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use neotape_core::format::{
        ArchiveEndSideband, ChannelType, FLAG_END, FLAG_SIDEBAND, PayloadKind, build_record,
        chain_archive_digest_step, default_header_template,
    };
    use neotape_core::protocol::{Message, MessageType};
    use neotape_media::ioctl::{GMT_ONLINE, TapeStatus};
    use neotape_media::socket::{EndpointAddress, SocketListener};
    use neotape_media::tape::{MediaError, RecordEvent};
    use neotape_session::progress::ProgressMode;
    use tempfile::TempDir;

    #[derive(Debug)]
    struct MockEjectTape {
        full_after_records: Option<usize>,
        written_records: usize,
        fail_eject: bool,
        ejected: Arc<AtomicBool>,
    }

    impl MediaDevice for MockEjectTape {
        fn device_label(&self) -> &'static str {
            "mock-eject-tape"
        }
        fn read_record(&mut self) -> Result<RecordEvent, MediaError> {
            Ok(RecordEvent::End)
        }
        fn write_record(&mut self, _data: &[u8]) -> Result<(), MediaError> {
            if self
                .full_after_records
                .is_some_and(|lim| self.written_records >= lim)
            {
                return Err(MediaError::io(
                    "mock-eject-tape",
                    "write",
                    io::Error::from_raw_os_error(libc::ENOSPC),
                ));
            }
            self.written_records += 1;
            Ok(())
        }
        fn write_filemark(&mut self, _count: i32) -> Result<(), MediaError> {
            Ok(())
        }
        fn rewind(&mut self) -> Result<(), MediaError> {
            Ok(())
        }
        fn eject(&mut self) -> Result<(), MediaError> {
            self.ejected.store(true, Ordering::SeqCst);
            if self.fail_eject {
                Err(MediaError::io(
                    "mock-eject-tape",
                    "ioctl(MTOFFL)",
                    io::Error::from_raw_os_error(libc::EIO),
                ))
            } else {
                Ok(())
            }
        }
        fn space_to_eod(&mut self) -> Result<(), MediaError> {
            Ok(())
        }
        fn space_fwd_filemarks(&mut self, _count: i32) -> Result<(), MediaError> {
            Ok(())
        }
        fn space_back_filemarks(&mut self, _count: i32) -> Result<(), MediaError> {
            Ok(())
        }
        fn space_fwd_records(&mut self, _count: i32) -> Result<(), MediaError> {
            Ok(())
        }
        fn space_back_records(&mut self, _count: i32) -> Result<(), MediaError> {
            Ok(())
        }
        fn set_variable_block_mode(&mut self) -> Result<(), MediaError> {
            Ok(())
        }
        fn status(&self) -> Result<TapeStatus, MediaError> {
            Ok(TapeStatus {
                gstat: GMT_ONLINE,
                ..TapeStatus::default()
            })
        }
    }

    fn run_mock_write(full_after_records: Option<usize>, fail_eject: bool) -> (u8, bool) {
        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("eject.sock");
        let listener = SocketListener::bind(&EndpointAddress::Unix(sock.clone())).unwrap();

        let uid = [0x5Au8; 32];
        let mut h1 = default_header_template(
            PayloadKind::Raw,
            4,
            "eject-test".to_owned(),
            uid,
            [0u8; 32],
            1_718_400_000,
        );
        h1.slice_seq_num = 1;
        h1.global_frame_seq_num = 1;
        h1.channel_frame_seq_num = 1;
        h1.volume_seq_num = 1;
        h1.flags = FLAG_END;
        let (f1, lh1, _) =
            build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h1, b"frame-one", None).unwrap();
        let digest = chain_archive_digest_step(&[0u8; 32], &lh1);
        let mut h2 = h1;
        h2.channel_type = ChannelType::ArchiveEnd;
        h2.slice_seq_num = 0;
        h2.global_frame_seq_num = 2;
        h2.channel_frame_seq_num = 0;
        h2.flags = FLAG_END | FLAG_SIDEBAND;
        h2.sideband_data = ArchiveEndSideband {
            total_slices: 1,
            total_content_bytes: 9,
            archive_digest: digest,
        }
        .encode();
        let (f2, _, _) = build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h2, &[], None).unwrap();

        let server = thread::spawn(move || {
            let mut client = listener.accept().unwrap();
            let mut outbound = std::collections::VecDeque::from([
                Message::frame_record(f1),
                Message::tape_eof(),
                Message::frame_record(f2),
            ]);
            let mut credits = 0u32;
            while let Ok(Some(req)) = client.read_message() {
                if req.msg_type == MessageType::NextFrame {
                    credits += neotape_core::protocol::decode_next_frame(&req.payload).unwrap();
                    while credits > 0 {
                        let Some(msg) = outbound.pop_front() else {
                            break;
                        };
                        credits -= 1;
                        if client.write_message(&msg).is_err() {
                            return;
                        }
                    }
                }
            }
        });

        let stream = SocketStream::connect(&EndpointAddress::Unix(sock)).unwrap();
        let ejected = Arc::new(AtomicBool::new(false));
        let mock = MockEjectTape {
            full_after_records,
            written_records: 0,
            fail_eject,
            ejected: Arc::clone(&ejected),
        };
        let sink = RecordSink::new(Box::new(mock), true, None, 0).unwrap();
        let (returned_sink, result) = write_volume(
            stream,
            sink,
            WriteVolumeOptions {
                sig_policy: SignaturePolicy::IntegrityOnly,
                pinned_uid: None,
                buffer_capacity: 64 * 1024,
                resume_mode: false,
                before_first_write: None,
                progress_mode: ProgressMode::Never,
                total_bytes: None,
                debug: false,
            },
        )
        .unwrap();
        let code = complete_write_volume("mock-eject-tape", &result, true, returned_sink);
        server.join().unwrap();
        (code, ejected.load(Ordering::SeqCst))
    }

    #[test]
    fn write_volume_eject_exit_codes_0_3_4_and_7() {
        assert_eq!(run_mock_write(None, false), (0, true));
        assert_eq!(run_mock_write(None, true), (4, true));
        assert_eq!(run_mock_write(Some(1), false), (3, true));
        assert_eq!(run_mock_write(Some(1), true), (7, true));
    }

    #[test]
    fn tape_hardware_status_notices_cover_queried_encryption_bundle_eperm_and_unsupported() {
        use neotape_media::scsi::{
            CompressionStatus, DecryptionMode, EncryptionMode, EncryptionStatus,
        };

        let comp_on_enc_off = DriveHardwareStatus::Queried {
            compression: CompressionStatus::Enabled {
                algorithm: Some(0x01),
                capable: Some(true),
            },
            encryption: EncryptionStatus::Reported {
                encryption_mode: EncryptionMode::Disabled,
                decryption_mode: DecryptionMode::Disabled,
                algorithm_index: 0,
                key_instance_counter: 0,
            },
        };
        let notices_plain = format_tape_hardware_notices(comp_on_enc_off, true, false);
        assert_eq!(notices_plain.len(), 1);
        assert!(notices_plain[0].contains("compression=enabled (alg=0x01) encryption=disabled"));

        let enc_active = DriveHardwareStatus::Queried {
            compression: CompressionStatus::Disabled {
                capable: Some(true),
            },
            encryption: EncryptionStatus::Reported {
                encryption_mode: EncryptionMode::Encrypt,
                decryption_mode: DecryptionMode::Mixed,
                algorithm_index: 0x01,
                key_instance_counter: 4,
            },
        };
        let notices_enc_no_bundle = format_tape_hardware_notices(enc_active, false, false);
        assert_eq!(notices_enc_no_bundle.len(), 1);
        assert!(notices_enc_no_bundle[0].contains("encryption=encrypt (alg_idx=0x01, key_instance=4, decrypt=mixed)"));

        let notices_enc_bundle = format_tape_hardware_notices(enc_active, true, false);
        assert_eq!(notices_enc_bundle.len(), 2);
        assert!(notices_enc_bundle[1].contains("BOT recovery bundle will also be encrypted"));

        let denied = format_tape_hardware_notices(DriveHardwareStatus::PermissionDenied, false, false);
        assert_eq!(denied.len(), 1);
        assert!(denied[0].contains("CAP_SYS_RAWIO"));

        assert_eq!(
            format_tape_hardware_notices(DriveHardwareStatus::Unsupported, false, false),
            Vec::<String>::new()
        );
        assert_eq!(
            format_tape_hardware_notices(DriveHardwareStatus::Unsupported, false, true).len(),
            1
        );
    }
}
