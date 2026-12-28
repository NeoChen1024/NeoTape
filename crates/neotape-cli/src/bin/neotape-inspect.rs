//! `neotape-inspect`: frame-by-frame inspection and full conformance validator.

use std::io::{self, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use clap::{Args, Parser};
use neotape_cli::{
    CliError, CliProgressMode, CliShell, EXIT_ERROR, EXIT_OK, format_media_error_with_hint,
    format_uid_or_none, handle_completions_if_requested, load_signature_policy, payload_kind_name,
    run_cli, spool_total_bytes, start_frame_read_progress,
};
use neotape_core::common::{
    CREATED_UTC_UNSPECIFIED, escape_bytes_for_diagnostic, format_utc_iso8601, hex_encode,
};
use serde::Serialize;
use neotape_core::format::{
    ArchiveEndSideband, ChannelType, FIXED_HEADER_SIZE, FrameHeader, compute_logical_frame_hash,
    decode_header, derive_frame_hash, has_frame_magic,
};
use neotape_core::validate::{
    FrameDecision, FrameValidator, SignaturePolicy, SignatureStatus, ValidationError,
    ValidationMode,
};
use neotape_media::tape::{MediaSource, RecordEvent, RecordReader};
use neotape_session::progress::{
    ProgressRenderMode, TransferCounters, humanize_bytes, resolve_progress_mode, write_diagnostic,
};

#[derive(Debug, Args)]
#[group(required = true, multiple = false)]
struct SingleMedia {
    /// Linux tape device path (for example /dev/nst0).
    #[arg(long, value_name = "DEV", help_heading = "Media Options")]
    tape: Option<PathBuf>,
    /// Spool directory path.
    #[arg(long, value_name = "DIR", help_heading = "Media Options")]
    spool: Option<PathBuf>,
}

impl SingleMedia {
    fn into_source(self) -> MediaSource {
        match (self.tape, self.spool) {
            (Some(p), None) => MediaSource::Tape(p),
            (None, Some(p)) => MediaSource::Spool(p),
            _ => unreachable!("clap group guarantees exactly one media option"),
        }
    }
}

#[derive(Debug, Parser)]
#[expect(clippy::struct_excessive_bools)]
#[command(
    name = "neotape-inspect",
    version,
    about = "Inspect NeoTape frames and run full conformance checks (summary by default)",
    after_help = "Examples:\n  neotape-inspect --tape /dev/nst0 -k backup.pub --require-signed\n  neotape-inspect --spool ./vol1 --no-summary\n  neotape-inspect --spool ./vol1 --json"
)]
struct Cli {
    #[command(flatten)]
    media: SingleMedia,

    /// Trusted signify public key file (repeatable).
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

    /// Print the per-frame table in addition to the summary (or include `frames` in `--json`).
    #[arg(long, help_heading = "Output & Diagnostics")]
    no_summary: bool,

    /// Display exact raw byte counts instead of human-readable sizes.
    #[arg(long, help_heading = "Output & Diagnostics")]
    bytes: bool,

    /// Emit machine-readable JSON output instead of text.
    #[arg(long, help_heading = "Output & Diagnostics")]
    json: bool,

    /// Periodic 1-second progress display mode.
    #[arg(
        long,
        value_enum,
        default_value_t = CliProgressMode::Auto,
        help_heading = "Output & Diagnostics"
    )]
    progress: CliProgressMode,

    /// Enable internal debug diagnostics.
    #[arg(long, help_heading = "Output & Diagnostics")]
    debug: bool,

    /// Print shell completion script (`bash`, `zsh`, or `fish`) to stdout and exit.
    #[arg(long, value_enum, value_name = "SHELL", help_heading = "Output & Diagnostics")]
    completions: Option<CliShell>,
}

#[derive(Serialize)]
struct JsonFrameRow {
    #[serde(rename = "frame")]
    frame_num: u64,
    #[serde(rename = "file")]
    file_num: u64,
    volume_seq: Option<u64>,
    global_seq: Option<u64>,
    slice_seq: Option<u64>,
    channel: &'static str,
    channel_seq: Option<u64>,
    payload_bytes: u64,
    flags: String,
    #[serde(rename = "hash")]
    hash_status: &'static str,
}

