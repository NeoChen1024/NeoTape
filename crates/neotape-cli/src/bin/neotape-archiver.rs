//! `neotape-archiver`: long-running multi-volume PAX archive server (`payload_pax`).

use std::env;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use clap::{ArgAction, Parser, ValueEnum};
use neotape_cli::{
    CliError, CliProgressMode, CliShell, EXIT_OK, SummaryOutputHandle, UidSalt,
    current_utc_seconds, effective_flushed_apparent_bytes, handle_completions_if_requested,
    load_optional_signer, parse_block_size_kib_arg, parse_created_utc_cli, parse_size_arg,
    parse_sparse_min_hole, parse_uid_hex_arg, parse_uid_salt_arg, resolve_archive_uid,
    resolve_sparse_options, run_cli, validate_summary_output_path,
};
use neotape_core::common::{
    CREATED_UTC_UNSPECIFIED, escape_bytes_for_diagnostic, format_utc_iso8601, hex_encode,
};
use neotape_core::format::{
    ARCHIVE_UID_SIZE, ArchiveUid, ChannelType, Hash, PayloadKind, encode_archive_name,
};
use neotape_core::plan::{PlanHeader, validate_and_summarize_plan};
use neotape_core::protocol::MAX_REPLAY_WINDOW;
use neotape_core::resume::{
    ResumeHeader, ResumePoint, encode_resume_archive_end, encode_resume_header,
    encode_resume_point, read_resume_file,
};
use neotape_core::signature::SignifySecretKey;
use neotape_core::summary::{ArchiveSummaryIdentity, ObservedFrame, SummaryTracker};
use neotape_media::socket::parse_endpoint;
use neotape_pax::pipeline::{PaxProgressState, PaxSink, PaxWriterOptions, write_pax};
use neotape_session::frame_builder::{FrameBuilder, FrameBuilderConfig};
use neotape_session::progress::{
    PeriodicProgress, ProgressRenderMode, RateSampler, TransferCounters, buffer_percent,
    count_rate, fmt_seq_or_dash, format_total_and_timing, humanize_bytes, resolve_progress_mode,
    write_diagnostic, write_progress_rendered,
};
use neotape_session::volume_server::{
    AckCallback, VolumeQueueSender, VolumeServerOptions, run_volume_server,
};

const DEFAULT_BLOCK_SIZE_KIB: u16 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CatalogMode {
    Leading,
    None,
}

fn parse_replay_window(s: &str) -> Result<u64, String> {
    neotape_core::common::parse_u64_range(s, "replay window", 1, MAX_REPLAY_WINDOW)
        .map_err(|e| e.to_string())
}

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
    name = "neotape-archiver",
    version,
    about = "Build payload_pax NeoTape frames from filesystem sources or a Plan v1 file and serve to neotape-write",
    after_help = "Examples:\n  neotape-archiver -l tcp://0.0.0.0:9000 -p backup.plan -k backup.sec --resume-file backup.resume -j 4\n  neotape-archiver -l unix:///tmp/nt.sock -n photos -C /srv/photos ."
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

    /// NeoTape record block size (`4K` through `8M`, default `4M`).
    #[arg(
        short = 'b',
        long,
        value_name = "SIZE",
        value_parser = parse_block_size_kib_arg,
        help_heading = "Archive Options"
    )]
    block_size: Option<u16>,

    /// Human-readable UTF-8 archive label (max 63 bytes).
    #[arg(short = 'n', long, value_name = "NAME", help_heading = "Archive Options")]
    archive_name: Option<String>,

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

    /// Plan v1 file path (disables positional sources).
    #[arg(short = 'p', long, value_name = "FILE", help_heading = "Source & Plan Options")]
    plan: Option<PathBuf>,

    /// Whether to write the Plan v1 stream as a leading `ch_catalog` tape file (requires --plan).
    #[arg(long, value_enum, help_heading = "Source & Plan Options")]
    catalog: Option<CatalogMode>,

    /// Create or continue a `.resume` checkpoint log (requires --plan).
    #[arg(long, value_name = "FILE", help_heading = "Source & Plan Options")]
    resume_file: Option<PathBuf>,

    /// Abort on any source open, read, size, or BLAKE3 mismatch (requires --plan).
    #[arg(long, help_heading = "Source & Plan Options")]
    strict: bool,

    /// Change working directory before reading sources.
    #[arg(short = 'C', long, value_name = "DIR", help_heading = "Source & Plan Options")]
    directory: Option<OsString>,

    /// Stay on the source filesystem during unplanned traversal.
    #[arg(short = 'x', long, help_heading = "Source & Plan Options")]
    one_file_system: bool,

    /// Encode regular files with filesystem holes (`SEEK_DATA`/`SEEK_HOLE`) in `GNU.sparse` 1.0 format.
    #[arg(short = 'S', long, help_heading = "Source & Plan Options")]
    sparse: bool,

    /// Scan regular-file data for inline zero runs and encode as `GNU.sparse` 1.0 (implies --sparse).
    #[arg(long, help_heading = "Source & Plan Options")]
    zero_as_sparse: bool,

    /// Minimum hole size for --sparse / --zero-as-sparse (`>= 4K`, default `64K`).
    #[arg(
        long,
        value_name = "SIZE",
        value_parser = parse_sparse_min_hole,
        help_heading = "Source & Plan Options"
    )]
    sparse_min_hole: Option<u64>,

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

    /// Bounded PAX output buffer capacity.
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

    /// Verbose diagnostics on stderr (`-v` catalog & per-slice summary, `-vv` per-entry details).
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

    /// Source file or directory paths (required when `--plan` is omitted).
    #[arg(value_name = "PATH")]
    sources: Vec<OsString>,
}

