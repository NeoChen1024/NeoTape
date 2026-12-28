//! `neotape-scan`: scan archive identities per tape file and optionally rebuild `.resume`.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use clap::{ArgAction, CommandFactory, FromArgMatches, Parser};
use neotape_cli::{
    AtomicOutputWriter, CliError, CliProgressMode, CliShell, EXIT_ERROR, EXIT_OK,
    SummaryOutputHandle, channel_type_name, collect_ordered_media_sources,
    format_media_error_with_hint, handle_completions_if_requested, payload_kind_name, run_cli,
    spool_total_bytes, start_frame_read_progress, validate_summary_output_path,
};
use neotape_core::common::{escape_bytes_for_diagnostic, format_utc_iso8601, hex_encode};
use neotape_core::format::{
    ArchiveEndSideband, ArchiveUid, ChannelType, FrameHeader, decode_header, has_frame_magic,
};
use neotape_core::resume::{
    ResumeHeader, ResumePoint, encode_resume_archive_end, encode_resume_header, encode_resume_point,
};
use neotape_core::signature::signature_key_id;
use neotape_core::summary::{ArchiveSummaryIdentity, ObservedFrame, SummaryTracker};
use neotape_core::validate::{FrameDecision, FrameValidator, SignaturePolicy, ValidationMode};
use neotape_media::spool::{read_spool_file_prefix, scan_spool_files};
use neotape_media::tape::{MediaSource, RecordEvent, RecordReader};
use neotape_session::progress::{
    PeriodicProgress, ProgressRenderMode, RateSampler, TransferCounters, count_rate,
    format_duration, resolve_progress_mode, write_diagnostic, write_progress_rendered,
};

#[derive(Debug, Parser)]
#[command(
    name = "neotape-scan",
    version,
    about = "Scan first frames per tape file for archive identities or rebuild resume/summary files",
    after_help = "Examples:\n  neotape-scan --tape /dev/nst0 -v\n  neotape-scan --spool ./vol1 --spool ./vol2 --resume-output rebuilt.resume --summary-output archive.summary.json"
)]
struct Cli {
    /// Linux tape device path (repeatable in volume order with --resume-output or --summary-output).
    #[arg(
        long = "tape",
        id = "tape",
        value_name = "DEV",
        help_heading = "Media Options"
    )]
    tape: Vec<PathBuf>,

    /// Spool directory path (repeatable in volume order with --resume-output or --summary-output).
    #[arg(
        long = "spool",
        id = "spool",
        value_name = "DIR",
        help_heading = "Media Options"
    )]
    spool: Vec<PathBuf>,

    /// Rebuild a `.resume` file by scanning all frames from global frame 1 across volumes.
    #[arg(long, value_name = "FILE", help_heading = "Recovery Options")]
    resume_output: Option<PathBuf>,

    /// Rebuild an off-media `neotape-summary/1` JSON report by scanning all frames across volumes.
    #[arg(long, value_name = "FILE", help_heading = "Recovery Options")]
    summary_output: Option<PathBuf>,

    /// Verbose output (`-v` per-tapefile details, `-vv` per-frame details during full scan).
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
}

struct ScanAccumulator {
    seen_uids: HashSet<ArchiveUid>,
    tapefiles_scanned: u64,
    verbose: u8,
}

impl ScanAccumulator {
    fn new(verbose: u8) -> Self {
        Self {
            seen_uids: HashSet::new(),
            tapefiles_scanned: 0,
            verbose,
        }
    }

    fn record_first_frame(&mut self, tapefile_num: u64, header: &FrameHeader) {
        self.tapefiles_scanned += 1;
        let is_new = self.seen_uids.insert(header.archive_uid);
        if is_new && header.has_base_archive() {
            write_diagnostic(&format!(
                "neotape-scan: warning: archive {} depends on parent base_archive_uid={}",
                hex_encode(&header.archive_uid),
                hex_encode(&header.base_archive_uid)
            ));
        }

        let uid_hex = hex_encode(&header.archive_uid);
        let name_esc = escape_bytes_for_diagnostic(header.archive_name.as_bytes());
        let created = format_utc_iso8601(header.created_utc);
        let pkind = payload_kind_name(header.payload_kind);
        let base_suffix = if header.has_base_archive() {
            format!(" base_archive_uid={}", hex_encode(&header.base_archive_uid))
        } else {
            String::new()
        };

        if self.verbose >= 1 {
            println!(
                "Tapefile #{tapefile_num}: channel={} global_frame_seq_num={} slice_seq_num={} channel_frame_seq_num={} archive_uid={uid_hex}{base_suffix} archive_name=\"{name_esc}\" payload_kind={pkind} created_utc={created} new_archive={}",
                channel_type_name(header.channel_type),
                header.global_frame_seq_num,
                header.slice_seq_num,
                header.channel_frame_seq_num,
                if is_new { "yes" } else { "no" }
            );
        } else if is_new {
            println!(
                "Archive first seen at tapefile #{tapefile_num}: archive_uid={uid_hex}{base_suffix} archive_name=\"{name_esc}\" payload_kind={pkind} created_utc={created}"
            );
        }
    }
}