#[derive(Default, Serialize)]
struct InspectStats {
    total_frames: u64,
    content_frames: u64,
    catalog_frames: u64,
    archive_end_frames: u64,
    filemarks: u64,
    prefix_records: u64,
    unsigned_frames: u64,
    signed_frames: u64,
    signed_unverified: u64,
    signatures_verified: u64,
    signature_errors: u64,
    replayed_frames: u64,
    total_payload_bytes: u64,
}

fn flags_str(header: &FrameHeader) -> String {
    let mut s = String::new();
    if header.is_end() {
        s.push('E');
    }
    if header.has_sideband() {
        s.push('B');
    }
    if header.is_signed() {
        s.push('!');
    }
    if s.is_empty() {
        s.push('.');
    }
    s
}

fn channel_abbrev(ch: ChannelType) -> &'static str {
    match ch {
        ChannelType::Content => "content ",
        ChannelType::Catalog => "catalog ",
        ChannelType::ArchiveEnd => "arch_end",
    }
}

fn print_separator() {
    println!(
        "------+------+--------+----------+-----------+----------+---------+-------+-------"
    );
}

fn hash_column_status(record: &[u8], header: &FrameHeader) -> &'static str {
    if record.len() != header.record_size() {
        return "SIZE";
    }
    let payload_end =
        FIXED_HEADER_SIZE + usize::try_from(header.frame_payload_size).expect("u32 fits in usize");
    let padding_ok = !record[payload_end..].iter().any(|&b| b != 0);
    let hash_ok = compute_logical_frame_hash(record)
        .is_ok_and(|lh| derive_frame_hash(header.volume_seq_num, &lh) == header.frame_hash);
    if !hash_ok {
        "MISMATCH"
    } else if !padding_ok {
        "PAD"
    } else {
        "OK"
    }
}

fn format_summary_size(bytes: u64, raw_bytes: bool) -> String {
    if raw_bytes {
        format!("{bytes} bytes")
    } else {
        format!("{} ({bytes} bytes)", humanize_bytes(bytes))
    }
}

fn format_table_size(bytes: u64, raw_bytes: bool) -> String {
    if raw_bytes {
        bytes.to_string()
    } else {
        humanize_bytes(bytes)
    }
}

fn print_summary(
    session: &InspectSession,
    raw_bytes: bool,
) {
    let stats = &session.stats;
    println!("\nSummary:");
    println!("  Total frames:      {}", stats.total_frames);
    println!("  Content frames:    {}", stats.content_frames);
    println!("  Catalog frames:    {}", stats.catalog_frames);
    println!("  Archive_end:       {}", stats.archive_end_frames);
    println!("  Filemarks:         {}", stats.filemarks);
    println!("  Prefix records:    {}", stats.prefix_records);
    println!("  Unsigned frames:   {}", stats.unsigned_frames);
    println!("  Signed frames:     {}", stats.signed_frames);
    println!("  Signed unverified: {}", stats.signed_unverified);
    println!("  Signatures valid:  {}", stats.signatures_verified);
    println!("  Signature errors:  {}", stats.signature_errors);

    if let Some(ref hdr) = session.last_header {
        println!("  Archive UID:       {}", hex_encode(&hdr.archive_uid));
        if hdr.has_base_archive() {
            println!(
                "  Base archive UID:  {}",
                format_uid_or_none(&hdr.base_archive_uid)
            );
        }
        println!(
            "  Archive name:      \"{}\"",
            escape_bytes_for_diagnostic(hdr.archive_name.as_bytes())
        );
        println!(
            "  Created UTC:       {}",
            format_utc_iso8601(hdr.created_utc)
        );
        println!("  Payload kind:      {}", payload_kind_name(hdr.payload_kind));
        println!(
            "  Volume block:      {}",
            format_summary_size(u64::try_from(hdr.record_size()).expect("fits"), raw_bytes)
        );
    }
    println!(
        "  Total payload:     {}",
        format_summary_size(stats.total_payload_bytes, raw_bytes)
    );
    if let Some(end) = session.end_summary {
        println!("  End total slices:  {}", end.total_slices);
        println!(
            "  End content size:  {}",
            format_summary_size(end.total_content_bytes, raw_bytes)
        );
        println!("  Archive digest:    {}", hex_encode(&end.archive_digest));
    }
    println!("  Replayed frames:   {}", stats.replayed_frames);
    let completeness =
        if session.starts_at_one && session.saw_archive_end && session.issues.is_empty() {
            "verified"
        } else {
            "unverified (observed records only)"
        };
    println!("  Archive completeness: {completeness}");

    if !session.warnings.is_empty() {
        println!(
            "\nWarnings ({}):",
            session.warnings.len(),
        );
        for warning in &session.warnings {
            println!("  - {warning}");
        }
    }

    if session.issues.is_empty() {
        println!("\nCompliance: PASS");
    } else {
        println!(
            "\nCompliance: FAIL ({} issue{})",
            session.issues.len(),
            if session.issues.len() == 1 { "" } else { "s" }
        );
        for issue in &session.issues {
            println!("  - {issue}");
        }
    }
}

