//! `neotape-inspect`: frame-by-frame inspection and full conformance validator.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use clap::{Args, Parser};
use neotape_cli::{
    CliError, CliProgressMode, EXIT_ERROR, EXIT_OK, format_uid_or_none, load_signature_policy,
    payload_kind_name, run_cli, spool_total_bytes, start_frame_read_progress,
};
use neotape_core::common::{escape_bytes_for_diagnostic, format_utc_iso8601, hex_encode};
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
    ProgressRenderMode, TransferCounters, resolve_progress_mode, write_diagnostic,
};

#[derive(Debug, Args)]
#[group(required = true, multiple = false)]
struct SingleMedia {
    /// Linux tape device path (for example /dev/nst0).
    #[arg(long, value_name = "DEV")]
    tape: Option<PathBuf>,
    /// Spool directory path.
    #[arg(long, value_name = "DIR")]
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
#[command(
    name = "neotape-inspect",
    version,
    about = "Inspect every NeoTape frame header and run full conformance checks"
)]
struct Cli {
    #[command(flatten)]
    media: SingleMedia,

    /// Trusted signify public key file (repeatable).
    #[arg(short = 'k', long = "verify-key", value_name = "FILE.pub")]
    verify_keys: Vec<PathBuf>,

    /// Reject unsigned or untrusted frames (requires at least one --verify-key).
    #[arg(long)]
    require_signed: bool,

    /// Periodic 1-second progress display mode.
    #[arg(long, value_enum, default_value_t = CliProgressMode::Auto)]
    progress: CliProgressMode,

    /// Enable internal debug diagnostics.
    #[arg(long)]
    debug: bool,
}

#[derive(Default)]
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

fn print_summary(
    stats: &InspectStats,
    last_header: Option<&FrameHeader>,
    end_summary: Option<ArchiveEndSideband>,
    starts_at_one: bool,
    saw_archive_end: bool,
    issues: &[String],
) {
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

    if let Some(hdr) = last_header {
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
        println!("  Volume block:      {} bytes", hdr.record_size());
    }
    println!("  Total payload:     {} bytes", stats.total_payload_bytes);
    if let Some(end) = end_summary {
        println!("  End total slices:  {}", end.total_slices);
        println!("  End content size:  {} bytes", end.total_content_bytes);
        println!("  Archive digest:    {}", hex_encode(&end.archive_digest));
    }
    println!("  Replayed frames:   {}", stats.replayed_frames);
    let completeness = if starts_at_one && saw_archive_end && issues.is_empty() {
        "verified"
    } else {
        "unverified (observed records only)"
    };
    println!("  Archive completeness: {completeness}");

    if issues.is_empty() {
        println!("\nCompliance: PASS");
    } else {
        println!(
            "\nCompliance: FAIL ({} issue{})",
            issues.len(),
            if issues.len() == 1 { "" } else { "s" }
        );
        for issue in issues {
            println!("  - {issue}");
        }
    }
}

struct InspectSession {
    sig_policy: SignaturePolicy,
    debug: bool,
    validator: Option<FrameValidator>,
    stats: InspectStats,
    starts_at_one: bool,
    saw_archive_end: bool,
    last_header: Option<FrameHeader>,
    end_summary: Option<ArchiveEndSideband>,
    issues: Vec<String>,
}

impl InspectSession {
    fn new(sig_policy: SignaturePolicy, debug: bool) -> Self {
        Self {
            sig_policy,
            debug,
            validator: None,
            stats: InspectStats::default(),
            starts_at_one: false,
            saw_archive_end: false,
            last_header: None,
            end_summary: None,
            issues: Vec::new(),
        }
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
                    write_diagnostic(&format!("neotape-inspect: warning: {w}"));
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
                            write_diagnostic(
                                "neotape-inspect: warning: unsigned frame accepted because --require-signed is not set; pass --require-signed to require authentication",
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

    fn process_record(&mut self, data: &[u8], file_num: u64) -> Result<(), CliError> {
        if self.stats.total_frames == 0 && !has_frame_magic(data) {
            self.stats.prefix_records += 1;
            println!(
                "  {:>3} | {:>4} | {:>6} | {:>8} | {:>9} | {:>8} | {:>7} | {:>5} | {:>5}",
                "",
                file_num,
                "",
                "",
                "prefix",
                "",
                data.len(),
                "",
                ""
            );
            return Ok(());
        }

        self.stats.total_frames += 1;
        let frame_num = self.stats.total_frames;

        let header = match decode_header(data) {
            Ok(h) => h,
            Err(e) => {
                self.issues
                    .push(format!("Frame #{frame_num}: header parse error: {e}"));
                println!(
                    "  {:>3} | {:>4} | {:>6} | {:>8} | {:>9} | {:>8} | {:>7} | {:>5} | FAIL",
                    frame_num, file_num, "-", "-", "-", "-", "-", "-"
                );
                return Ok(());
            }
        };

        if self.validator.is_none() {
            self.starts_at_one = header.global_frame_seq_num == 1;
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

        self.validate_and_tally(frame_num, data, &header);
        println!(
            "  {:>3} | {:>4} | {:>6} | {:>8} | {:>9} | {:>8} | {:>7} | {:>5} | {:>5}",
            frame_num,
            file_num,
            header.global_frame_seq_num,
            header.slice_seq_num,
            channel_abbrev(header.channel_type),
            header.channel_frame_seq_num,
            header.frame_payload_size,
            flags_str(&header),
            hash_status
        );
        Ok(())
    }
}

fn run(cli: Cli) -> Result<u8, CliError> {
    let sig_policy = load_signature_policy(&cli.verify_keys, cli.require_signed)?;
    let source = cli.media.into_source();
    let render_mode = resolve_progress_mode(cli.progress.into(), true);
    let total_bytes = if render_mode == ProgressRenderMode::Disabled {
        None
    } else {
        spool_total_bytes(std::slice::from_ref(&source))
    };
    let mut reader = RecordReader::open(&source).map_err(|e| CliError::runtime(e.to_string()))?;
    let mut session = InspectSession::new(sig_policy, cli.debug);

    let counters = Arc::new(TransferCounters::default());
    let mut progress =
        start_frame_read_progress(Arc::clone(&counters), render_mode, total_bytes, false);

    println!("Source: {}", source.display_label());
    println!();
    println!(
        "  {:>3} | {:>4} | {:>6} | {:>8} | {:>9} | {:>8} | {:>7} | {:>5} | {:>5}",
        "#", "File", "GblSeq", "SliceSeq", "Channel", "ChFrmSeq", "Payload", "Flags", "Hash"
    );
    print_separator();

    loop {
        match reader
            .next_record()
            .map_err(|e| CliError::runtime(e.to_string()))?
        {
            RecordEvent::End => break,
            RecordEvent::Filemark { .. } => {
                session.stats.filemarks += 1;
                println!(
                    "  {:>3} | {:>4} | {:>6} | {:>8} | {:>9} | {:>8} | {:>7} | {:>5} | {:>5}",
                    "", "", "", "", "filemark", "", "", "", ""
                );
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

    if let Some(ref mut p) = progress {
        p.stop();
    }

    if session.stats.total_frames == 0 {
        session
            .issues
            .push("no NeoTape frames found on medium".to_owned());
    }

    print_separator();
    print_summary(
        &session.stats,
        session.last_header.as_ref(),
        session.end_summary,
        session.starts_at_one,
        session.saw_archive_end,
        &session.issues,
    );

    Ok(if session.issues.is_empty() {
        EXIT_OK
    } else {
        EXIT_ERROR
    })
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    run_cli("neotape-inspect", || run(cli))
}