struct ResolvedArchiverPlan {
    archive_uid: ArchiveUid,
    archive_name: String,
    created_utc: i64,
    block_size_kib: u16,
    first_slice: u64,
    first_global_seq: u64,
    initial_volume: u64,
    initial_content_bytes: u64,
    initial_archive_digest: Hash,
    write_leading_catalog: bool,
    prior_resume_points: Vec<ResumePoint>,
    ack_callback: Option<AckCallback>,
}

fn validate_cli_flags(cli: &Cli) -> Result<neotape_pax::sparse::SparseOptions, CliError> {
    validate_summary_output_path(cli.summary_output.as_deref())?;
    let sparse_opts = resolve_sparse_options(cli.sparse, cli.zero_as_sparse, cli.sparse_min_hole)?;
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
    if !has_plan && cli.catalog.is_some() {
        return Err(CliError::usage("--catalog requires --plan"));
    }
    if !has_plan && cli.resume_file.is_some() {
        return Err(CliError::usage("--resume-file requires --plan"));
    }
    if !has_plan && cli.strict {
        return Err(CliError::usage("--strict requires --plan"));
    }
    if let Some(ref name) = cli.archive_name {
        encode_archive_name(name).map_err(|e| CliError::usage(e.to_string()))?;
    }
    Ok(sparse_opts)
}

fn resolve_plan_identity(
    cli: &Cli,
    plan_header: Option<&PlanHeader>,
) -> Result<(String, i64), CliError> {
    let Some(hdr) = plan_header else {
        let name = cli.archive_name.clone().unwrap_or_else(|| "archive".to_owned());
        let created = cli.created_utc.unwrap_or_else(current_utc_seconds);
        return Ok((name, created));
    };

    let archive_name = match (&hdr.archive_name, &cli.archive_name) {
        (Some(plan_name), Some(cli_name)) if plan_name != cli_name => {
            return Err(CliError::usage(format!(
                "--archive-name \"{}\" conflicts with plan /archive_name/ \"{}\"",
                escape_bytes_for_diagnostic(cli_name.as_bytes()),
                escape_bytes_for_diagnostic(plan_name.as_bytes()),
            )));
        }
        (Some(plan_name), _) => plan_name.clone(),
        (None, Some(cli_name)) => cli_name.clone(),
        (None, None) => "archive".to_owned(),
    };

    let created_utc = match (hdr.created_utc, cli.created_utc) {
        (Some(plan_ts), Some(cli_ts)) if plan_ts != cli_ts => {
            return Err(CliError::usage(format!(
                "--created-utc {} conflicts with plan /created_utc/ {}",
                format_utc_iso8601(cli_ts),
                format_utc_iso8601(plan_ts),
            )));
        }
        (Some(plan_ts), _) => plan_ts,
        (None, Some(cli_ts)) => cli_ts,
        (None, None) => CREATED_UTC_UNSPECIFIED,
    };

    Ok((archive_name, created_utc))
}