#[derive(Clone, Copy)]
enum InspectOutputMode {
    Summary,
    Table { raw_bytes: bool },
    Json { include_frames: bool },
}

#[derive(Serialize)]
struct InspectJsonArchive {
    archive_uid: String,
    base_archive_uid: Option<String>,
    archive_name: String,
    created_utc: Option<String>,
    payload_kind: &'static str,
    volume_block_bytes: usize,
}

#[derive(Serialize)]
struct InspectJsonArchiveEnd {
    total_slices: u64,
    total_content_bytes: u64,
    archive_digest: String,
}

#[derive(Serialize)]
struct InspectJsonReport<'a> {
    source: &'a str,
    compliance: &'static str,
    archive_completeness: &'static str,
    stats: &'a InspectStats,
    archive: Option<InspectJsonArchive>,
    archive_end: Option<InspectJsonArchiveEnd>,
    warnings: &'a [String],
    issues: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    frames: Option<&'a [JsonFrameRow]>,
}

fn print_json_report(
    source_label: &str,
    session: &InspectSession,
    include_frames: bool,
) -> Result<(), CliError> {
    let completeness =
        if session.starts_at_one && session.saw_archive_end && session.issues.is_empty() {
            "verified"
        } else {
            "unverified"
        };
    let compliance = if session.issues.is_empty() {
        "PASS"
    } else {
        "FAIL"
    };
    let report = InspectJsonReport {
        source: source_label,
        compliance,
        archive_completeness: completeness,
        stats: &session.stats,
        archive: session.last_header.as_ref().map(|hdr| InspectJsonArchive {
            archive_uid: hex_encode(&hdr.archive_uid),
            base_archive_uid: hdr
                .has_base_archive()
                .then(|| hex_encode(&hdr.base_archive_uid)),
            archive_name: hdr.archive_name.clone(),
            created_utc: (hdr.created_utc != CREATED_UTC_UNSPECIFIED)
                .then(|| format_utc_iso8601(hdr.created_utc)),
            payload_kind: payload_kind_name(hdr.payload_kind),
            volume_block_bytes: hdr.record_size(),
        }),
        archive_end: session.end_summary.map(|end| InspectJsonArchiveEnd {
            total_slices: end.total_slices,
            total_content_bytes: end.total_content_bytes,
            archive_digest: hex_encode(&end.archive_digest),
        }),
        warnings: &session.warnings,
        issues: &session.issues,
        frames: include_frames.then_some(session.json_frames.as_slice()),
    };
    let mut out = io::BufWriter::new(io::stdout().lock());
    serde_json::to_writer_pretty(&mut out, &report)
        .map_err(|e| CliError::runtime(format!("failed to write JSON output: {e}")))?;
    writeln!(out).map_err(|e| CliError::runtime(format!("failed to write JSON output: {e}")))?;
    out.flush()
        .map_err(|e| CliError::runtime(format!("failed to flush JSON output: {e}")))
}