fn start_fast_scan_progress(
    counters: Arc<TransferCounters>,
    render_mode: ProgressRenderMode,
) -> Option<PeriodicProgress> {
    let mut sampler = RateSampler::new();
    PeriodicProgress::start_if_enabled(render_mode, move || {
        let tapefiles = counters.items.load(Ordering::Relaxed);
        let archives = counters.frame.load(Ordering::Relaxed);
        let rates = sampler.sample(0, 0, tapefiles);
        let elapsed = format_duration(sampler.elapsed().as_secs());
        write_progress_rendered(
            render_mode,
            &format!(
                "tapefiles {:>5} ({:>5}/s) | archives {} | {elapsed}",
                count_rate(tapefiles),
                count_rate(rates.items_per_sec),
                archives,
            ),
        );
    })
}

fn scan_spool_fast(
    root: &Path,
    acc: &mut ScanAccumulator,
    verbose: u8,
    counters: &TransferCounters,
) -> Result<Vec<String>, CliError> {
    let scan = scan_spool_files(root)
        .map_err(|e| CliError::runtime(format_media_error_with_hint(&e, false)))?;
    for w in scan.warnings {
        write_diagnostic(&format!("neotape-scan: warning: {w}"));
    }
    let mut issues = Vec::new();
    let mut saw_frame = false;
    for (file_num, path) in scan.files {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let prefix = match read_spool_file_prefix(&path) {
            Ok(p) => p,
            Err(e) => {
                issues.push(format!("tapefile #{file_num} ({name}): {e}"));
                continue;
            }
        };
        if prefix.is_empty() {
            continue;
        }
        if !saw_frame && !has_frame_magic(&prefix) {
            if verbose >= 1 {
                println!("Tapefile #{file_num}: non-NeoTape prefix");
            }
            continue;
        }
        saw_frame = true;
        match decode_header(&prefix) {
            Ok(hdr) => {
                acc.record_first_frame(file_num, &hdr);
                counters.items.store(acc.tapefiles_scanned, Ordering::Relaxed);
                counters.frame.store(
                    u64::try_from(acc.seen_uids.len()).expect("usize fits in u64"),
                    Ordering::Relaxed,
                );
            }
            Err(e) => issues.push(format!("tapefile #{file_num} ({name}): {e}")),
        }
    }
    Ok(issues)
}

fn scan_tape_fast(
    dev: &Path,
    acc: &mut ScanAccumulator,
    verbose: u8,
    counters: &TransferCounters,
) -> Result<Vec<String>, CliError> {
    let mut reader = RecordReader::open(&MediaSource::Tape(dev.to_path_buf()))
        .map_err(|e| CliError::runtime(format_media_error_with_hint(&e, true)))?;
    let mut issues = Vec::new();
    let mut saw_frame = false;
    loop {
        match reader
            .next_record()
            .map_err(|e| CliError::runtime(format_media_error_with_hint(&e, true)))?
        {
            RecordEvent::End => break,
            RecordEvent::Filemark { .. } => {}
            RecordEvent::Record {
                data,
                file_num,
                source_name,
            } => {
                if !saw_frame && !has_frame_magic(&data) {
                    if verbose >= 1 {
                        println!("Tapefile #{file_num}: non-NeoTape prefix");
                    }
                    reader
                        .skip_file()
                        .map_err(|e| CliError::runtime(format_media_error_with_hint(&e, true)))?;
                    continue;
                }
                saw_frame = true;
                match decode_header(&data) {
                    Ok(hdr) => {
                        acc.record_first_frame(file_num, &hdr);
                        counters.items.store(acc.tapefiles_scanned, Ordering::Relaxed);
                        counters.frame.store(
                            u64::try_from(acc.seen_uids.len()).expect("usize fits in u64"),
                            Ordering::Relaxed,
                        );
                    }
                    Err(e) => issues.push(format!("tapefile #{file_num} ({source_name}): {e}")),
                }
                reader
                    .skip_file()
                    .map_err(|e| CliError::runtime(format_media_error_with_hint(&e, true)))?;
            }
        }
    }
    Ok(issues)
}

