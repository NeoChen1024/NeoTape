//! `neotape-read`: short-lived per-volume media reader client forwarding to `neotape-extractor`.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use clap::{Args, Parser};
use neotape_cli::{
    CliError, CliProgressMode, CliShell, EXIT_OK, finalize_eject_after_completion,
    format_media_error_with_hint, handle_completions_if_requested, run_cli, spool_total_bytes,
    start_frame_read_progress,
};
use neotape_core::format::{
    ChannelType, has_frame_magic, raw_header_archive_uid, verify_record_integrity,
};
use neotape_core::protocol::{
    MAX_REPLAY_WINDOW, Message, MessageType, SelectSlicesRequest, decode_ack_frame,
    decode_next_frame, decode_select_slices,
};
use neotape_media::socket::{SocketStream, parse_endpoint};
use neotape_media::tape::{MediaSource, RecordEvent, RecordReader};
use neotape_session::progress::{
    ProgressRenderMode, TransferCounters, resolve_progress_mode, write_diagnostic,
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
            _ => unreachable!("clap group guarantees exactly one source"),
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "neotape-read",
    version,
    about = "Read one volume of NeoTape records from tape or spool and forward to neotape-extractor",
    after_help = "Examples:\n  neotape-read -c tcp://127.0.0.1:9001 --tape /dev/nst0 --eject\n  neotape-read -c unix:///tmp/ext.sock --spool ./vol1"
)]
struct Cli {
    #[command(flatten)]
    media: SingleMedia,

    /// Rewind and eject the tape cartridge after reading the volume (`--tape` only).
    #[arg(long, help_heading = "Media Options")]
    eject: bool,

    /// Extractor server socket address (`tcp://host:port` or `unix:///path`).
    #[arg(
        short = 'c',
        long,
        value_name = "ADDR",
        required = true,
        help_heading = "Connection Options"
    )]
    connect: String,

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

const OFF_GLOBAL_FRAME_SEQ_NUM: usize = 192;