struct InspectSession {
    sig_policy: SignaturePolicy,
    debug: bool,
    output_mode: InspectOutputMode,
    validator: Option<FrameValidator>,
    stats: InspectStats,
    starts_at_one: bool,
    saw_archive_end: bool,
    last_prefix_file_num: Option<u64>,
    last_header: Option<FrameHeader>,
    end_summary: Option<ArchiveEndSideband>,
    warnings: Vec<String>,
    issues: Vec<String>,
    json_frames: Vec<JsonFrameRow>,
}

impl InspectSession {
    fn new(sig_policy: SignaturePolicy, debug: bool, output_mode: InspectOutputMode) -> Self {
        Self {
            sig_policy,
            debug,
            output_mode,
            validator: None,
            stats: InspectStats::default(),
            starts_at_one: false,
            saw_archive_end: false,
            last_prefix_file_num: None,
            last_header: None,
            end_summary: None,
            warnings: Vec::new(),
            issues: Vec::new(),
            json_frames: Vec::new(),
        }
    }

    fn record_warning(&mut self, msg: String) {
        write_diagnostic(&format!("neotape-inspect: warning: {msg}"));
        self.warnings.push(msg);
    }

    fn validate_and_tally(&mut self, frame_num: u64, data: &[u8], header: &FrameHeader) {
        let v = self.validator.as_mut().expect("validator initialized");
        match v.validate_record(data) {
            Ok(FrameDecision::Accepted {
                header: valid_hdr,
                is_replay,
                signature_status,
                warnings,
                ..
            }) => {
                for w in warnings {
                    self.record_warning(w);
                }
                if is_replay {
                    self.stats.replayed_frames += 1;
                }
                match signature_status {
                    SignatureStatus::Verified => self.stats.signatures_verified += 1,
                    SignatureStatus::SignedUnverified => self.stats.signed_unverified += 1,
                    SignatureStatus::Unsigned => {
                        if self.sig_policy.keyring().is_some()
                            && !self.sig_policy.requires_signed()
                            && self.stats.unsigned_frames == 1
                        {
                            self.record_warning(
                                "unsigned frame accepted because --require-signed is not set; pass --require-signed to require authentication"
                                    .to_owned(),
                            );
                        }
                    }
                }
                if valid_hdr.channel_type == ChannelType::ArchiveEnd {
                    self.saw_archive_end = true;
                    if let Ok(sb) = ArchiveEndSideband::decode(&valid_hdr.sideband_data) {
                        self.end_summary = Some(sb);
                    }
                }
                self.last_header = Some(valid_hdr);
            }
            Ok(_) => {}
            Err(err) => {
                if matches!(err, ValidationError::Signature(_)) {
                    self.stats.signature_errors += 1;
                }
                self.issues.push(format!("Frame #{frame_num}: {err}"));
                self.last_header = Some(header.clone());
            }
        }
    }

    fn record_prefix(&mut self, len_u64: u64, file_num: u64) {
        self.stats.prefix_records += 1;
        self.last_prefix_file_num = Some(file_num);
        match self.output_mode {
            InspectOutputMode::Table { raw_bytes } => {
                println!(
                    "  {:>3} | {:>4} | {:>6} | {:>8} | {:>9} | {:>8} | {:>7} | {:>5} | {:>5}",
                    "",
                    file_num,
                    "",
                    "",
                    "prefix",
                    "",
                    format_table_size(len_u64, raw_bytes),
                    "",
                    ""
                );
            }
            InspectOutputMode::Json {
                include_frames: true,
            } => {
                self.json_frames.push(JsonFrameRow {
                    frame_num: 0,
                    file_num,
                    volume_seq: None,
                    global_seq: None,
                    slice_seq: None,
                    channel: "prefix",
                    channel_seq: None,
                    payload_bytes: len_u64,
                    flags: String::new(),
                    hash_status: "",
                });
            }
            InspectOutputMode::Summary
            | InspectOutputMode::Json {
                include_frames: false,
            } => {}
        }
    }