struct FullScanState {
    first_header: Option<FrameHeader>,
    points: Vec<ResumePoint>,
    archive_end: Option<u64>,
    archive_end_sideband: Option<ArchiveEndSideband>,
    summary_tracker: Option<SummaryTracker>,
    issues: Vec<String>,
    seeded: bool,
}

impl FullScanState {
    fn new() -> Self {
        Self {
            first_header: None,
            points: Vec::new(),
            archive_end: None,
            archive_end_sideband: None,
            summary_tracker: None,
            issues: Vec::new(),
            seeded: false,
        }
    }

    fn process_validated_frame(
        &mut self,
        file_num: u64,
        record_bytes: u64,
        header: &FrameHeader,
        is_replay: bool,
        content_before: u64,
        digest_before: [u8; 32],
    ) {
        if !is_replay && self.first_header.is_none() {
            self.first_header = Some(header.clone());
            self.summary_tracker = Some(SummaryTracker::new(
                "scan",
                ArchiveSummaryIdentity {
                    archive_uid: header.archive_uid,
                    base_archive_uid: header.base_archive_uid,
                    archive_name: header.archive_name.clone(),
                    created_utc: header.created_utc,
                    payload_kind: header.payload_kind,
                    volume_block_size_kib: header.volume_block_size_kib,
                    sign_key_id: header
                        .is_signed()
                        .then(|| signature_key_id(&header.signature)),
                    plan_blake3: None,
                },
            ));
        }
        if let Some(ref mut tracker) = self.summary_tracker {
            tracker.observe_frame(ObservedFrame {
                volume_seq: header.volume_seq_num,
                media_file_num: Some(file_num),
                global_seq: header.global_frame_seq_num,
                slice_seq: header.slice_seq_num,
                channel_type: header.channel_type,
                payload_bytes: u64::from(header.frame_payload_size),
                record_bytes,
                is_replay,
            });
        }
        if is_replay {
            if let Some(last) = self.points.last_mut()
                && last.global_seq == header.global_frame_seq_num
            {
                last.volume = header.volume_seq_num;
            }
            return;
        }
        match header.channel_type {
            ChannelType::ArchiveEnd => {
                self.archive_end = Some(header.global_frame_seq_num);
                if let Ok(sb) = ArchiveEndSideband::decode(&header.sideband_data) {
                    self.archive_end_sideband = Some(sb);
                }
            }
            ChannelType::Content if header.channel_frame_seq_num == 1 => {
                self.points.push(ResumePoint {
                    slice: header.slice_seq_num,
                    global_seq: header.global_frame_seq_num,
                    volume: header.volume_seq_num,
                    content_bytes: content_before,
                    archive_digest: digest_before,
                });
            }
            ChannelType::Catalog | ChannelType::Content => {}
        }
    }
}

fn trace_scanned_frame(file_num: u64, header: &FrameHeader, is_replay: bool) {
    write_diagnostic(&format!(
        "neotape-scan: frame file={file_num} vol={} gseq={} slice={} ch={} ch_seq={} payload={} replay={is_replay}",
        header.volume_seq_num,
        header.global_frame_seq_num,
        header.slice_seq_num,
        channel_type_name(header.channel_type),
        header.channel_frame_seq_num,
        header.frame_payload_size,
    ));
}

