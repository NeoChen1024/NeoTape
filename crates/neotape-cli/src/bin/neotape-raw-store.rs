//! `neotape-raw-store`: serve an uninterpreted byte stream as `payload_raw` NeoTape frames.

use std::fs::File;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use clap::Parser;
use neotape_cli::{
    CliError, CliProgressMode, CliShell, EXIT_OK, SummaryOutputHandle, UidSalt,
    current_utc_seconds, handle_completions_if_requested, load_optional_signer,
    parse_block_size_kib_arg, parse_created_utc_cli, parse_uid_hex_arg, parse_uid_salt_arg,
    resolve_archive_uid, run_cli, validate_summary_output_path,
};
use neotape_core::common::hex_encode;
use neotape_core::format::{ARCHIVE_UID_SIZE, ArchiveUid, ChannelType, Hash, PayloadKind};
use neotape_core::protocol::MAX_REPLAY_WINDOW;
use neotape_core::summary::{ArchiveSummaryIdentity, ObservedFrame, SummaryTracker};
use neotape_media::socket::parse_endpoint;
use neotape_session::frame_builder::{FrameBuilder, FrameBuilderConfig};
use neotape_session::progress::{
    PeriodicProgress, ProgressRenderMode, RateSampler, TransferCounters, count_rate,
    fmt_seq_or_dash, format_total_and_timing, humanize_bytes, resolve_progress_mode,
    write_diagnostic, write_progress_rendered,
};
use neotape_session::volume_server::{
    AckCallback, VolumeQueueSender, VolumeServerOptions, run_volume_server,
};

fn parse_replay_window(s: &str) -> Result<u64, String> {
    neotape_core::common::parse_u64_range(s, "replay window", 1, MAX_REPLAY_WINDOW)
        .map_err(|e| e.to_string())
}

#[derive(Debug, Parser)]
#[command(
    name = "neotape-raw-store",
    version,
    about = "Pack a raw byte stream into payload_raw NeoTape frames and serve to neotape-write",
    after_help = "Examples:\n  neotape-raw-store -l tcp://0.0.0.0:9000 -i disk.img -n disk-backup -k backup.sec\n  zfs send pool/ds@snap | neotape-raw-store -l unix:///tmp/raw.sock -n zfs-snap"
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

    /// Input file path or `-` for stdin.
    #[arg(
        short = 'i',
        long,
        value_name = "FILE|-",
        default_value = "-",
        help_heading = "Input Options"
    )]
    input: PathBuf,

    /// NeoTape record block size (`4K` through `8M`).
    #[arg(
        short = 'b',
        long,
        value_name = "SIZE",
        default_value = "4M",
        value_parser = parse_block_size_kib_arg,
        help_heading = "Archive Options"
    )]
    block_size: u16,

    /// Human-readable UTF-8 archive label (max 63 bytes).
    #[arg(
        short = 'n',
        long,
        value_name = "NAME",
        default_value = "raw",
        help_heading = "Archive Options"
    )]
    archive_name: String,

    /// Creation UTC timestamp (`EPOCH`, `YYYY-MM-DDTHH:MM:SSZ`, or `none`).
    #[arg(
        long,
        value_name = "TIME",
        value_parser = parse_created_utc_cli,
        help_heading = "Archive Options"
    )]
    created_utc: Option<i64>,

    /// Explicit 32-byte `archive_uid` (64 lowercase hex characters; conflicts with --uid-salt).
    #[arg(
        long,
        value_name = "HEX64",
        value_parser = parse_uid_hex_arg,
        conflicts_with = "uid_salt",
        help_heading = "Archive Options"
    )]
    archive_uid: Option<ArchiveUid>,

    /// Deterministic salt for `archive_uid` derivation (`hex:<HEX>` or raw UTF-8).
    #[arg(
        long,
        value_name = "STR",
        value_parser = parse_uid_salt_arg,
        help_heading = "Archive Options"
    )]
    uid_salt: Option<UidSalt>,

    /// Optional parent `base_archive_uid` (64 lowercase hex characters) for dependent streams.
    #[arg(
        long,
        value_name = "HEX64",
        value_parser = parse_uid_hex_arg,
        help_heading = "Archive Options"
    )]
    base_archive_uid: Option<ArchiveUid>,

    /// Retained unacknowledged frames for multi-volume replay (`1..=1024`).
    #[arg(
        long,
        value_name = "N",
        default_value_t = 256,
        value_parser = parse_replay_window,
        help_heading = "Performance & Buffers"
    )]
    replay_window: u64,

    /// Signify `.sec` key file to sign every frame and authenticate to writers.
    #[arg(
        short = 'k',
        long,
        value_name = "FILE.sec",
        help_heading = "Signing & Verification"
    )]
    sign_key: Option<PathBuf>,

    /// Passphrase file unlocking an encrypted `--sign-key`.
    #[arg(long, value_name = "FILE", help_heading = "Signing & Verification")]
    sign_passphrase_file: Option<PathBuf>,

    /// Write an off-media `neotape-summary/1` JSON report atomically on completion.
    #[arg(long, value_name = "FILE", help_heading = "Output & Diagnostics")]
    summary_output: Option<PathBuf>,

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