    fn record_frame_output(
        &mut self,
        frame_num: u64,
        file_num: u64,
        header: &FrameHeader,
        flags: String,
        hash_status: &'static str,
    ) {
        let payload_u64 = u64::from(header.frame_payload_size);
        match self.output_mode {
            InspectOutputMode::Table { raw_bytes } => {
                println!(
                    "  {:>3} | {:>4} | {:>6} | {:>8} | {:>9} | {:>8} | {:>7} | {:>5} | {:>5}",
                    frame_num,
                    file_num,
                    header.global_frame_seq_num,
                    header.slice_seq_num,
                    channel_abbrev(header.channel_type),
                    header.channel_frame_seq_num,
                    format_table_size(payload_u64, raw_bytes),
                    flags,
                    hash_status
                );
            }
            InspectOutputMode::Json {
                include_frames: true,
            } => {
                self.json_frames.push(JsonFrameRow {
                    frame_num,
                    file_num,
                    volume_seq: Some(header.volume_seq_num),
                    global_seq: Some(header.global_frame_seq_num),
                    slice_seq: Some(header.slice_seq_num),
                    channel: channel_abbrev(header.channel_type).trim(),
                    channel_seq: Some(header.channel_frame_seq_num),
                    payload_bytes: payload_u64,
                    flags,
                    hash_status,
                });
            }
            InspectOutputMode::Summary
            | InspectOutputMode::Json {
                include_frames: false,
            } => {}
        }
    }

    fn process_record(&mut self, data: &[u8], file_num: u64) -> Result<(), CliError> {
        if self.stats.total_frames == 0 && !has_frame_magic(data) {
            self.record_prefix(u64::try_from(data.len()).expect("usize fits in u64"), file_num);
            return Ok(());
        }

        self.stats.total_frames += 1;
        let frame_num = self.stats.total_frames;

        // Genuine BOT recovery bundles occupy their own tape file before a filemark; a
        // non-NeoTape record sharing the same tape file as the first NeoTape frame indicates
        // damaged or zeroed leading frame(s).
        if frame_num == 1 && self.last_prefix_file_num == Some(file_num) {
            self.issues.push(format!(
                "Frame #1: non-NeoTape record(s) preceded the first NeoTape frame in the same tape file (file {file_num}); leading frame(s) may be corrupted"
            ));
        }

        let header = match decode_header(data) {
            Ok(h) => h,
            Err(e) => {
                self.issues
                    .push(format!("Frame #{frame_num}: header parse error: {e}"));
                match self.output_mode {
                    InspectOutputMode::Table { .. } => {
                        println!(
                            "  {:>3} | {:>4} | {:>6} | {:>8} | {:>9} | {:>8} | {:>7} | {:>5} | FAIL",
                            frame_num, file_num, "-", "-", "-", "-", "-", "-"
                        );
                    }
                    InspectOutputMode::Json {
                        include_frames: true,
                    } => {
                        self.json_frames.push(JsonFrameRow {
                            frame_num,
                            file_num,
                            volume_seq: None,
                            global_seq: None,
                            slice_seq: None,
                            channel: "invalid",
                            channel_seq: None,
                            payload_bytes: 0,
                            flags: String::new(),
                            hash_status: "FAIL",
                        });
                    }
                    InspectOutputMode::Summary
                    | InspectOutputMode::Json {
                        include_frames: false,
                    } => {}
                }
                return Ok(());
            }
        };

        if self.validator.is_none() {
            self.starts_at_one = header.global_frame_seq_num == 1;
            if self.stats.prefix_records > 0 && header.volume_seq_num == 1 && !self.starts_at_one {
                self.issues.push(format!(
                    "Frame #{frame_num}: non-NeoTape prefix preceded volume 1 starting at global_frame_seq_num={} instead of 1; leading tape file may be corrupted",
                    header.global_frame_seq_num
                ));
            }
            let v = if self.starts_at_one {
                FrameValidator::new(ValidationMode::Normal, self.sig_policy.clone())
            } else {
                FrameValidator::new_mid_archive(ValidationMode::Normal, self.sig_policy.clone())
            }
            .map_err(|e| CliError::runtime(e.to_string()))?;
            self.validator = Some(v);
        }

        let hash_status = hash_column_status(data, &header);
        self.stats.total_payload_bytes += u64::from(header.frame_payload_size);
        match header.channel_type {
            ChannelType::Content => self.stats.content_frames += 1,
            ChannelType::Catalog => self.stats.catalog_frames += 1,
            ChannelType::ArchiveEnd => self.stats.archive_end_frames += 1,
        }
        if header.is_signed() {
            self.stats.signed_frames += 1;
        } else {
            self.stats.unsigned_frames += 1;
        }
        if self.debug {
            write_diagnostic(&format!(
                "neotape-inspect: frame #{frame_num} file={file_num} gseq={} slice={} ch={:?} ch_seq={} vol={} payload={}",
                header.global_frame_seq_num,
                header.slice_seq_num,
                header.channel_type,
                header.channel_frame_seq_num,
                header.volume_seq_num,
                header.frame_payload_size
            ));
        }

        let flags = flags_str(&header);
        self.validate_and_tally(frame_num, data, &header);
        self.record_frame_output(frame_num, file_num, &header, flags, hash_status);
        Ok(())
    }
}