fn scan_volume_full(
    source: &MediaSource,
    validator: &mut FrameValidator,
    state: &mut FullScanState,
    acc: &mut ScanAccumulator,
    verbose: u8,
    counters: &TransferCounters,
) -> Result<(), CliError> {
    let is_tape = matches!(source, MediaSource::Tape(_));
    println!("Source: {}", source.display_label());
    let mut reader = RecordReader::open(source)
        .map_err(|e| CliError::runtime(format_media_error_with_hint(&e, is_tape)))?;
    let mut saw_frame_on_volume = false;
    let mut first_in_file = true;

    loop {
        match reader
            .next_record()
            .map_err(|e| CliError::runtime(format_media_error_with_hint(&e, is_tape)))?
        {
            RecordEvent::End => break,
            RecordEvent::Filemark { .. } => {
                first_in_file = true;
            }
            RecordEvent::Record {
                data,
                file_num,
                source_name,
            } => {
                counters.input_bytes.fetch_add(
                    u64::try_from(data.len()).expect("usize fits in u64"),
                    Ordering::Relaxed,
                );
                if !saw_frame_on_volume && !has_frame_magic(&data) {
                    if verbose >= 1 && first_in_file {
                        println!("Tapefile #{file_num}: non-NeoTape prefix");
                    }
                    reader
                        .skip_file()
                        .map_err(|e| CliError::runtime(format_media_error_with_hint(&e, is_tape)))?;
                    first_in_file = true;
                    continue;
                }
                saw_frame_on_volume = true;

                if !state.seeded {
                    let hdr = decode_header(&data).map_err(|e| {
                        CliError::runtime(format!("tapefile #{file_num} ({source_name}): {e}"))
                    })?;
                    if hdr.global_frame_seq_num != 1 {
                        return Err(CliError::runtime(format!(
                            "full scan needs the archive from global frame 1, but {} starts at global frame {}; pass the volumes in order",
                            source.display_label(),
                            hdr.global_frame_seq_num
                        )));
                    }
                    state.seeded = true;
                }

                let content_before = validator.total_content_bytes();
                let digest_before = validator.archive_digest();

                match validator.validate_record(&data) {
                    Ok(FrameDecision::Accepted {
                        header,
                        is_replay,
                        warnings,
                        ..
                    }) => {
                        for w in warnings {
                            write_diagnostic(&format!("neotape-scan: warning: {w}"));
                        }
                        counters.items.fetch_add(1, Ordering::Relaxed);
                        counters
                            .volume
                            .store(header.volume_seq_num, Ordering::Relaxed);
                        counters
                            .slice
                            .store(header.slice_seq_num, Ordering::Relaxed);
                        counters
                            .frame
                            .store(header.global_frame_seq_num, Ordering::Relaxed);
                        if first_in_file {
                            acc.record_first_frame(file_num, &header);
                            first_in_file = false;
                        }
                        if verbose >= 2 {
                            trace_scanned_frame(file_num, &header, is_replay);
                        }
                        state.process_validated_frame(
                            file_num,
                            u64::try_from(data.len()).expect("usize fits in u64"),
                            &header,
                            is_replay,
                            content_before,
                            digest_before,
                        );
                    }
                    Ok(_) => {}
                    Err(e) => {
                        state
                            .issues
                            .push(format!("tapefile #{file_num} ({source_name}): {e}"));
                        first_in_file = false;
                    }
                }
            }
        }
    }
    Ok(())
}

fn scan_full_archive(
    sources: &[MediaSource],
    acc: &mut ScanAccumulator,
    verbose: u8,
    counters: &TransferCounters,
) -> Result<FullScanState, CliError> {
    let mut validator = FrameValidator::new(ValidationMode::Normal, SignaturePolicy::IntegrityOnly)
        .map_err(|e| CliError::runtime(e.to_string()))?;
    let mut state = FullScanState::new();
    for source in sources {
        validator.begin_backend_volume();
        scan_volume_full(source, &mut validator, &mut state, acc, verbose, counters)?;
    }
    Ok(state)
}

fn write_resume_output(
    path: &Path,
    state: &FullScanState,
    archive_count: usize,
) -> Result<(), CliError> {
    let Some(ref first) = state.first_header else {
        return Err(CliError::runtime(format!(
            "--resume-output needs exactly one archive on the sources; found {archive_count}"
        )));
    };
    if archive_count != 1 {
        return Err(CliError::runtime(format!(
            "--resume-output needs exactly one archive on the sources; found {archive_count}"
        )));
    }
    let header = ResumeHeader {
        archive_uid: first.archive_uid,
        base_archive_uid: first.base_archive_uid,
        payload_kind: first.payload_kind,
        block_size_kib: first.volume_block_size_kib,
        created_utc: first.created_utc,
        sign_key_id: first
            .is_signed()
            .then(|| signature_key_id(&first.signature)),
        plan_blake3: None,
        archive_name: first.archive_name.clone(),
    };
    let mut bytes =
        encode_resume_header(&header).map_err(|e| CliError::runtime(e.to_string()))?;
    for point in &state.points {
        bytes.extend_from_slice(&encode_resume_point(point));
    }
    if let Some(end_seq) = state.archive_end {
        bytes.extend_from_slice(&encode_resume_archive_end(end_seq));
    }
    let mut writer = AtomicOutputWriter::open(Some(path))
        .map_err(|e| CliError::runtime(format!("open {}: {e}", path.display())))?;
    writer
        .write_all(&bytes)
        .map_err(|e| CliError::runtime(format!("write {}: {e}", path.display())))?;
    writer
        .finish()
        .map_err(|e| CliError::runtime(format!("publish {}: {e}", path.display())))?;
    Ok(())
}