fn make_resume_ack_callback(mut file: File) -> AckCallback {
    Box::new(move |meta, volume_seq| {
        if meta.channel_type == ChannelType::Content && meta.channel_frame_seq_num == 1 {
            let rec = encode_resume_point(&ResumePoint {
                slice: meta.slice_seq_num,
                global_seq: meta.global_frame_seq_num,
                volume: volume_seq,
                content_bytes: meta.content_bytes_before,
                archive_digest: meta.archive_digest_before,
            });
            file.write_all(&rec)
                .map_err(|e| format!("write resume checkpoint: {e}"))?;
            file.sync_data()
                .map_err(|e| format!("sync resume checkpoint: {e}"))?;
        } else if meta.channel_type == ChannelType::ArchiveEnd {
            let rec = encode_resume_archive_end(meta.global_frame_seq_num);
            file.write_all(&rec)
                .map_err(|e| format!("write resume archive_end: {e}"))?;
            file.sync_data()
                .map_err(|e| format!("sync resume archive_end: {e}"))?;
        }
        Ok(())
    })
}

fn resolve_execution_state(
    cli: &Cli,
    plan_info: Option<&(PlanHeader, Hash)>,
    signer: Option<&SignifySecretKey>,
) -> Result<ResolvedArchiverPlan, CliError> {
    let plan_header = plan_info.map(|(h, _)| h);
    let (archive_name, created_utc) = resolve_plan_identity(cli, plan_header)?;
    let default_catalog = cli.plan.is_some()
        && cli.catalog.unwrap_or(CatalogMode::Leading) == CatalogMode::Leading;

    let Some(ref resume_path) = cli.resume_file else {
        let block_size_kib = cli.block_size.unwrap_or(DEFAULT_BLOCK_SIZE_KIB);
        let base_uid = [0u8; ARCHIVE_UID_SIZE];
        let archive_uid = resolve_archive_uid(
            cli.archive_uid,
            cli.uid_salt.as_ref().map(UidSalt::as_bytes),
            PayloadKind::Pax,
            block_size_kib,
            &archive_name,
            &base_uid,
            created_utc,
        )?;
        return Ok(ResolvedArchiverPlan {
            archive_uid,
            archive_name,
            created_utc,
            block_size_kib,
            first_slice: 1,
            first_global_seq: 1,
            initial_volume: 1,
            initial_content_bytes: 0,
            initial_archive_digest: [0u8; 32],
            write_leading_catalog: default_catalog,
            prior_resume_points: Vec::new(),
            ack_callback: None,
        });
    };

    let plan_hash = plan_info.expect("--resume-file requires --plan").1;
    let sign_key_id = signer.map(|s| s.key_id);

    if !resume_path.exists() {
        let block_size_kib = cli.block_size.unwrap_or(DEFAULT_BLOCK_SIZE_KIB);
        let base_uid = [0u8; ARCHIVE_UID_SIZE];
        let archive_uid = resolve_archive_uid(
            cli.archive_uid,
            cli.uid_salt.as_ref().map(UidSalt::as_bytes),
            PayloadKind::Pax,
            block_size_kib,
            &archive_name,
            &base_uid,
            created_utc,
        )?;
        let header_bytes = encode_resume_header(&ResumeHeader {
            archive_uid,
            base_archive_uid: base_uid,
            payload_kind: PayloadKind::Pax,
            block_size_kib,
            created_utc,
            sign_key_id,
            plan_blake3: Some(plan_hash),
            archive_name: archive_name.clone(),
        })
        .map_err(|e| CliError::runtime(e.to_string()))?;

        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(resume_path)
            .map_err(|e| {
                CliError::runtime(format!("create resume file {}: {e}", resume_path.display()))
            })?;
        file.write_all(&header_bytes).map_err(|e| {
            CliError::runtime(format!("write resume file {}: {e}", resume_path.display()))
        })?;
        file.sync_all().map_err(|e| {
            CliError::runtime(format!("sync resume file {}: {e}", resume_path.display()))
        })?;

        return Ok(ResolvedArchiverPlan {
            archive_uid,
            archive_name,
            created_utc,
            block_size_kib,
            first_slice: 1,
            first_global_seq: 1,
            initial_volume: 1,
            initial_content_bytes: 0,
            initial_archive_digest: [0u8; 32],
            write_leading_catalog: default_catalog,
            prior_resume_points: Vec::new(),
            ack_callback: Some(make_resume_ack_callback(file)),
        });
    }

    resume_from_existing_file(cli, plan_header, resume_path, plan_hash, sign_key_id, default_catalog)
}