fn inspect_media_loop(
    reader: &mut RecordReader,
    session: &mut InspectSession,
    counters: &TransferCounters,
    print_table: bool,
    is_tape: bool,
) -> Result<(), CliError> {
    loop {
        let event = match reader.next_record() {
            Ok(ev) => ev,
            Err(e) => {
                // Record mid-scan media faults as compliance issues so summary / JSON output
                // still reports everything inspected before the failure and exits 1.
                session.issues.push(format!(
                    "Media read error: {}",
                    format_media_error_with_hint(&e, is_tape)
                ));
                break;
            }
        };
        match event {
            RecordEvent::End => break,
            RecordEvent::Filemark { .. } => {
                session.stats.filemarks += 1;
                if print_table {
                    println!(
                        "  {:>3} | {:>4} | {:>6} | {:>8} | {:>9} | {:>8} | {:>7} | {:>5} | {:>5}",
                        "", "", "", "", "filemark", "", "", "", ""
                    );
                }
            }
            RecordEvent::Record { data, file_num, .. } => {
                counters.input_bytes.fetch_add(
                    u64::try_from(data.len()).expect("usize fits in u64"),
                    Ordering::Relaxed,
                );
                session.process_record(&data, file_num)?;
                counters
                    .items
                    .store(session.stats.total_frames, Ordering::Relaxed);
                if let Some(ref hdr) = session.last_header {
                    counters
                        .volume
                        .store(hdr.volume_seq_num, Ordering::Relaxed);
                    counters.slice.store(hdr.slice_seq_num, Ordering::Relaxed);
                    counters
                        .frame
                        .store(hdr.global_frame_seq_num, Ordering::Relaxed);
                }
            }
        }
    }
    Ok(())
}