fn start_raw_store_progress(
    counters: Arc<TransferCounters>,
    render_mode: ProgressRenderMode,
    total_bytes: Option<u64>,
) -> Option<PeriodicProgress> {
    let mut sampler = RateSampler::new();
    PeriodicProgress::start_if_enabled(render_mode, move || {
        let input = counters.input_bytes.load(Ordering::Relaxed);
        let output = counters.output_bytes.load(Ordering::Relaxed);
        let sent_payload = counters.payload_bytes.load(Ordering::Relaxed);
        let frames = counters.items.load(Ordering::Relaxed);
        let vol = counters.volume.load(Ordering::Relaxed);
        let gseq = counters.frame.load(Ordering::Relaxed);
        let rates = sampler.sample(input, output, frames);
        let done = if total_bytes.is_some() {
            sent_payload
        } else {
            output
        };
        let timing = format_total_and_timing(done, total_bytes, sampler.elapsed());
        write_progress_rendered(
            render_mode,
            &format!(
                "in {:>5}/s out {:>5}/s | {timing} | v{} f{} {}/s",
                humanize_bytes(rates.input_bps),
                humanize_bytes(rates.output_bps),
                fmt_seq_or_dash(vol),
                fmt_seq_or_dash(gseq),
                count_rate(rates.items_per_sec),
            ),
        );
    })
}

fn produce_raw_stream(
    mut input: Box<dyn Read + Send>,
    cfg: FrameBuilderConfig,
    queue: &VolumeQueueSender,
    counters: &TransferCounters,
) -> Result<(), String> {
    let mut builder = FrameBuilder::new(cfg).map_err(|e| e.to_string())?;
    builder.begin_content_slice(1).map_err(|e| e.to_string())?;

    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("read input failed: {e}")),
        };
        counters
            .input_bytes
            .fetch_add(u64::try_from(n).expect("usize fits in u64"), Ordering::Relaxed);
        let frames = builder.feed(&buf[..n]).map_err(|e| e.to_string())?;
        for frame in frames {
            queue.send_frame(frame)?;
        }
    }

    let last_content = builder.finish_stream().map_err(|e| e.to_string())?;
    queue.send_frame(last_content)?;
    queue.send_tape_eof()?;
    let end_frame = builder.build_archive_end().map_err(|e| e.to_string())?;
    queue.send_frame(end_frame)?;
    Ok(())
}

struct RawSummaryAcc {
    tracker: SummaryTracker,
    end_totals: Option<(u64, u64, Hash)>,
}

fn build_raw_summary_hook(
    summary_path: Option<&PathBuf>,
    identity: ArchiveSummaryIdentity,
) -> (Option<Arc<Mutex<RawSummaryAcc>>>, Option<AckCallback>) {
    if summary_path.is_none() {
        return (None, None);
    }
    let acc = Arc::new(Mutex::new(RawSummaryAcc {
        tracker: SummaryTracker::new("raw-store", identity),
        end_totals: None,
    }));
    let acc_cb = Arc::clone(&acc);
    let cb: AckCallback = Box::new(move |meta, volume_seq| {
        let mut guard = acc_cb.lock().expect("summary lock");
        guard.tracker.observe_frame(ObservedFrame {
            volume_seq,
            media_file_num: None,
            global_seq: meta.global_frame_seq_num,
            slice_seq: meta.slice_seq_num,
            channel_type: meta.channel_type,
            payload_bytes: u64::from(meta.payload_size),
            record_bytes: u64::from(meta.record_size),
            is_replay: false,
        });
        if meta.channel_type == ChannelType::ArchiveEnd {
            guard.end_totals = Some((
                meta.total_slices,
                meta.content_bytes_after,
                meta.archive_digest_after,
            ));
        }
        Ok(())
    });
    (Some(acc), Some(cb))
}

fn finalize_raw_summary(
    handle: Option<SummaryOutputHandle>,
    acc: Option<Arc<Mutex<RawSummaryAcc>>>,
) -> Result<(), CliError> {
    let (Some(handle), Some(acc)) = (handle, acc) else {
        return Ok(());
    };
    let acc = Arc::try_unwrap(acc)
        .map_err(|_| CliError::runtime("internal error: summary tracker still held"))?
        .into_inner()
        .expect("summary lock");
    let (total_slices, total_content_bytes, archive_digest) = acc
        .end_totals
        .ok_or_else(|| CliError::runtime("archive_end ACK missing for summary report"))?;
    let report = acc
        .tracker
        .finish(total_slices, total_content_bytes, archive_digest)
        .map_err(CliError::runtime)?;
    let display_path = handle.path().display().to_string();
    handle.finish(&report, true)?;
    write_diagnostic(&format!(
        "neotape-raw-store: wrote summary report {display_path}"
    ));
    Ok(())
}