fn validate_resumed_header(
    cli: &Cli,
    plan_header: Option<&PlanHeader>,
    resume_path: &Path,
    hdr: &ResumeHeader,
    plan_hash: Hash,
    sign_key_id: Option<[u8; 8]>,
) -> Result<(), CliError> {
    if hdr.payload_kind != PayloadKind::Pax {
        return Err(CliError::runtime("resume file payload_kind is not pax"));
    }
    if let Some(kib) = cli.block_size
        && kib != hdr.block_size_kib
    {
        return Err(CliError::runtime(format!(
            "--block-size differs from resumed archive ({} KiB)",
            hdr.block_size_kib
        )));
    }
    if let Some(ref name) = cli.archive_name
        && name != &hdr.archive_name
    {
        return Err(CliError::runtime(format!(
            "--archive-name differs from resumed archive (\"{}\")",
            escape_bytes_for_diagnostic(hdr.archive_name.as_bytes())
        )));
    }
    if let Some(plan_name) = plan_header.and_then(|h| h.archive_name.as_ref())
        && plan_name != &hdr.archive_name
    {
        return Err(CliError::runtime(
            "plan /archive_name/ differs from resumed archive",
        ));
    }
    if let Some(ts) = cli.created_utc
        && ts != hdr.created_utc
    {
        return Err(CliError::runtime(format!(
            "--created-utc differs from resumed archive ({})",
            format_utc_iso8601(hdr.created_utc)
        )));
    }
    if let Some(plan_ts) = plan_header.and_then(|h| h.created_utc)
        && plan_ts != hdr.created_utc
    {
        return Err(CliError::runtime(
            "plan /created_utc/ differs from resumed archive",
        ));
    }
    if let Some(uid) = cli.archive_uid
        && uid != hdr.archive_uid
    {
        return Err(CliError::runtime(
            "--archive-uid differs from resumed archive",
        ));
    }
    if cli.uid_salt.is_some() {
        return Err(CliError::usage(
            "--uid-salt cannot be combined with an existing --resume-file",
        ));
    }
    if sign_key_id != hdr.sign_key_id {
        let expected = hdr
            .sign_key_id
            .map_or_else(|| "unsigned".to_owned(), |id| hex_encode(&id));
        return Err(CliError::runtime(format!(
            "signing key differs from resumed archive (was {expected})"
        )));
    }
    match hdr.plan_blake3 {
        None => {
            write_diagnostic(&format!(
                "neotape-archiver: warning: resume file {} has no plan_blake3; cannot verify plan match",
                resume_path.display()
            ));
        }
        Some(expected_hash) if expected_hash != plan_hash => {
            return Err(CliError::runtime(format!(
                "plan {} does not match plan_blake3 recorded in {}",
                cli.plan.as_ref().expect("plan").display(),
                resume_path.display()
            )));
        }
        Some(_) => {}
    }
    Ok(())
}