fn run(cli: Cli) -> Result<u8, CliError> {
    let _ = cli.completions;
    let sig_policy = load_signature_policy(&cli.verify_keys, cli.require_signed)?;
    let source = cli.media.into_source();
    let output_mode = if cli.json {
        InspectOutputMode::Json {
            include_frames: cli.no_summary,
        }
    } else if cli.no_summary {
        InspectOutputMode::Table {
            raw_bytes: cli.bytes,
        }
    } else {
        InspectOutputMode::Summary
    };
    let print_table = matches!(output_mode, InspectOutputMode::Table { .. });
    let collect_json_frames = matches!(
        output_mode,
        InspectOutputMode::Json {
            include_frames: true
        }
    );
    // Only suppress auto TTY progress when per-frame rows stream to stdout during scanning.
    let render_mode = resolve_progress_mode(cli.progress.into(), print_table);
    let total_bytes = if render_mode == ProgressRenderMode::Disabled {
        None
    } else {
        spool_total_bytes(std::slice::from_ref(&source))
    };
    let is_tape = matches!(source, MediaSource::Tape(_));
    let (mut reader, open_warnings) = RecordReader::open_with_warnings(&source)
        .map_err(|e| CliError::runtime(format_media_error_with_hint(&e, is_tape)))?;
    let mut session = InspectSession::new(sig_policy, cli.debug, output_mode);
    for w in open_warnings {
        session.record_warning(w);
    }

    let counters = Arc::new(TransferCounters::default());
    let mut progress =
        start_frame_read_progress(Arc::clone(&counters), render_mode, total_bytes, false);

    if print_table {
        println!("Source: {}", source.display_label());
        println!();
        println!(
            "  {:>3} | {:>4} | {:>6} | {:>8} | {:>9} | {:>8} | {:>7} | {:>5} | {:>5}",
            "#", "File", "GblSeq", "SliceSeq", "Channel", "ChFrmSeq", "Payload", "Flags", "Hash"
        );
        print_separator();
    }

    inspect_media_loop(&mut reader, &mut session, &counters, print_table, is_tape)?;

    if let Some(ref mut p) = progress {
        p.stop();
    }

    if session.stats.total_frames == 0 && session.issues.is_empty() {
        session
            .issues
            .push("no NeoTape frames found on medium".to_owned());
    }

    if cli.json {
        print_json_report(&source.display_label(), &session, collect_json_frames)?;
    } else {
        if print_table {
            print_separator();
        } else {
            println!("Source: {}", source.display_label());
        }
        print_summary(&session, cli.bytes);
    }

    Ok(if session.issues.is_empty() {
        EXIT_OK
    } else {
        EXIT_ERROR
    })
}

fn main() -> ExitCode {
    if let Some(code) = handle_completions_if_requested::<Cli>("neotape-inspect") {
        return code;
    }
    let cli = Cli::parse();
    run_cli("neotape-inspect", || run(cli))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io;

    use neotape_core::format::{FLAG_END, PayloadKind, build_record, default_header_template};
    use neotape_media::ioctl::{GMT_ONLINE, TapeStatus};
    use neotape_media::tape::{MediaDevice, MediaError};

    #[derive(Debug)]
    struct MidErrorTape {
        events: VecDeque<Result<RecordEvent, MediaError>>,
    }

    impl MediaDevice for MidErrorTape {
        fn device_label(&self) -> &'static str {
            "mock-mid-err"
        }
        fn read_record(&mut self) -> Result<RecordEvent, MediaError> {
            self.events.pop_front().unwrap_or(Ok(RecordEvent::End))
        }
        fn write_record(&mut self, _data: &[u8]) -> Result<(), MediaError> {
            Ok(())
        }
        fn write_filemark(&mut self, _count: i32) -> Result<(), MediaError> {
            Ok(())
        }
        fn rewind(&mut self) -> Result<(), MediaError> {
            Ok(())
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

    #[test]
    fn mid_scan_media_error_records_issue_instead_of_aborting_summary() {
        let mut h1 = default_header_template(
            PayloadKind::Raw,
            4,
            "mid-err".to_owned(),
            [0x77u8; 32],
            [0u8; 32],
            1_718_400_000,
        );
        h1.slice_seq_num = 1;
        h1.global_frame_seq_num = 1;
        h1.channel_frame_seq_num = 1;
        h1.volume_seq_num = 1;
        h1.flags = FLAG_END;
        let (f1, _, _) =
            build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h1, b"ok-frame", None).unwrap();

        let mock = MidErrorTape {
            events: VecDeque::from([
                Ok(RecordEvent::Record {
                    data: f1,
                    file_num: 0,
                    source_name: "mock".to_owned(),
                }),
                Err(MediaError::io(
                    "mock-mid-err",
                    "read",
                    io::Error::from_raw_os_error(libc::EIO),
                )),
            ]),
        };
        let mut reader = RecordReader::from_device(Box::new(mock));
        let mut session = InspectSession::new(
            SignaturePolicy::IntegrityOnly,
            false,
            InspectOutputMode::Summary,
        );
        let counters = TransferCounters::default();
        inspect_media_loop(&mut reader, &mut session, &counters, false, true).unwrap();
        assert_eq!(session.stats.total_frames, 1);
        assert_eq!(session.issues.len(), 1);
        assert!(
            session.issues[0].contains("Media read error:"),
            "unexpected issue: {:?}",
            session.issues
        );
    }
}