fn open_raw_input(
    path: &std::path::Path,
    render_mode: ProgressRenderMode,
) -> Result<(Box<dyn Read + Send>, Option<u64>), CliError> {
    if path.as_os_str() == "-" {
        return Ok((Box::new(io::stdin()), None));
    }
    let f = File::open(path)
        .map_err(|e| CliError::runtime(format!("open {}: {e}", path.display())))?;
    let total = if render_mode == ProgressRenderMode::Disabled {
        None
    } else {
        f.metadata()
            .ok()
            .filter(std::fs::Metadata::is_file)
            .map(|m| m.len())
            .filter(|&len| len > 0)
    };
    Ok((Box::new(f), total))
}

fn run(cli: Cli) -> Result<u8, CliError> {
    let _ = cli.completions;
    validate_summary_output_path(cli.summary_output.as_deref())?;
    let listen_addr = parse_endpoint(&cli.listen).map_err(|e| CliError::usage(e.to_string()))?;
    let summary_handle = SummaryOutputHandle::open(cli.summary_output.as_deref())?;
    let signer = load_optional_signer(
        cli.sign_key.as_deref(),
        cli.sign_passphrase_file.as_deref(),
    )?;
    let created_utc = cli.created_utc.unwrap_or_else(current_utc_seconds);
    let base_uid = cli.base_archive_uid.unwrap_or([0u8; ARCHIVE_UID_SIZE]);
    let archive_uid = resolve_archive_uid(
        cli.archive_uid,
        cli.uid_salt.as_ref().map(UidSalt::as_bytes),
        PayloadKind::Raw,
        cli.block_size,
        &cli.archive_name,
        &base_uid,
        created_utc,
    )?;

    let render_mode = resolve_progress_mode(cli.progress.into(), false);
    let (input, total_bytes) = open_raw_input(&cli.input, render_mode)?;

    let sign_key_id = signer.as_ref().map(|s| s.key_id);
    let is_signed = signer.is_some();
    let summary_identity = ArchiveSummaryIdentity {
        archive_uid,
        base_archive_uid: base_uid,
        archive_name: cli.archive_name.clone(),
        created_utc,
        payload_kind: PayloadKind::Raw,
        volume_block_size_kib: cli.block_size,
        sign_key_id,
        plan_blake3: None,
    };
    let (summary_acc, on_ack) =
        build_raw_summary_hook(cli.summary_output.as_ref(), summary_identity);

    let fb_cfg = FrameBuilderConfig {
        payload_kind: PayloadKind::Raw,
        volume_block_size_kib: cli.block_size,
        archive_name: cli.archive_name,
        archive_uid,
        base_archive_uid: base_uid,
        created_utc,
        signed: is_signed,
        first_global_seq: 1,
        initial_content_bytes: 0,
        initial_archive_digest: [0u8; 32],
    };

    write_diagnostic(&format!(
        "neotape-raw-store: archive_uid={}",
        hex_encode(&archive_uid)
    ));

    let counters = Arc::new(TransferCounters::default());
    let server_opts = VolumeServerOptions {
        listen_address: listen_addr,
        listen_display: cli.listen,
        log_label: "neotape-raw-store".to_owned(),
        archive_uid,
        volume_block_size_kib: cli.block_size,
        replay_window: cli.replay_window,
        queue_capacity: 16,
        first_global_seq: 1,
        initial_volume_seq_num: 1,
        frame_signer: signer,
        on_ack,
        progress_counters: Some(Arc::clone(&counters)),
        debug: cli.debug,
    };

    let mut progress = start_raw_store_progress(Arc::clone(&counters), render_mode, total_bytes);
    let prod_counters = Arc::clone(&counters);
    let summary = run_volume_server(server_opts, move |queue| {
        produce_raw_stream(input, fb_cfg, &queue, &prod_counters)
    })
    .map_err(|e| CliError::runtime(e.to_string()))?;
    if let Some(ref mut p) = progress {
        p.stop();
    }
    write_diagnostic(&format!(
        "neotape-raw-store: archive complete: volumes={} committed_frames={} frame_transmissions={} connections={} uncommitted_disconnects={}",
        summary.committed_volumes,
        summary.committed_frames,
        summary.frame_transmissions,
        summary.connections,
        summary.uncommitted_disconnects
    ));
    finalize_raw_summary(summary_handle, summary_acc)?;
    Ok(EXIT_OK)
}

fn main() -> ExitCode {
    if let Some(code) = handle_completions_if_requested::<Cli>("neotape-raw-store") {
        return code;
    }
    let cli = Cli::parse();
    run_cli("neotape-raw-store", || run(cli))
}