fn resume_from_existing_file(
    cli: &Cli,
    plan_header: Option<&PlanHeader>,
    resume_path: &Path,
    plan_hash: Hash,
    sign_key_id: Option<[u8; 8]>,
    default_catalog: bool,
) -> Result<ResolvedArchiverPlan, CliError> {
    let state = read_resume_file(resume_path).map_err(|e| {
        CliError::runtime(format!("read resume file {}: {e}", resume_path.display()))
    })?;
    let hdr = &state.header;
    if state.archive_end.is_some() {
        return Err(CliError::runtime(format!(
            "resume file {} belongs to a completed archive; use a new file to archive again",
            resume_path.display()
        )));
    }
    validate_resumed_header(cli, plan_header, resume_path, hdr, plan_hash, sign_key_id)?;

    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(resume_path)
        .map_err(|e| {
            CliError::runtime(format!("open resume file {}: {e}", resume_path.display()))
        })?;
    file.set_len(state.valid_size).map_err(|e| {
        CliError::runtime(format!("truncate resume file {}: {e}", resume_path.display()))
    })?;
    file.seek(SeekFrom::Start(state.valid_size)).map_err(|e| {
        CliError::runtime(format!("seek resume file {}: {e}", resume_path.display()))
    })?;

    let uid_hex = hex_encode(&hdr.archive_uid);
    if let Some(point) = state.points.last().copied() {
        write_diagnostic(&format!(
            "neotape-archiver: resuming archive {uid_hex} from slice {} at global_seq={} on volume {}",
            point.slice,
            point.global_seq,
            point.volume.max(1)
        ));
        Ok(ResolvedArchiverPlan {
            archive_uid: hdr.archive_uid,
            archive_name: hdr.archive_name.clone(),
            created_utc: hdr.created_utc,
            block_size_kib: hdr.block_size_kib,
            first_slice: point.slice,
            first_global_seq: point.global_seq,
            initial_volume: point.volume.max(1),
            initial_content_bytes: point.content_bytes,
            initial_archive_digest: point.archive_digest,
            write_leading_catalog: false,
            prior_resume_points: state.points,
            ack_callback: Some(make_resume_ack_callback(file)),
        })
    } else {
        write_diagnostic(&format!(
            "neotape-archiver: restarting archive {uid_hex} from slice 1"
        ));
        Ok(ResolvedArchiverPlan {
            archive_uid: hdr.archive_uid,
            archive_name: hdr.archive_name.clone(),
            created_utc: hdr.created_utc,
            block_size_kib: hdr.block_size_kib,
            first_slice: 1,
            first_global_seq: 1,
            initial_volume: 1,
            initial_content_bytes: 0,
            initial_archive_digest: [0u8; 32],
            write_leading_catalog: default_catalog,
            prior_resume_points: Vec::new(),
            ack_callback: Some(make_resume_ack_callback(file)),
        })
    }
}

struct ArchiverPaxSink {
    builder: Arc<Mutex<FrameBuilder>>,
    queue: Arc<VolumeQueueSender>,
    verbose: u8,
    slice_bytes: u64,
}

impl PaxSink for ArchiverPaxSink {
    fn begin_slice(&mut self, slice: u64) -> Result<(), String> {
        self.slice_bytes = 0;
        self.builder
            .lock()
            .expect("builder lock")
            .begin_content_slice(slice)
            .map_err(|e| e.to_string())
    }

    fn write_chunk(&mut self, bytes: &[u8]) -> Result<(), String> {
        let frames = self
            .builder
            .lock()
            .expect("builder lock")
            .feed(bytes)
            .map_err(|e| e.to_string())?;
        for frame in frames {
            self.queue.send_frame(frame)?;
        }
        self.slice_bytes = self
            .slice_bytes
            .saturating_add(u64::try_from(bytes.len()).expect("usize fits in u64"));
        Ok(())
    }

    fn end_slice(&mut self, slice: u64) -> Result<(), String> {
        let last = self
            .builder
            .lock()
            .expect("builder lock")
            .finish_stream()
            .map_err(|e| e.to_string())?;
        self.queue.send_frame(last)?;
        self.queue.send_tape_eof()?;
        if self.verbose > 0 {
            write_diagnostic(&format!(
                "neotape-archiver: slice {slice} queued: pax_bytes={}",
                self.slice_bytes
            ));
        }
        Ok(())
    }

    fn warn(&mut self, msg: &str) {
        write_diagnostic(&format!("neotape-archiver: warning: {msg}"));
    }
}

fn stream_leading_catalog(
    plan_path: &Path,
    builder: &mut FrameBuilder,
    queue: &VolumeQueueSender,
    verbose: u8,
) -> Result<(), String> {
    let mut file = File::open(plan_path)
        .map_err(|e| format!("open plan {} for catalog: {e}", plan_path.display()))?;
    builder.begin_catalog().map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut frames_emitted = 0u64;
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let frames = builder.feed(&buf[..n]).map_err(|e| e.to_string())?;
                for frame in frames {
                    queue.send_frame(frame)?;
                    frames_emitted += 1;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("read plan {} for catalog: {e}", plan_path.display())),
        }
    }
    let last = builder.finish_stream().map_err(|e| e.to_string())?;
    queue.send_frame(last)?;
    frames_emitted += 1;
    queue.send_tape_eof()?;
    if verbose > 0 {
        write_diagnostic(&format!(
            "neotape-archiver: catalog queued: frames={frames_emitted}"
        ));
    }
    Ok(())
}