fn raw_global_seq(data: &[u8]) -> u64 {
    if data.len() >= OFF_GLOBAL_FRAME_SEQ_NUM + 8 {
        let bytes: [u8; 8] = data[OFF_GLOBAL_FRAME_SEQ_NUM..OFF_GLOBAL_FRAME_SEQ_NUM + 8]
            .try_into()
            .expect("8 bytes");
        u64::from_le_bytes(bytes)
    } else {
        0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaReadState {
    Reading { ignore_archive_end_stop: bool },
    AwaitingArchiveEndClose,
    DrainingAfterEof,
}

struct ReadSession {
    credits: u64,
    pending_acks: VecDeque<u64>,
    state: MediaReadState,
    select: Option<SelectSlicesRequest>,
    received_next_frame: bool,
    forwarded_any: bool,
    debug: bool,
}

impl ReadSession {
    fn reject(stream: &mut SocketStream, text: &str) -> CliError {
        let _ = stream.send_error(text);
        CliError::runtime(text)
    }

    fn handle_message(
        &mut self,
        stream: &mut SocketStream,
        msg: &Message,
    ) -> Result<(), CliError> {
        match msg.msg_type {
            MessageType::SelectSlices => {
                if self.forwarded_any || self.select.is_some() || self.received_next_frame {
                    return Err(Self::reject(
                        stream,
                        "select_slices is only valid once before the initial next_frame",
                    ));
                }
                let Ok(req) = decode_select_slices(&msg.payload) else {
                    return Err(Self::reject(stream, "invalid select_slices payload"));
                };
                if self.debug {
                    write_diagnostic(&format!(
                        "neotape-read: received select_slices uid={} slices={}",
                        req.archive_uid.map_or_else(
                            || "any".to_owned(),
                            |u| neotape_core::common::hex_encode(&u)
                        ),
                        req.slices
                            .as_ref()
                            .map_or_else(|| "all".to_owned(), ToString::to_string)
                    ));
                }
                self.select = Some(req);
                Ok(())
            }
            MessageType::NextFrame => {
                let Ok(credit) = decode_next_frame(&msg.payload) else {
                    return Err(Self::reject(stream, "invalid next_frame credit payload"));
                };
                self.received_next_frame = true;
                if self.state == MediaReadState::AwaitingArchiveEndClose
                    && self.pending_acks.is_empty()
                {
                    // Extractor granted another credit after acking archive_end (for example
                    // salvage mode skipped an untrusted archive_end): resume reading media.
                    self.state = MediaReadState::Reading {
                        ignore_archive_end_stop: true,
                    };
                }
                if matches!(self.state, MediaReadState::Reading { .. }) {
                    self.credits = self
                        .credits
                        .checked_add(u64::from(credit))
                        .ok_or_else(|| Self::reject(stream, "next_frame credit overflow"))?;
                }
                Ok(())
            }
            MessageType::AckFrame => {
                let Ok(gseq) = decode_ack_frame(&msg.payload) else {
                    return Err(Self::reject(stream, "invalid ack_frame payload"));
                };
                if self.pending_acks.front() != Some(&gseq) {
                    return Err(Self::reject(
                        stream,
                        "ack_frame does not match the sent record",
                    ));
                }
                self.pending_acks.pop_front();
                if self.debug {
                    write_diagnostic(&format!("neotape-read: acked global_seq={gseq}"));
                }
                Ok(())
            }
            MessageType::Error => {
                let text = String::from_utf8_lossy(&msg.payload);
                let msg = if text.is_empty() {
                    "extractor reported error"
                } else {
                    text.as_ref()
                };
                Err(CliError::runtime(msg))
            }
            other => Err(Self::reject(
                stream,
                &format!("unexpected message type {other:?}"),
            )),
        }
    }

    fn fail_on_disconnect(&self) -> CliError {
        if self.pending_acks.is_empty() {
            CliError::runtime("unexpected disconnect before archive_end acknowledgement")
        } else {
            CliError::runtime("unexpected disconnect after frame_record")
        }
    }

    fn drain_readable(&mut self, stream: &mut SocketStream) -> Result<bool, CliError> {
        while stream
            .is_readable()
            .map_err(|e| CliError::runtime(e.to_string()))?
        {
            let msg = stream
                .read_message()
                .map_err(|e| CliError::runtime(e.to_string()))?;
            let Some(msg) = msg else {
                if !matches!(self.state, MediaReadState::Reading { .. })
                    && self.pending_acks.is_empty()
                {
                    return Ok(true);
                }
                return Err(self.fail_on_disconnect());
            };
            self.handle_message(stream, &msg)?;
            if self.state == MediaReadState::DrainingAfterEof && self.pending_acks.is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

struct ForwardedRecord {
    data: Vec<u8>,
    ack_seq: u64,
    volume_seq: u64,
    slice_seq: u64,
    stop_media_after_send: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum TailSkipState {
    #[default]
    Normal,
    PendingSkipCurrentFile,
    SkippingUnselectedTail,
}

#[derive(Default)]
struct ReadMediaState {
    saw_neotape_frame: bool,
    entered_target_archive: bool,
    tail_skip: TailSkipState,
    filemarks: u64,
    skipped_prefix_records: u64,
    skipped_tapefiles: u64,
    /// When the previously forwarded record ended a selected slice (`END = 1`), we are still
    /// positioned inside that tape file before its filemark, ready to `MTFSF` to the next target.
    pending_seek_after_slice: Option<u64>,
    /// Tracks an active multi-file fast skip `(target_uid, max_intermediate_files)` so an
    /// overshoot into EOD or a following appended archive probes backward for `archive_end`.
    last_multi_skip: Option<([u8; 32], u64)>,
    /// Records already read via 1-record lookahead that must be forwarded in order.
    pending_forward: VecDeque<ForwardedRecord>,
}

enum SelectedRecordAction {
    Forward(ForwardedRecord),
    SkipFiles(u64),
    StopVolume,
}

fn decide_selected_record(
    req: &mut SelectSlicesRequest,
    hdr: &neotape_core::format::FrameHeader,
    data: Vec<u8>,
    media_state: &mut ReadMediaState,
    debug: bool,
) -> SelectedRecordAction {
    if let Some(want_uid) = req.archive_uid {
        if hdr.archive_uid != want_uid {
            return SelectedRecordAction::SkipFiles(1);
        }
    } else if req.slices.is_some() {
        // Lock seeking on this volume to the first encountered archive so fast skips cannot
        // wander across an appended archive boundary.
        req.archive_uid = Some(hdr.archive_uid);
    }
    media_state.entered_target_archive = true;

    let Some(ref sel) = req.slices else {
        return SelectedRecordAction::Forward(ForwardedRecord {
            data,
            ack_seq: hdr.global_frame_seq_num,
            volume_seq: hdr.volume_seq_num,
            slice_seq: hdr.slice_seq_num,
            stop_media_after_send: hdr.channel_type == ChannelType::ArchiveEnd,
        });
    };

    match hdr.channel_type {
        ChannelType::Catalog => {
            let Some(target) = sel.min_slice() else {
                return SelectedRecordAction::StopVolume;
            };
            if debug {
                write_diagnostic(&format!(
                    "neotape-read: fast-skipping {target} tape file(s) past catalog to slice {target}"
                ));
            }
            SelectedRecordAction::SkipFiles(target)
        }
        ChannelType::ArchiveEnd => SelectedRecordAction::Forward(ForwardedRecord {
            data,
            ack_seq: hdr.global_frame_seq_num,
            volume_seq: hdr.volume_seq_num,
            slice_seq: hdr.slice_seq_num,
            stop_media_after_send: true,
        }),
        ChannelType::Content => {
            let cur = hdr.slice_seq_num;
            if sel.contains(cur) {
                let last_selected_end = hdr.is_end() && sel.next_at_or_after(cur + 1).is_none();
                if hdr.is_end() {
                    media_state.pending_seek_after_slice = Some(cur);
                }
                return SelectedRecordAction::Forward(ForwardedRecord {
                    data,
                    ack_seq: hdr.global_frame_seq_num,
                    volume_seq: hdr.volume_seq_num,
                    slice_seq: cur,
                    stop_media_after_send: last_selected_end,
                });
            }
            if let Some(next_target) = sel.next_at_or_after(cur + 1) {
                let delta = next_target - cur;
                if debug {
                    write_diagnostic(&format!(
                        "neotape-read: fast-skipping {delta} tape file(s) from slice {cur} to slice {next_target}"
                    ));
                }
                return SelectedRecordAction::SkipFiles(delta);
            }
            // `cur` is past every remaining selected slice. Forward the first such record once
            // so strict mode reports or recovers wrong volumes; if extractor keeps pulling
            // (`--salvage` after a damaged END on the final selected slice), skip remaining
            // unselected tape files until `archive_end`.
            if media_state.tail_skip == TailSkipState::SkippingUnselectedTail {
                return SelectedRecordAction::SkipFiles(1);
            }
            media_state.tail_skip = TailSkipState::PendingSkipCurrentFile;
            SelectedRecordAction::Forward(ForwardedRecord {
                data,
                ack_seq: hdr.global_frame_seq_num,
                volume_seq: hdr.volume_seq_num,
                slice_seq: cur,
                stop_media_after_send: false,
            })
        }
    }
}

fn probe_overshot_archive_end(
    reader: &mut RecordReader,
    target_uid: &[u8; 32],
    max_steps: u64,
) -> Result<Option<ForwardedRecord>, CliError> {
    let Some(data) = reader
        .probe_skipped_archive_end(target_uid, max_steps)
        .map_err(|e| CliError::runtime(e.to_string()))?
    else {
        return Ok(None);
    };
    let Ok((hdr, _)) = verify_record_integrity(&data) else {
        return Ok(None);
    };
    Ok(Some(ForwardedRecord {
        data,
        ack_seq: hdr.global_frame_seq_num,
        volume_seq: hdr.volume_seq_num,
        slice_seq: hdr.slice_seq_num,
        stop_media_after_send: true,
    }))
}

fn apply_pending_media_seek(
    reader: &mut RecordReader,
    media_state: &mut ReadMediaState,
    select: Option<&SelectSlicesRequest>,
    debug: bool,
) -> Result<bool, CliError> {
    if media_state.tail_skip == TailSkipState::PendingSkipCurrentFile {
        media_state.tail_skip = TailSkipState::SkippingUnselectedTail;
        reader
            .skip_file()
            .map_err(|e| CliError::runtime(e.to_string()))?;
        media_state.skipped_tapefiles += 1;
    }
    if let Some(ended_slice) = media_state.pending_seek_after_slice.take()
        && let Some(req) = select
        && let Some(ref sel) = req.slices
    {
        let Some(next_target) = sel.next_at_or_after(ended_slice + 1) else {
            return Ok(false);
        };
        if next_target > ended_slice + 1 {
            let delta = next_target - ended_slice;
            if debug {
                write_diagnostic(&format!(
                    "neotape-read: fast-skipping {delta} tape file(s) from slice {ended_slice} to slice {next_target}"
                ));
            }
            reader
                .skip_files(delta)
                .map_err(|e| CliError::runtime(e.to_string()))?;
            media_state.skipped_tapefiles += delta;
            if let Some(uid) = req.archive_uid {
                media_state.last_multi_skip = Some((uid, delta - 1));
            }
        }
    }
    Ok(true)
}

fn corrupt_forwarded_record(data: Vec<u8>) -> ForwardedRecord {
    ForwardedRecord {
        ack_seq: raw_global_seq(&data),
        data,
        volume_seq: 0,
        slice_seq: 0,
        stop_media_after_send: false,
    }
}

enum ProbeResolution {
    Forward(ForwardedRecord),
    Continue,
    Stop,
}

fn apply_skip_files(
    reader: &mut RecordReader,
    media_state: &mut ReadMediaState,
    req: &SelectSlicesRequest,
    hdr: &neotape_core::format::FrameHeader,
    n: u64,
) -> Result<(), CliError> {
    reader
        .skip_files(n)
        .map_err(|e| CliError::runtime(e.to_string()))?;
    media_state.skipped_tapefiles += n;
    if n > 1
        && let Some(uid) = req.archive_uid
        && hdr.archive_uid == uid
    {
        media_state.last_multi_skip = Some((uid, n - 1));
    }
    Ok(())
}

/// Resolve a damaged (or magic-corrupted) first record of a tape file using the immediately
/// following record from the same tape file so damaged target headers (including UID or magic
/// bit flips) are never misclassified as foreign/BOT files and skipped.
fn resolve_corrupt_head_with_probe(
    reader: &mut RecordReader,
    media_state: &mut ReadMediaState,
    req: &mut SelectSlicesRequest,
    first_corrupt: Vec<u8>,
    second_data: Vec<u8>,
    debug: bool,
) -> Result<ProbeResolution, CliError> {
    if let Ok((hdr2, _)) = verify_record_integrity(&second_data) {
        if let Some(want_uid) = req.archive_uid
            && hdr2.archive_uid != want_uid
        {
            write_diagnostic(
                "neotape-read: warning: skipping corrupt non-target tape file while searching for selected archive_uid",
            );
            reader
                .skip_file()
                .map_err(|e| CliError::runtime(e.to_string()))?;
            media_state.skipped_tapefiles += 1;
            return Ok(ProbeResolution::Continue);
        }
        return match decide_selected_record(req, &hdr2, second_data, media_state, debug) {
            SelectedRecordAction::Forward(fwd2) => {
                media_state.pending_forward.push_back(fwd2);
                Ok(ProbeResolution::Forward(corrupt_forwarded_record(
                    first_corrupt,
                )))
            }
            SelectedRecordAction::SkipFiles(n) => {
                apply_skip_files(reader, media_state, req, &hdr2, n)?;
                Ok(ProbeResolution::Continue)
            }
            SelectedRecordAction::StopVolume => Ok(ProbeResolution::Stop),
        };
    }

    // Both the first and second records failed integrity; skip as foreign only if an explicit
    // archive_uid is requested and neither record's raw UID header matches it.
    let matches_target = req.archive_uid.is_none_or(|want_uid| {
        raw_header_archive_uid(&first_corrupt) == Some(&want_uid)
            || raw_header_archive_uid(&second_data) == Some(&want_uid)
    });
    if !matches_target {
        write_diagnostic(
            "neotape-read: warning: skipping corrupt non-target tape file while searching for selected archive_uid",
        );
        reader
            .skip_file()
            .map_err(|e| CliError::runtime(e.to_string()))?;
        media_state.skipped_tapefiles += 1;
        return Ok(ProbeResolution::Continue);
    }
    media_state
        .pending_forward
        .push_back(corrupt_forwarded_record(second_data));
    Ok(ProbeResolution::Forward(corrupt_forwarded_record(
        first_corrupt,
    )))
}

fn handle_non_magic_prefix_select(
    reader: &mut RecordReader,
    media_state: &mut ReadMediaState,
    req: &mut SelectSlicesRequest,
    first_data: Vec<u8>,
    counters: &TransferCounters,
    debug: bool,
) -> Result<ProbeResolution, CliError> {
    match reader
        .next_record()
        .map_err(|e| CliError::runtime(e.to_string()))?
    {
        RecordEvent::End => {
            media_state.skipped_prefix_records += 1;
            Ok(ProbeResolution::Stop)
        }
        RecordEvent::Filemark { .. } => {
            media_state.skipped_prefix_records += 1;
            media_state.filemarks += 1;
            Ok(ProbeResolution::Continue)
        }
        RecordEvent::Record {
            data: next_data, ..
        } => {
            counters.input_bytes.fetch_add(
                u64::try_from(next_data.len()).expect("usize fits in u64"),
                Ordering::Relaxed,
            );
            if !has_frame_magic(&next_data) {
                // Two consecutive non-magic records confirm a non-NeoTape BOT prefix file.
                media_state.skipped_prefix_records += 2;
                reader
                    .skip_file()
                    .map_err(|e| CliError::runtime(e.to_string()))?;
                media_state.skipped_tapefiles += 1;
                return Ok(ProbeResolution::Continue);
            }
            media_state.saw_neotape_frame = true;
            resolve_corrupt_head_with_probe(reader, media_state, req, first_data, next_data, debug)
        }
    }
}

fn handle_corrupt_before_target(
    reader: &mut RecordReader,
    media_state: &mut ReadMediaState,
    req: &mut SelectSlicesRequest,
    first_corrupt: Vec<u8>,
    want_uid: [u8; 32],
    counters: &TransferCounters,
    debug: bool,
) -> Result<ProbeResolution, CliError> {
    match reader
        .next_record()
        .map_err(|e| CliError::runtime(e.to_string()))?
    {
        RecordEvent::End => {
            if raw_header_archive_uid(&first_corrupt) == Some(&want_uid) {
                Ok(ProbeResolution::Forward(corrupt_forwarded_record(
                    first_corrupt,
                )))
            } else {
                write_diagnostic(
                    "neotape-read: warning: skipping corrupt non-target tape file while searching for selected archive_uid",
                );
                Ok(ProbeResolution::Stop)
            }
        }
        RecordEvent::Filemark { .. } => {
            media_state.filemarks += 1;
            if raw_header_archive_uid(&first_corrupt) == Some(&want_uid) {
                Ok(ProbeResolution::Forward(corrupt_forwarded_record(
                    first_corrupt,
                )))
            } else {
                write_diagnostic(
                    "neotape-read: warning: skipping corrupt non-target tape file while searching for selected archive_uid",
                );
                Ok(ProbeResolution::Continue)
            }
        }
        RecordEvent::Record {
            data: next_data, ..
        } => {
            counters.input_bytes.fetch_add(
                u64::try_from(next_data.len()).expect("usize fits in u64"),
                Ordering::Relaxed,
            );
            resolve_corrupt_head_with_probe(
                reader,
                media_state,
                req,
                first_corrupt,
                next_data,
                debug,
            )
        }
    }
}

fn read_next_media_record(
    reader: &mut RecordReader,
    media_state: &mut ReadMediaState,
    select: Option<&mut SelectSlicesRequest>,
    counters: &TransferCounters,
    debug: bool,
) -> Result<Option<ForwardedRecord>, CliError> {
    if let Some(fwd) = media_state.pending_forward.pop_front() {
        return Ok(Some(fwd));
    }
    let mut select = select;
    if !apply_pending_media_seek(reader, media_state, select.as_deref(), debug)? {
        return Ok(None);
    }

    loop {
        match reader
            .next_record()
            .map_err(|e| CliError::runtime(e.to_string()))?
        {
            RecordEvent::End => {
                if let Some((uid, max_steps)) = media_state.last_multi_skip.take() {
                    return probe_overshot_archive_end(reader, &uid, max_steps);
                }
                return Ok(None);
            }
            RecordEvent::Filemark { .. } => {
                media_state.filemarks += 1;
            }
            RecordEvent::Record { data, .. } => {
                counters.input_bytes.fetch_add(
                    u64::try_from(data.len()).expect("usize fits in u64"),
                    Ordering::Relaxed,
                );
                if !media_state.saw_neotape_frame && !has_frame_magic(&data) {
                    if let Some(ref mut req) = select {
                        match handle_non_magic_prefix_select(
                            reader,
                            media_state,
                            req,
                            data,
                            counters,
                            debug,
                        )? {
                            ProbeResolution::Forward(fwd) => return Ok(Some(fwd)),
                            ProbeResolution::Continue => continue,
                            ProbeResolution::Stop => return Ok(None),
                        }
                    }
                    media_state.skipped_prefix_records += 1;
                    continue;
                }
                media_state.saw_neotape_frame = true;

                let Ok((hdr, _)) = verify_record_integrity(&data) else {
                    media_state.last_multi_skip = None;
                    if !media_state.entered_target_archive
                        && let Some(ref mut req) = select
                        && let Some(want_uid) = req.archive_uid
                    {
                        match handle_corrupt_before_target(
                            reader,
                            media_state,
                            req,
                            data,
                            want_uid,
                            counters,
                            debug,
                        )? {
                            ProbeResolution::Forward(fwd) => return Ok(Some(fwd)),
                            ProbeResolution::Continue => continue,
                            ProbeResolution::Stop => return Ok(None),
                        }
                    }
                    return Ok(Some(corrupt_forwarded_record(data)));
                };

                if let Some((uid, max_steps)) = media_state.last_multi_skip.take()
                    && hdr.archive_uid != uid
                {
                    return probe_overshot_archive_end(reader, &uid, max_steps);
                }

                if let Some(ref mut req) = select {
                    match decide_selected_record(req, &hdr, data, media_state, debug) {
                        SelectedRecordAction::Forward(fwd) => return Ok(Some(fwd)),
                        SelectedRecordAction::SkipFiles(n) => {
                            apply_skip_files(reader, media_state, req, &hdr, n)?;
                            continue;
                        }
                        SelectedRecordAction::StopVolume => return Ok(None),
                    }
                }

                return Ok(Some(ForwardedRecord {
                    data,
                    ack_seq: hdr.global_frame_seq_num,
                    volume_seq: hdr.volume_seq_num,
                    slice_seq: hdr.slice_seq_num,
                    stop_media_after_send: hdr.channel_type == ChannelType::ArchiveEnd,
                }));
            }
        }
    }
}

fn forward_volume_loop(
    reader: &mut RecordReader,
    stream: &mut SocketStream,
    session: &mut ReadSession,
    counters: &TransferCounters,
) -> Result<(u64, u64), CliError> {
    let mut record_count = 0u64;
    let mut media_state = ReadMediaState::default();
    let max_window = usize::try_from(MAX_REPLAY_WINDOW).expect("1024 fits in usize");

    loop {
        if session.drain_readable(stream)? {
            break;
        }

        if !matches!(session.state, MediaReadState::Reading { .. }) {
            if session.state == MediaReadState::DrainingAfterEof && session.pending_acks.is_empty()
            {
                break;
            }
            let msg = stream
                .read_message()
                .map_err(|e| CliError::runtime(e.to_string()))?;
            let Some(msg) = msg else {
                if session.state == MediaReadState::AwaitingArchiveEndClose
                    && session.pending_acks.is_empty()
                {
                    break;
                }
                return Err(session.fail_on_disconnect());
            };
            session.handle_message(stream, &msg)?;
            continue;
        }

        if session.credits == 0 || session.pending_acks.len() >= max_window {
            let msg = stream
                .read_message()
                .map_err(|e| CliError::runtime(e.to_string()))?;
            let Some(msg) = msg else {
                return Err(session.fail_on_disconnect());
            };
            session.handle_message(stream, &msg)?;
            continue;
        }

        let next = read_next_media_record(
            reader,
            &mut media_state,
            session.select.as_mut(),
            counters,
            session.debug,
        )?;
        let Some(fwd) = next else {
            session.state = MediaReadState::DrainingAfterEof;
            session.credits = 0;
            if let Err(e) = stream.write_message(&Message::tape_eof()) {
                if let Some(peer_err) = stream.read_pending_error_message() {
                    return Err(CliError::runtime(peer_err));
                }
                return Err(CliError::runtime(e.to_string()));
            }
            continue;
        };

        if media_state.skipped_prefix_records != 0 && record_count == 0 {
            write_diagnostic(&format!(
                "neotape-read: skipped {} non-NeoTape BOT records",
                media_state.skipped_prefix_records
            ));
        }

        session.credits -= 1;
        session.forwarded_any = true;
        session.pending_acks.push_back(fwd.ack_seq);
        // Stop-on-archive_end / last-selected-slice rule: never read past target end.
        if fwd.stop_media_after_send
            && session.state
                == (MediaReadState::Reading {
                    ignore_archive_end_stop: false,
                })
        {
            session.state = MediaReadState::AwaitingArchiveEndClose;
            session.credits = 0;
        }
        let fwd_len = u64::try_from(fwd.data.len()).expect("usize fits in u64");
        if let Err(e) = stream.write_message(&Message::frame_record(fwd.data)) {
            if let Some(peer_err) = stream.read_pending_error_message() {
                return Err(CliError::runtime(peer_err));
            }
            return Err(CliError::runtime(e.to_string()));
        }
        counters.output_bytes.fetch_add(fwd_len, Ordering::Relaxed);
        counters.items.fetch_add(1, Ordering::Relaxed);
        counters.volume.store(fwd.volume_seq, Ordering::Relaxed);
        counters.slice.store(fwd.slice_seq, Ordering::Relaxed);
        counters.frame.store(fwd.ack_seq, Ordering::Relaxed);
        record_count += 1;
    }

    if media_state.skipped_tapefiles > 0 {
        write_diagnostic(&format!(
            "neotape-read: fast-skipped {} tape file(s) via slice/archive selection",
            media_state.skipped_tapefiles
        ));
    }
    if session.select.is_some() && record_count == 0 {
        write_diagnostic(
            "neotape-read: warning: no matching frames found on this volume for selected archive/slices",
        );
    }

    Ok((record_count, media_state.filemarks))
}

fn run(cli: Cli) -> Result<u8, CliError> {
    let _ = cli.completions;
    let connect_addr = parse_endpoint(&cli.connect).map_err(|e| CliError::usage(e.to_string()))?;
    let source = cli.media.into_source();
    let is_tape = matches!(source, MediaSource::Tape(_));
    if cli.eject && !is_tape {
        return Err(CliError::usage("--eject is only valid with --tape"));
    }
    let render_mode = resolve_progress_mode(cli.progress.into(), false);
    let total_bytes = if render_mode == ProgressRenderMode::Disabled {
        None
    } else {
        spool_total_bytes(std::slice::from_ref(&source))
    };
    let mut reader = RecordReader::open(&source)
        .map_err(|e| CliError::runtime(format_media_error_with_hint(&e, is_tape)))?;
    let mut stream =
        SocketStream::connect(&connect_addr).map_err(|e| CliError::runtime(e.to_string()))?;

    let counters = Arc::new(TransferCounters::default());
    let mut progress =
        start_frame_read_progress(Arc::clone(&counters), render_mode, total_bytes, true);

    let mut session = ReadSession {
        credits: 0,
        pending_acks: VecDeque::new(),
        state: MediaReadState::Reading {
            ignore_archive_end_stop: false,
        },
        select: None,
        received_next_frame: false,
        forwarded_any: false,
        debug: cli.debug,
    };

    let (record_count, filemark_count) =
        forward_volume_loop(&mut reader, &mut stream, &mut session, &counters)?;

    if let Some(ref mut p) = progress {
        p.stop();
    }
    let final_code = complete_read_volume(
        &source.display_label(),
        record_count,
        filemark_count,
        cli.eject,
        &mut reader,
    );
    Ok(final_code)
}

fn complete_read_volume(
    source_label: &str,
    record_count: u64,
    filemark_count: u64,
    eject_requested: bool,
    reader: &mut RecordReader,
) -> u8 {
    write_diagnostic(&format!(
        "neotape-read: volume complete: forwarded_frames={record_count} filemarks={filemark_count}"
    ));
    if eject_requested {
        finalize_eject_after_completion("neotape-read", source_label, reader.eject(), EXIT_OK)
    } else {
        EXIT_OK
    }
}

fn main() -> ExitCode {
    if let Some(code) = handle_completions_if_requested::<Cli>("neotape-read") {
        return code;
    }
    let cli = Cli::parse();
    run_cli("neotape-read", || run(cli))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use neotape_core::format::{
        ArchiveEndSideband, FLAG_END, FLAG_SIDEBAND, PayloadKind, build_record,
        chain_archive_digest_step, default_header_template,
    };
    use neotape_media::ioctl::{GMT_ONLINE, TapeStatus};
    use neotape_media::socket::{EndpointAddress, SocketListener};
    use neotape_media::tape::{MediaDevice, MediaError};
    use tempfile::TempDir;

    #[derive(Debug)]
    struct MockEjectReadTape {
        events: VecDeque<RecordEvent>,
        fail_eject: bool,
        ejected: Arc<AtomicBool>,
    }

    impl MediaDevice for MockEjectReadTape {
        fn device_label(&self) -> &'static str {
            "mock-read-tape"
        }
        fn read_record(&mut self) -> Result<RecordEvent, MediaError> {
            Ok(self.events.pop_front().unwrap_or(RecordEvent::End))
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
        fn eject(&mut self) -> Result<(), MediaError> {
            self.ejected.store(true, Ordering::SeqCst);
            if self.fail_eject {
                Err(MediaError::io(
                    "mock-read-tape",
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

    fn run_mock_read(fail_eject: bool) -> (u8, bool) {
        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("read-eject.sock");
        let listener = SocketListener::bind(&EndpointAddress::Unix(sock.clone())).unwrap();

        let uid = [0x6Bu8; 32];
        let mut h1 = default_header_template(
            PayloadKind::Raw,
            4,
            "read-eject".to_owned(),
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
            build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h1, b"read-body", None).unwrap();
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
            client.write_message(&Message::next_frame(4)).unwrap();
            let m1 = client.read_message().unwrap().unwrap();
            assert_eq!(m1.msg_type, MessageType::FrameRecord);
            client.write_message(&Message::ack_frame(1)).unwrap();
            let m2 = client.read_message().unwrap().unwrap();
            assert_eq!(m2.msg_type, MessageType::FrameRecord);
            client.write_message(&Message::ack_frame(2)).unwrap();
        });

        let ejected = Arc::new(AtomicBool::new(false));
        let mock = MockEjectReadTape {
            events: VecDeque::from([
                RecordEvent::Record {
                    data: f1,
                    file_num: 0,
                    source_name: "mock".to_owned(),
                },
                RecordEvent::Filemark {
                    file_num: 0,
                    source_name: "mock".to_owned(),
                },
                RecordEvent::Record {
                    data: f2,
                    file_num: 1,
                    source_name: "mock".to_owned(),
                },
                RecordEvent::End,
            ]),
            fail_eject,
            ejected: Arc::clone(&ejected),
        };
        let mut reader = RecordReader::from_device(Box::new(mock));
        let mut stream = SocketStream::connect(&EndpointAddress::Unix(sock)).unwrap();
        let counters = TransferCounters::default();
        let mut session = ReadSession {
            credits: 0,
            pending_acks: VecDeque::new(),
            state: MediaReadState::Reading {
                ignore_archive_end_stop: false,
            },
            select: None,
            received_next_frame: false,
            forwarded_any: false,
            debug: false,
        };
        let (recs, fms) =
            forward_volume_loop(&mut reader, &mut stream, &mut session, &counters).unwrap();
        assert_eq!(recs, 2);
        assert_eq!(fms, 1);
        let code = complete_read_volume("mock-read-tape", recs, fms, true, &mut reader);
        server.join().unwrap();
        (code, ejected.load(Ordering::SeqCst))
    }

    #[test]
    fn read_volume_eject_exit_codes_0_and_4() {
        assert_eq!(run_mock_read(false), (0, true));
        assert_eq!(run_mock_read(true), (4, true));
    }

    #[derive(Debug)]
    struct MockSeekTape {
        files: Vec<Vec<Vec<u8>>>,
        file_idx: usize,
        rec_idx: usize,
        at_eod: bool,
        fwd_skips: Arc<std::sync::Mutex<Vec<i32>>>,
    }

    impl MockSeekTape {
        fn new(files: Vec<Vec<Vec<u8>>>, fwd_skips: Arc<std::sync::Mutex<Vec<i32>>>) -> Self {
            Self {
                files,
                file_idx: 0,
                rec_idx: 0,
                at_eod: false,
                fwd_skips,
            }
        }
    }

    impl MediaDevice for MockSeekTape {
        fn device_label(&self) -> &'static str {
            "mock-seek-tape"
        }
        fn read_record(&mut self) -> Result<RecordEvent, MediaError> {
            if self.at_eod || self.file_idx >= self.files.len() {
                self.at_eod = true;
                return Ok(RecordEvent::End);
            }
            let cur = &self.files[self.file_idx];
            if self.rec_idx < cur.len() {
                let data = cur[self.rec_idx].clone();
                self.rec_idx += 1;
                return Ok(RecordEvent::Record {
                    data,
                    file_num: u64::try_from(self.file_idx).expect("usize"),
                    source_name: "mock".to_owned(),
                });
            }
            let fnum = u64::try_from(self.file_idx).expect("usize");
            self.file_idx += 1;
            self.rec_idx = 0;
            Ok(RecordEvent::Filemark {
                file_num: fnum,
                source_name: "mock".to_owned(),
            })
        }
        fn write_record(&mut self, _data: &[u8]) -> Result<(), MediaError> {
            Ok(())
        }
        fn write_filemark(&mut self, _count: i32) -> Result<(), MediaError> {
            Ok(())
        }
        fn rewind(&mut self) -> Result<(), MediaError> {
            self.file_idx = 0;
            self.rec_idx = 0;
            self.at_eod = false;
            Ok(())
        }
        fn space_to_eod(&mut self) -> Result<(), MediaError> {
            self.file_idx = self.files.len();
            self.rec_idx = 0;
            self.at_eod = true;
            Ok(())
        }
        fn space_fwd_filemarks(&mut self, count: i32) -> Result<(), MediaError> {
            self.fwd_skips.lock().unwrap().push(count);
            let step = usize::try_from(count.max(0)).unwrap_or(0);
            if self.file_idx + step >= self.files.len() {
                self.file_idx = self.files.len();
                self.rec_idx = 0;
                self.at_eod = true;
                return Err(MediaError::io(
                    "mock-seek-tape",
                    "ioctl(MTFSF)",
                    io::Error::from_raw_os_error(libc::EIO),
                ));
            }
            self.file_idx += step;
            self.rec_idx = 0;
            Ok(())
        }
        fn space_back_filemarks(&mut self, count: i32) -> Result<(), MediaError> {
            let step = usize::try_from(count.max(0)).unwrap_or(0);
            if step == 0 {
                return Ok(());
            }
            if self.file_idx < step {
                return Err(MediaError::io(
                    "mock-seek-tape",
                    "ioctl(MTBSF)",
                    io::Error::from_raw_os_error(libc::EIO),
                ));
            }
            self.file_idx -= step;
            self.rec_idx = self.files[self.file_idx].len();
            self.at_eod = false;
            Ok(())
        }
        fn space_fwd_records(&mut self, _count: i32) -> Result<(), MediaError> {
            Ok(())
        }
        fn space_back_records(&mut self, count: i32) -> Result<(), MediaError> {
            let step = usize::try_from(count.max(0)).unwrap_or(0);
            if self.rec_idx < step {
                return Err(MediaError::io(
                    "mock-seek-tape",
                    "ioctl(MTBSR)",
                    io::Error::from_raw_os_error(libc::EIO),
                ));
            }
            self.rec_idx -= step;
            Ok(())
        }
        fn set_variable_block_mode(&mut self) -> Result<(), MediaError> {
            Ok(())
        }
        fn status(&self) -> Result<TapeStatus, MediaError> {
            let mut gstat = GMT_ONLINE;
            if self.at_eod {
                gstat |= neotape_media::ioctl::GMT_EOD;
            }
            Ok(TapeStatus {
                gstat,
                ..TapeStatus::default()
            })
        }
    }

    fn build_mock_archive_files(uid: [u8; 32], slices: u64) -> Vec<Vec<Vec<u8>>> {
        let mut files = Vec::new();
        let mut gseq = 1u64;
        let mk = |ch: ChannelType, slice: u64, g: u64, cseq: u64, flags: u64, body: &[u8]| {
            let mut h = default_header_template(
                PayloadKind::Pax,
                4,
                "seek".to_owned(),
                uid,
                [0u8; 32],
                1_718_400_000,
            );
            h.channel_type = ch;
            h.slice_seq_num = slice;
            h.global_frame_seq_num = g;
            h.channel_frame_seq_num = cseq;
            h.volume_seq_num = 1;
            h.flags = flags;
            build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h, body, None).unwrap().0
        };
        files.push(vec![mk(
            ChannelType::Catalog,
            0,
            gseq,
            1,
            FLAG_END,
            b"/neotape-plan/1\0\n",
        )]);
        gseq += 1;
        for s in 1..=slices {
            files.push(vec![mk(
                ChannelType::Content,
                s,
                gseq,
                1,
                FLAG_END,
                &[0x61; 512],
            )]);
            gseq += 1;
        }
        let mut h_end = default_header_template(
            PayloadKind::Pax,
            4,
            "seek".to_owned(),
            uid,
            [0u8; 32],
            1_718_400_000,
        );
        h_end.channel_type = ChannelType::ArchiveEnd;
        h_end.slice_seq_num = 0;
        h_end.channel_frame_seq_num = 0;
        h_end.global_frame_seq_num = gseq;
        h_end.volume_seq_num = 1;
        h_end.flags = FLAG_END | FLAG_SIDEBAND;
        h_end.sideband_data = ArchiveEndSideband {
            total_slices: slices,
            total_content_bytes: slices * 512,
            archive_digest: [0x11; 32],
        }
        .encode();
        files.push(vec![
            build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h_end, &[], None)
                .unwrap()
                .0,
        ]);
        files
    }

    #[test]
    fn select_slices_issues_single_mtfsf_jumps_and_probes_overshot_archive_end() {
        use neotape_core::protocol::SliceSelection;

        // 1. --slices 2,5 on a 5-slice archive issues EXACTLY two MTFSF calls: MTFSF(2) then MTFSF(3).
        let files = build_mock_archive_files([0xAA; 32], 5);
        let skips = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut reader = RecordReader::from_device(Box::new(MockSeekTape::new(
            files.clone(),
            Arc::clone(&skips),
        )));
        let mut media_state = ReadMediaState::default();
        let mut req = SelectSlicesRequest {
            archive_uid: None,
            slices: Some(SliceSelection::parse_spec("2,5").unwrap()),
        };
        let counters = TransferCounters::default();

        let r1 = read_next_media_record(&mut reader, &mut media_state, Some(&mut req), &counters, false)
            .unwrap()
            .unwrap();
        assert_eq!(r1.slice_seq, 2);
        assert!(!r1.stop_media_after_send);
        let r2 = read_next_media_record(&mut reader, &mut media_state, Some(&mut req), &counters, false)
            .unwrap()
            .unwrap();
        assert_eq!(r2.slice_seq, 5);
        assert!(r2.stop_media_after_send);
        assert_eq!(*skips.lock().unwrap(), vec![2, 3]);

        // 2. --slices 99 overshoots past archive_end to EOD; backward probe recovers archive_end.
        let skips2 = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut reader2 = RecordReader::from_device(Box::new(MockSeekTape::new(
            files,
            Arc::clone(&skips2),
        )));
        let mut ms2 = ReadMediaState::default();
        let mut req2 = SelectSlicesRequest {
            archive_uid: None,
            slices: Some(SliceSelection::parse_spec("99").unwrap()),
        };
        let end_rec = read_next_media_record(&mut reader2, &mut ms2, Some(&mut req2), &counters, false)
            .unwrap()
            .expect("backward probe must recover overshot archive_end");
        assert_eq!(end_rec.slice_seq, 0);
        assert!(end_rec.stop_media_after_send);
        assert_eq!(*skips2.lock().unwrap(), vec![99]);
    }

    #[test]
    fn select_slices_rejected_after_next_frame_and_salvage_skips_unselected_tail() {
        use neotape_core::protocol::SliceSelection;

        // 1. select_slices received after next_frame must be rejected per 07-tcp-protocol.md.
        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("late-select.sock");
        let listener = SocketListener::bind(&EndpointAddress::Unix(sock.clone())).unwrap();
        let srv = thread::spawn(move || {
            let mut c = listener.accept().unwrap();
            c.write_message(&Message::next_frame(4)).unwrap();
            let req = SelectSlicesRequest {
                archive_uid: Some([0x11; 32]),
                slices: None,
            };
            c.write_message(&Message::select_slices(&req)).unwrap();
            let err_msg = c.read_message().unwrap().unwrap();
            assert_eq!(err_msg.msg_type, MessageType::Error);
        });
        let mut client = SocketStream::connect(&EndpointAddress::Unix(sock)).unwrap();
        let mut session = ReadSession {
            credits: 0,
            pending_acks: VecDeque::new(),
            state: MediaReadState::Reading {
                ignore_archive_end_stop: false,
            },
            select: None,
            received_next_frame: false,
            forwarded_any: false,
            debug: false,
        };
        let m1 = client.read_message().unwrap().unwrap();
        session.handle_message(&mut client, &m1).unwrap();
        let m2 = client.read_message().unwrap().unwrap();
        assert!(session.handle_message(&mut client, &m2).is_err());
        srv.join().unwrap();

        // 2. When final selected slice's END frame is corrupt in salvage mode, reader skips
        //    trailing unselected slices via MTFSF(1) rather than reading every trailing record.
        let uid = [0xBB; 32];
        let mut files = Vec::new();
        let mut gseq = 1u64;
        let mk = |ch: ChannelType, slice: u64, g: u64, cseq: u64, flags: u64, body: &[u8]| {
            let mut h = default_header_template(
                PayloadKind::Pax, 4, "tail-skip".to_owned(), uid, [0u8; 32], 1_718_400_000,
            );
            h.channel_type = ch;
            h.slice_seq_num = slice;
            h.global_frame_seq_num = g;
            h.channel_frame_seq_num = cseq;
            h.volume_seq_num = 1;
            h.flags = flags;
            build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h, body, None).unwrap().0
        };
        let full = vec![0x61; 3584];
        files.push(vec![mk(ChannelType::Catalog, 0, gseq, 1, FLAG_END, b"/neotape-plan/1\0\n")]);
        gseq += 1;
        for s in 1..=8u64 {
            let mut recs = Vec::new();
            for c in 1..=4u64 {
                let mut rec = mk(ChannelType::Content, s, gseq, c, if c == 4 { FLAG_END } else { 0 }, &full);
                if s == 2 && c == 4 {
                    rec[512] ^= 0xFF; // corrupt slice 2 END frame
                }
                recs.push(rec);
                gseq += 1;
            }
            files.push(recs);
        }
        let mut h_end = default_header_template(
            PayloadKind::Pax, 4, "tail-skip".to_owned(), uid, [0u8; 32], 1_718_400_000,
        );
        h_end.channel_type = ChannelType::ArchiveEnd;
        h_end.slice_seq_num = 0;
        h_end.channel_frame_seq_num = 0;
        h_end.global_frame_seq_num = gseq;
        h_end.volume_seq_num = 1;
        h_end.flags = FLAG_END | FLAG_SIDEBAND;
        h_end.sideband_data = ArchiveEndSideband {
            total_slices: 8, total_content_bytes: 0, archive_digest: [0x22; 32],
        }.encode();
        files.push(vec![build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h_end, &[], None).unwrap().0]);

        let skips = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut reader = RecordReader::from_device(Box::new(MockSeekTape::new(files, Arc::clone(&skips))));
        let mut ms = ReadMediaState::default();
        let mut req = SelectSlicesRequest {
            archive_uid: None,
            slices: Some(SliceSelection::parse_spec("2").unwrap()),
        };
        let counters = TransferCounters::default();
        let mut forwarded = 0u64;
        while let Some(fwd) = read_next_media_record(&mut reader, &mut ms, Some(&mut req), &counters, false).unwrap() {
            forwarded += 1;
            if fwd.stop_media_after_send {
                break;
            }
        }
        // Only slice 2 (4 frames) + 1 probe frame of slice 3 + archive_end = 6 forwarded frames,
        // NOT all 24 frames of slices 3..=8!
        assert_eq!(forwarded, 6);
        assert!(skips.lock().unwrap().len() >= 6);
    }
}