fn write_scan_summary_output(
    handle: SummaryOutputHandle,
    state: FullScanState,
    archive_count: usize,
) -> Result<(), CliError> {
    if archive_count != 1 {
        return Err(CliError::runtime(format!(
            "--summary-output needs exactly one archive on the sources; found {archive_count}"
        )));
    }
    let Some(sb) = state.archive_end_sideband else {
        return Err(CliError::runtime(
            "--summary-output requires a complete archive through archive_end",
        ));
    };
    let tracker = state
        .summary_tracker
        .ok_or_else(|| CliError::runtime("no NeoTape frames found for --summary-output"))?;
    let report = tracker
        .finish(sb.total_slices, sb.total_content_bytes, sb.archive_digest)
        .map_err(CliError::runtime)?;
    let display_path = handle.path().display().to_string();
    handle.finish(&report, false)?;
    write_diagnostic(&format!("neotape-scan: wrote summary report {display_path}"));
    Ok(())
}

fn run(cli: &Cli, sources: &[MediaSource]) -> Result<u8, CliError> {
    let _ = cli.completions;
    if sources.is_empty() {
        return Err(CliError::usage(
            "at least one --tape or --spool source is required",
        ));
    }
    let needs_full_scan = cli.resume_output.is_some() || cli.summary_output.is_some();
    if sources.len() > 1 && !needs_full_scan {
        return Err(CliError::usage(
            "multiple --tape/--spool volumes require --resume-output or --summary-output",
        ));
    }
    if cli
        .resume_output
        .as_deref()
        .is_some_and(|p| p.as_os_str() == "-")
    {
        return Err(CliError::usage(
            "--resume-output requires a file path, not '-'",
        ));
    }
    validate_summary_output_path(cli.summary_output.as_deref())?;
    let summary_handle = SummaryOutputHandle::open(cli.summary_output.as_deref())?;

    let counters = Arc::new(TransferCounters::default());
    let render_mode = resolve_progress_mode(cli.progress.into(), true);
    let mut acc = ScanAccumulator::new(cli.verbose);
    let issues = if needs_full_scan {
        let total_bytes = if render_mode == ProgressRenderMode::Disabled {
            None
        } else {
            spool_total_bytes(sources)
        };
        let mut progress =
            start_frame_read_progress(Arc::clone(&counters), render_mode, total_bytes, false);
        let state = scan_full_archive(sources, &mut acc, cli.verbose, &counters)?;
        if let Some(ref mut p) = progress {
            p.stop();
        }
        let issues = state.issues.clone();
        if issues.is_empty() {
            if let Some(ref resume_path) = cli.resume_output {
                write_resume_output(resume_path, &state, acc.seen_uids.len())?;
            }
            if let Some(handle) = summary_handle {
                write_scan_summary_output(handle, state, acc.seen_uids.len())?;
            }
        }
        issues
    } else {
        let mut progress = start_fast_scan_progress(Arc::clone(&counters), render_mode);
        let source = &sources[0];
        println!("Source: {}", source.display_label());
        let res = match source {
            MediaSource::Spool(root) => scan_spool_fast(root, &mut acc, cli.verbose, &counters)?,
            MediaSource::Tape(dev) => scan_tape_fast(dev, &mut acc, cli.verbose, &counters)?,
        };
        if let Some(ref mut p) = progress {
            p.stop();
        }
        res
    };

    println!("Unique archives found: {}", acc.seen_uids.len());
    println!("Tapefiles scanned: {}", acc.tapefiles_scanned);

    if issues.is_empty() {
        Ok(EXIT_OK)
    } else {
        write_diagnostic(&format!(
            "neotape-scan: {} issue{}",
            issues.len(),
            if issues.len() == 1 { "" } else { "s" }
        ));
        for issue in &issues {
            write_diagnostic(&format!("  - {issue}"));
        }
        Ok(EXIT_ERROR)
    }
}

fn main() -> ExitCode {
    if let Some(code) = handle_completions_if_requested::<Cli>("neotape-scan") {
        return code;
    }
    let matches = Cli::command().get_matches();
    let sources = collect_ordered_media_sources(&matches);
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(c) => c,
        Err(e) => e.exit(),
    };
    run_cli("neotape-scan", || run(&cli, &sources))
}