fn start_archiver_progress(
    pax_stats: Arc<PaxProgressState>,
    server_counters: Arc<TransferCounters>,
    render_mode: ProgressRenderMode,
    plan_totals: Option<(u64, u64)>,
) -> Option<PeriodicProgress> {
    let mut sampler = RateSampler::new();
    PeriodicProgress::start_if_enabled(render_mode, move || {
        let input = pax_stats.input_bytes.load(Ordering::Relaxed);
        let source = pax_stats.source_bytes.load(Ordering::Relaxed);
        let pax_out = pax_stats.output_bytes.load(Ordering::Relaxed);
        let used = pax_stats.buffer_used.load(Ordering::Relaxed);
        let cap = pax_stats.buffer_capacity.load(Ordering::Relaxed);
        let used_u64 = u64::try_from(used).unwrap_or(u64::MAX);

        let wire_out = server_counters.output_bytes.load(Ordering::Relaxed);
        let sent_payload = server_counters.payload_bytes.load(Ordering::Relaxed);
        let frames = server_counters.items.load(Ordering::Relaxed);
        let vol = server_counters.volume.load(Ordering::Relaxed);
        let srv_slice = server_counters.slice.load(Ordering::Relaxed);
        let gseq = server_counters.frame.load(Ordering::Relaxed);
        let cur_slice = if srv_slice > 0 {
            srv_slice
        } else {
            pax_stats.current_slice.load(Ordering::Relaxed)
        };

        let rates = sampler.sample(input, wire_out, frames);
        let (slice_label, timing) = match plan_totals {
            Some((total_bytes, total_slices)) if total_bytes > 0 => {
                let sl = if total_slices > 0 && cur_slice > 0 {
                    format!("{cur_slice}/{total_slices}")
                } else {
                    fmt_seq_or_dash(cur_slice)
                };
                let done =
                    effective_flushed_apparent_bytes(source, sent_payload, pax_out, used_u64);
                (
                    sl,
                    format_total_and_timing(done, Some(total_bytes), sampler.elapsed()),
                )
            }
            _ => (
                fmt_seq_or_dash(cur_slice),
                format_total_and_timing(wire_out, None, sampler.elapsed()),
            ),
        };
        write_progress_rendered(
            render_mode,
            &format!(
                "in {:>5}/s out {:>5}/s | {timing} | buf {:>3}% | v{} s{slice_label} f{} {}/s",
                humanize_bytes(rates.input_bps),
                humanize_bytes(rates.output_bps),
                buffer_percent(used, cap),
                fmt_seq_or_dash(vol),
                fmt_seq_or_dash(gseq),
                count_rate(rates.items_per_sec),
            ),
        );
    })
}

#[derive(Default)]
struct PaxRunSummary {
    blake3_hex: String,
    warnings: u64,
    skipped: u64,
}

struct ArchiveProducerTask {
    fb_cfg: FrameBuilderConfig,
    pax_opts: PaxWriterOptions,
    cwd: PathBuf,
    write_leading_catalog: bool,
    verbose: u8,
    pax_stats: Arc<PaxProgressState>,
    pax_summary_out: Arc<Mutex<PaxRunSummary>>,
}

fn produce_pax_archive(
    task: ArchiveProducerTask,
    queue: VolumeQueueSender,
) -> Result<(), String> {
    let queue = Arc::new(queue);
    let builder = Arc::new(Mutex::new(
        FrameBuilder::new(task.fb_cfg).map_err(|e| e.to_string())?,
    ));

    if task.write_leading_catalog
        && let Some(ref plan_path) = task.pax_opts.plan_path
    {
        let mut b = builder.lock().expect("builder lock");
        stream_leading_catalog(plan_path, &mut b, &queue, task.verbose)?;
    }

    let sink = ArchiverPaxSink {
        builder: Arc::clone(&builder),
        queue: Arc::clone(&queue),
        verbose: task.verbose,
        slice_bytes: 0,
    };
    let pax_res = write_pax(&task.pax_opts, &task.cwd, Box::new(sink), task.pax_stats)
        .map_err(|e| e.to_string())?;
    *task.pax_summary_out.lock().expect("summary lock") = PaxRunSummary {
        blake3_hex: pax_res.blake3_hex,
        warnings: pax_res.warning_count,
        skipped: pax_res.skipped_entries,
    };

    let end_frame = builder
        .lock()
        .expect("builder lock")
        .build_archive_end()
        .map_err(|e| e.to_string())?;
    queue.send_frame(end_frame)?;
    Ok(())
}

fn build_configs(
    cli: &Cli,
    resolved: &ResolvedArchiverPlan,
    sparse: neotape_pax::sparse::SparseOptions,
    is_signed: bool,
) -> (FrameBuilderConfig, PaxWriterOptions) {
    let fb_cfg = FrameBuilderConfig {
        payload_kind: PayloadKind::Pax,
        volume_block_size_kib: resolved.block_size_kib,
        archive_name: resolved.archive_name.clone(),
        archive_uid: resolved.archive_uid,
        base_archive_uid: [0u8; ARCHIVE_UID_SIZE],
        created_utc: resolved.created_utc,
        signed: is_signed,
        first_global_seq: resolved.first_global_seq,
        initial_content_bytes: resolved.initial_content_bytes,
        initial_archive_digest: resolved.initial_archive_digest,
    };
    let pax_opts = PaxWriterOptions {
        chdir: cli
            .directory
            .as_ref()
            .map(|d| d.as_os_str().as_bytes().to_vec()),
        plan_path: cli.plan.clone(),
        sources: cli.sources.clone(),
        first_slice: resolved.first_slice,
        strict: cli.strict,
        one_file_system: cli.one_file_system,
        sparse,
        io_threads: cli.io_threads,
        output_buffer_size: cli.output_buffer_size,
        buffer_waterline_pct: cli.buffer_waterline,
        metadata_buffer_size: cli.metadata_buffer_size,
        verbose: cli.verbose,
        log_label: "neotape-archiver".to_owned(),
    };
    (fb_cfg, pax_opts)
}

struct ArchiverSummaryAcc {
    tracker: SummaryTracker,
    end_totals: Option<(u64, u64, Hash)>,
}

fn attach_summary_ack_hook(
    summary_path: Option<&Path>,
    resolved: &ResolvedArchiverPlan,
    sign_key_id: Option<[u8; 8]>,
    plan_blake3: Option<Hash>,
    mut existing_cb: Option<AckCallback>,
) -> (Option<Arc<Mutex<ArchiverSummaryAcc>>>, Option<AckCallback>) {
    if summary_path.is_none() {
        return (None, existing_cb);
    }
    let mut tracker = SummaryTracker::new(
        "archiver",
        ArchiveSummaryIdentity {
            archive_uid: resolved.archive_uid,
            base_archive_uid: [0u8; ARCHIVE_UID_SIZE],
            archive_name: resolved.archive_name.clone(),
            created_utc: resolved.created_utc,
            payload_kind: PayloadKind::Pax,
            volume_block_size_kib: resolved.block_size_kib,
            sign_key_id,
            plan_blake3,
        },
    );
    if resolved.first_global_seq > 1 {
        tracker.seed_from_resume(
            &resolved.prior_resume_points,
            resolved.first_slice,
            resolved.first_global_seq,
            resolved.initial_content_bytes,
        );
    }
    let acc = Arc::new(Mutex::new(ArchiverSummaryAcc {
        tracker,
        end_totals: None,
    }));
    let acc_cb = Arc::clone(&acc);
    let combined: AckCallback = Box::new(move |meta, volume_seq| {
        if let Some(ref mut cb) = existing_cb {
            cb(meta, volume_seq)?;
        }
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
    (Some(acc), Some(combined))
}

fn finalize_archiver_summary(
    handle: Option<SummaryOutputHandle>,
    acc: Option<Arc<Mutex<ArchiverSummaryAcc>>>,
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
        "neotape-archiver: wrote summary report {display_path}"
    ));
    if report.partial_history {
        write_diagnostic(
            "neotape-archiver: note: summary report has partial pre-resume volume history; run neotape-scan --summary-output across all volumes for exact physical offsets",
        );
    }
    Ok(())
}

fn run(cli: &Cli) -> Result<u8, CliError> {
    let _ = cli.completions;
    let sparse_opts = validate_cli_flags(cli)?;
    let listen_addr = parse_endpoint(&cli.listen).map_err(|e| CliError::usage(e.to_string()))?;
    let summary_handle = SummaryOutputHandle::open(cli.summary_output.as_deref())?;
    let signer = load_optional_signer(
        cli.sign_key.as_deref(),
        cli.sign_passphrase_file.as_deref(),
    )?;

    let plan_summary = match cli.plan.as_deref() {
        Some(p) => Some(
            validate_and_summarize_plan(p, cli.metadata_buffer_size)
                .map_err(|e| CliError::runtime(format!("validate plan {}: {e}", p.display())))?,
        ),
        None => None,
    };
    let plan_info = plan_summary
        .as_ref()
        .map(|s| (s.header.clone(), s.hash));
    let plan_totals = plan_summary
        .as_ref()
        .map(|s| (s.total_apparent_bytes, s.total_slices));

    let mut resolved = resolve_execution_state(cli, plan_info.as_ref(), signer.as_ref())?;
    let (fb_cfg, pax_opts) = build_configs(cli, &resolved, sparse_opts, signer.is_some());
    let existing_ack_cb = resolved.ack_callback.take();
    let (summary_acc, on_ack) = attach_summary_ack_hook(
        cli.summary_output.as_deref(),
        &resolved,
        signer.as_ref().map(|s| s.key_id),
        plan_info.as_ref().map(|(_, h)| *h),
        existing_ack_cb,
    );

    let cwd = env::current_dir().map_err(|e| CliError::runtime(format!("current_dir: {e}")))?;
    write_diagnostic(&format!(
        "neotape-archiver: archive_uid={}",
        hex_encode(&resolved.archive_uid)
    ));

    let pax_stats = Arc::new(PaxProgressState::default());
    let server_counters = Arc::new(TransferCounters::default());
    let server_opts = VolumeServerOptions {
        listen_address: listen_addr,
        listen_display: cli.listen.clone(),
        log_label: "neotape-archiver".to_owned(),
        archive_uid: resolved.archive_uid,
        volume_block_size_kib: resolved.block_size_kib,
        replay_window: cli.replay_window,
        queue_capacity: 16,
        first_global_seq: resolved.first_global_seq,
        initial_volume_seq_num: resolved.initial_volume,
        frame_signer: signer,
        on_ack,
        progress_counters: Some(Arc::clone(&server_counters)),
        debug: cli.debug,
    };

    let pax_summary_out = Arc::new(Mutex::new(PaxRunSummary::default()));
    let render_mode = resolve_progress_mode(cli.progress.into(), false);
    let effective_plan_totals = if resolved.first_slice == 1 {
        plan_totals
    } else {
        None
    };
    let mut progress = start_archiver_progress(
        Arc::clone(&pax_stats),
        Arc::clone(&server_counters),
        render_mode,
        effective_plan_totals,
    );

    let task = ArchiveProducerTask {
        fb_cfg,
        pax_opts,
        cwd,
        write_leading_catalog: resolved.write_leading_catalog,
        verbose: cli.verbose,
        pax_stats,
        pax_summary_out: Arc::clone(&pax_summary_out),
    };

    let summary = run_volume_server(server_opts, move |queue| produce_pax_archive(task, queue))
        .map_err(|e| CliError::runtime(e.to_string()))?;
    if let Some(ref mut p) = progress {
        p.stop();
    }
    let pax = pax_summary_out.lock().expect("summary lock");
    write_diagnostic(&format!(
        "neotape-archiver: archive complete: volumes={} committed_frames={} frame_transmissions={} connections={} uncommitted_disconnects={} warnings={} skipped={} pax_blake3={}",
        summary.committed_volumes,
        summary.committed_frames,
        summary.frame_transmissions,
        summary.connections,
        summary.uncommitted_disconnects,
        pax.warnings,
        pax.skipped,
        pax.blake3_hex
    ));
    drop(pax);
    finalize_archiver_summary(summary_handle, summary_acc)?;
    Ok(EXIT_OK)
}

fn main() -> ExitCode {
    if let Some(code) = handle_completions_if_requested::<Cli>("neotape-archiver") {
        return code;
    }
    let cli = Cli::parse();
    run_cli("neotape-archiver", || run(&cli))
}
