//! Long-running extractor server (`neotape-extractor`): validates frames across sequential
//! per-volume `neotape-read` connections and emits `ch_content` and optional `ch_catalog`.

use std::fmt;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use neotape_core::format::{
    ArchiveEndSideband, ArchiveUid, ChannelType, FIXED_HEADER_SIZE, PayloadKind,
};
use neotape_core::protocol::{Message, MessageType, SelectSlicesRequest, SliceSelection};
use neotape_core::validate::{
    FrameDecision, FrameValidator, SignaturePolicy, SignatureStatus, ValidationError,
    ValidationMode,
};
use neotape_media::socket::{
    EndpointAddress, SocketError, SocketListener, SocketStream, poll_two_readable,
};
use thiserror::Error;

use crate::progress::{
    PeriodicProgress, ProgressMode, ProgressRenderMode, RateSampler, TransferCounters, count_rate,
    fmt_seq_or_dash, format_total_and_timing, humanize_bytes, resolve_progress_mode,
    write_diagnostic, write_progress_rendered,
};

const INITIAL_CREDITS: u32 = 16;
const OFF_GLOBAL_FRAME_SEQ_NUM: usize = 192;

static SALVAGE_STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
static SALVAGE_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_salvage_stop_signal(sig: libc::c_int) {
    if SALVAGE_STOP_REQUESTED.swap(true, Ordering::SeqCst) {
        #[expect(unsafe_code)]
        // SAFETY: `_exit(2)` is async-signal-safe per POSIX; a second signal forces immediate stop.
        unsafe {
            libc::_exit(128 + sig);
        }
    }
    let fd = SALVAGE_WAKE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte = 1u8;
        #[expect(unsafe_code)]
        // SAFETY: `write(2)` on a non-blocking pipe fd is async-signal-safe per POSIX.
        unsafe {
            let _ = libc::write(fd, (&raw const byte).cast::<libc::c_void>(), 1);
        }
    }
}

struct SalvageSignalGuard {
    read_fd: OwnedFd,
    _write_fd: OwnedFd,
}

impl SalvageSignalGuard {
    #[expect(unsafe_code)]
    fn install() -> io::Result<Self> {
        let mut fds = [-1 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-element `c_int` array for `pipe(2)`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `pipe(2)` succeeded and returned two newly owned file descriptors.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        for fd in [read_fd.as_raw_fd(), write_fd.as_raw_fd()] {
            // SAFETY: valid owned fd for `fcntl`.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags >= 0 {
                let _ = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
            }
            let _ = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }

        SALVAGE_STOP_REQUESTED.store(false, Ordering::SeqCst);
        SALVAGE_WAKE_FD.store(write_fd.as_raw_fd(), Ordering::Release);

        let mut act: libc::sigaction = unsafe { std::mem::zeroed() };
        act.sa_sigaction = handle_salvage_stop_signal as *const () as usize;
        act.sa_flags = libc::SA_RESTART;
        // SAFETY: `act` is a valid zeroed `sigaction` with an async-signal-safe handler.
        unsafe {
            let _ = libc::sigemptyset(&raw mut act.sa_mask);
            let _ = libc::sigaction(libc::SIGINT, &raw const act, std::ptr::null_mut());
            let _ = libc::sigaction(libc::SIGTERM, &raw const act, std::ptr::null_mut());
        }
        Ok(Self {
            read_fd,
            _write_fd: write_fd,
        })
    }
}

impl Drop for SalvageSignalGuard {
    fn drop(&mut self) {
        // Disarm the wake fd and restore default handlers before closing the pipe fds.
        SALVAGE_WAKE_FD.store(-1, Ordering::Release);
        #[expect(unsafe_code)]
        // SAFETY: restoring `SIG_DFL` is valid for `SIGINT`/`SIGTERM`.
        unsafe {
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = libc::SIG_DFL;
            let _ = libc::sigemptyset(&raw mut act.sa_mask);
            let _ = libc::sigaction(libc::SIGINT, &raw const act, std::ptr::null_mut());
            let _ = libc::sigaction(libc::SIGTERM, &raw const act, std::ptr::null_mut());
        }
    }
}

/// Errors returned by [`run_tcp_extractor`].
#[derive(Debug, Error)]
pub enum ExtractorError {
    #[error("socket error: {0}")]
    Socket(#[from] SocketError),
    #[error("validation error: {0}")]
    Validation(String),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Sink receiving verified `ch_content` payload bytes from [`run_tcp_extractor`].
pub trait ExtractorContentSink: Write {
    /// Called in `--salvage` mode when missing or damaged `ch_content` frames create a gap
    /// before the next accepted frame.
    ///
    /// When the gap falls strictly within a single content slice, `exact_missing_bytes` carries
    /// the exact missing payload byte count (`missing_frames * (block_size - 512)`); when a gap
    /// crosses a slice boundary or misses the start/end of a slice, it is `None`.
    fn on_salvage_gap(&mut self, _exact_missing_bytes: Option<u64>) {}
}

impl<W: Write + ?Sized> ExtractorContentSink for Box<W> {}

/// Configuration for [`run_tcp_extractor`].
pub struct ExtractorOptions {
    pub listen_address: EndpointAddress,
    pub listen_display: String,
    pub sig_policy: SignaturePolicy,
    pub require_payload_kind: Option<PayloadKind>,
    pub archive_uid: Option<ArchiveUid>,
    pub slice_selection: Option<SliceSelection>,
    pub salvage: bool,
    pub progress_mode: ProgressMode,
    pub stdout_streams_text: bool,
    pub debug: bool,
}

impl fmt::Debug for ExtractorOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtractorOptions")
            .field("listen_display", &self.listen_display)
            .field("has_archive_uid", &self.archive_uid.is_some())
            .field("slice_selection", &self.slice_selection)
            .field("salvage", &self.salvage)
            .field("debug", &self.debug)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SigWarningPolicy {
    IntegrityOnly,
    WarnUnsigned,
    RequireSigned,
}

#[derive(Debug, Clone, Copy)]
struct ContentCursor {
    slice: u64,
    ch_seq: u64,
    ended: bool,
}

struct ExtractorState {
    validator: FrameValidator,
    mode: ValidationMode,
    user_pinned_uid: Option<ArchiveUid>,
    observed_payload_kind: Option<PayloadKind>,
    sig_warning: SigWarningPolicy,
    require_payload_kind: Option<PayloadKind>,
    debug: bool,
    saw_archive_end: bool,
    warned_sig_notice: bool,
    last_content: Option<ContentCursor>,
    emitted_content_bytes: u64,
    processed_frames: u64,
    fatal_error: Option<String>,
    counters: Arc<TransferCounters>,
}

enum RecordOutcome {
    Accepted {
        global_seq: u64,
        emitted_new: bool,
    },
    ValidationRejected {
        message: String,
        wrong_volume_candidate: bool,
    },
    LocalIoError(String),
}

fn raw_global_seq(record: &[u8]) -> u64 {
    if record.len() >= OFF_GLOBAL_FRAME_SEQ_NUM + 8 {
        let bytes: [u8; 8] = record[OFF_GLOBAL_FRAME_SEQ_NUM..OFF_GLOBAL_FRAME_SEQ_NUM + 8]
            .try_into()
            .expect("8 bytes");
        u64::from_le_bytes(bytes)
    } else {
        0
    }
}

impl ExtractorState {
    fn is_partial(&self) -> bool {
        self.validator.remaining_slices().is_some()
    }

    fn is_complete(&self) -> bool {
        if self.is_partial() {
            self.validator.partial_complete()
                || (self.mode == ValidationMode::Salvage && self.saw_archive_end)
        } else {
            self.saw_archive_end
        }
    }

    fn current_select_request(&self) -> Option<SelectSlicesRequest> {
        if let Some(rem) = self.validator.remaining_slices() {
            if rem.is_empty() {
                return None;
            }
            Some(SelectSlicesRequest {
                archive_uid: self.validator.archive_uid().or(self.user_pinned_uid),
                slices: Some(rem.clone()),
            })
        } else {
            let uid = self.user_pinned_uid?;
            Some(SelectSlicesRequest {
                archive_uid: Some(uid),
                slices: None,
            })
        }
    }

    fn maybe_warn_signature(&mut self, status: SignatureStatus) {
        if self.warned_sig_notice {
            return;
        }
        match (self.sig_warning, status) {
            (SigWarningPolicy::IntegrityOnly, SignatureStatus::SignedUnverified) => {
                write_diagnostic(
                    "neotape-extractor: warning: signed frames are not authenticated because no public key is configured",
                );
                self.warned_sig_notice = true;
            }
            (SigWarningPolicy::WarnUnsigned, SignatureStatus::Unsigned) => {
                write_diagnostic(
                    "neotape-extractor: warning: unsigned frame accepted because --require-signed is not set; pass --require-signed to require authentication",
                );
                self.warned_sig_notice = true;
            }
            _ => {}
        }
    }

    fn notify_salvage_content_gap(
        &self,
        header: &neotape_core::format::FrameHeader,
        output: &mut dyn ExtractorContentSink,
    ) {
        if self.mode != ValidationMode::Salvage {
            return;
        }
        let slice = header.slice_seq_num;
        let ch_seq = header.channel_frame_seq_num;
        match self.last_content {
            None => {
                if ch_seq > 1 {
                    write_diagnostic(&format!(
                        "neotape-extractor: warning: salvage missed {} leading frame(s) of slice {slice}",
                        ch_seq - 1
                    ));
                    output.on_salvage_gap(None);
                } else if (!self.is_partial() && slice > 1)
                    || self
                        .validator
                        .remaining_slices()
                        .and_then(SliceSelection::min_slice)
                        .is_some_and(|m| m < slice)
                {
                    write_diagnostic(&format!(
                        "neotape-extractor: warning: salvage started at slice {slice} (earlier slices missing)"
                    ));
                }
            }
            Some(prev) if slice == prev.slice => {
                if !prev.ended && ch_seq == prev.ch_seq + 1 {
                    return;
                }
                if !prev.ended && ch_seq > prev.ch_seq + 1 {
                    let missing_frames = ch_seq - prev.ch_seq - 1;
                    let cap = u64::try_from(header.max_payload_size()).expect("usize fits in u64");
                    let missing_bytes = missing_frames.checked_mul(cap);
                    write_diagnostic(&format!(
                        "neotape-extractor: warning: salvage detected {missing_frames} missing frame(s) in slice {slice} (ch_seq {}..={})",
                        prev.ch_seq + 1,
                        ch_seq - 1
                    ));
                    output.on_salvage_gap(missing_bytes);
                } else {
                    write_diagnostic(&format!(
                        "neotape-extractor: warning: salvage detected unexpected frame sequence in slice {slice} (prev_ch_seq={} ended={} cur_ch_seq={ch_seq})",
                        prev.ch_seq, prev.ended
                    ));
                    output.on_salvage_gap(None);
                }
            }
            Some(prev) if slice > prev.slice => {
                if prev.ended && ch_seq == 1 {
                    if !self.is_partial() && slice > prev.slice + 1 {
                        write_diagnostic(&format!(
                            "neotape-extractor: warning: salvage skipped missing slice(s) {}..={}",
                            prev.slice + 1,
                            slice - 1
                        ));
                    }
                    return;
                }
                write_diagnostic(&format!(
                    "neotape-extractor: warning: salvage gap across slice boundary (prev slice {} ended={}, next slice {slice} ch_seq={ch_seq})",
                    prev.slice, prev.ended
                ));
                output.on_salvage_gap(None);
            }
            Some(prev) => {
                write_diagnostic(&format!(
                    "neotape-extractor: warning: salvage detected out-of-order slice {slice} after slice {}",
                    prev.slice
                ));
                output.on_salvage_gap(None);
            }
        }
    }

    fn emit_accepted_payload(
        &mut self,
        header: &neotape_core::format::FrameHeader,
        payload: &[u8],
        output: &mut dyn ExtractorContentSink,
        catalog_output: &mut Option<Box<dyn Write>>,
    ) -> Result<(), String> {
        if let Some(required) = self.require_payload_kind
            && header.payload_kind != required
        {
            let got = match header.payload_kind {
                PayloadKind::Raw => "payload_raw",
                PayloadKind::Pax => "payload_pax",
            };
            let want = match required {
                PayloadKind::Raw => "payload_raw",
                PayloadKind::Pax => "payload_pax",
            };
            return Err(format!(
                "archive payload_kind is {got}, but extraction into a directory requires {want} (use -o instead)"
            ));
        }
        match header.channel_type {
            ChannelType::Catalog => {
                if let Some(cat_out) = catalog_output.as_deref_mut() {
                    cat_out
                        .write_all(payload)
                        .map_err(|e| format!("write catalog output failed: {e}"))?;
                    if header.is_end() {
                        cat_out
                            .flush()
                            .map_err(|e| format!("flush catalog output failed: {e}"))?;
                    }
                }
            }
            ChannelType::Content => {
                if self
                    .last_content
                    .is_some_and(|prev| prev.slice != header.slice_seq_num)
                {
                    output
                        .flush()
                        .map_err(|e| format!("flush output failed: {e}"))?;
                }
                self.notify_salvage_content_gap(header, output);
                output
                    .write_all(payload)
                    .map_err(|e| format!("write output failed: {e}"))?;
                self.emitted_content_bytes = self
                    .emitted_content_bytes
                    .saturating_add(u64::try_from(payload.len()).expect("payload fits in u64"));
                self.counters.output_bytes.fetch_add(
                    u64::try_from(payload.len()).expect("payload fits in u64"),
                    Ordering::Relaxed,
                );
                self.last_content = Some(ContentCursor {
                    slice: header.slice_seq_num,
                    ch_seq: header.channel_frame_seq_num,
                    ended: header.is_end(),
                });
            }
            ChannelType::ArchiveEnd => {
                if self.mode == ValidationMode::Salvage
                    && let Some(prev) = self.last_content
                    && !prev.ended
                {
                    write_diagnostic(&format!(
                        "neotape-extractor: warning: salvage reached archive_end before slice {} ended",
                        prev.slice
                    ));
                    output.on_salvage_gap(None);
                }
                output
                    .flush()
                    .map_err(|e| format!("flush output failed: {e}"))?;
                if self.mode == ValidationMode::Salvage
                    && !self.is_partial()
                    && let Ok(sb) = ArchiveEndSideband::decode(&header.sideband_data)
                    && self.emitted_content_bytes != sb.total_content_bytes
                {
                    write_diagnostic(&format!(
                        "neotape-extractor: warning: SALVAGE MODE reached archive_end with content byte mismatch: emitted={} declared={}",
                        self.emitted_content_bytes, sb.total_content_bytes
                    ));
                }
                self.saw_archive_end = true;
            }
        }
        Ok(())
    }

    fn process_record(
        &mut self,
        data: &[u8],
        output: &mut dyn ExtractorContentSink,
        catalog_output: &mut Option<Box<dyn Write>>,
    ) -> RecordOutcome {
        let decision = match self.validator.validate_record(data) {
            Ok(d) => d,
            Err(e) => {
                // Non-existent requested slices at archive_end return `ValidationError::ArchiveEnd`
                // and must fail immediately. Once at least one frame has already been accepted
                // from a prior volume (`processed_frames > 0`), any other first-frame rejection
                // on a new connection is recoverable (matching full restore). Before any frame
                // is accepted in partial mode, only wrong-slice / wrong-archive errors recover.
                let wrong_volume_candidate = if self.processed_frames > 0 {
                    !matches!(e, ValidationError::ArchiveEnd(_))
                } else {
                    self.is_partial()
                        && matches!(
                            e,
                            ValidationError::Sequence(_) | ValidationError::IdentityMismatch(_)
                        )
                };
                return RecordOutcome::ValidationRejected {
                    message: e.to_string(),
                    wrong_volume_candidate,
                };
            }
        };

        match decision {
            FrameDecision::PartialSkipped { header, warnings } => {
                for w in warnings {
                    write_diagnostic(&format!("neotape-extractor: warning: {w}"));
                }
                self.counters.input_bytes.fetch_add(
                    u64::try_from(data.len()).expect("usize fits in u64"),
                    Ordering::Relaxed,
                );
                RecordOutcome::Accepted {
                    global_seq: header.global_frame_seq_num,
                    emitted_new: false,
                }
            }
            FrameDecision::SalvageSkipped { warning } => {
                write_diagnostic(&format!("neotape-extractor: {warning}"));
                self.counters.input_bytes.fetch_add(
                    u64::try_from(data.len()).expect("usize fits in u64"),
                    Ordering::Relaxed,
                );
                self.counters.skipped.fetch_add(1, Ordering::Relaxed);
                RecordOutcome::Accepted {
                    global_seq: raw_global_seq(data),
                    emitted_new: false,
                }
            }
            FrameDecision::AdvisoryCatalogDropped { header, warning } => {
                write_diagnostic(&format!("neotape-extractor: warning: {warning}"));
                self.processed_frames += 1;
                self.counters.input_bytes.fetch_add(
                    u64::try_from(data.len()).expect("usize fits in u64"),
                    Ordering::Relaxed,
                );
                self.counters.items.fetch_add(1, Ordering::Relaxed);
                self.counters
                    .volume
                    .store(header.volume_seq_num, Ordering::Relaxed);
                self.counters
                    .slice
                    .store(header.slice_seq_num, Ordering::Relaxed);
                self.counters
                    .frame
                    .store(header.global_frame_seq_num, Ordering::Relaxed);
                RecordOutcome::Accepted {
                    global_seq: header.global_frame_seq_num,
                    emitted_new: true,
                }
            }
            FrameDecision::Accepted {
                header,
                is_replay,
                signature_status,
                warnings,
                ..
            } => self.handle_accepted_frame(
                data,
                &header,
                is_replay,
                signature_status,
                warnings,
                output,
                catalog_output,
            ),
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn handle_accepted_frame(
        &mut self,
        data: &[u8],
        header: &neotape_core::format::FrameHeader,
        is_replay: bool,
        signature_status: SignatureStatus,
        warnings: Vec<String>,
        output: &mut dyn ExtractorContentSink,
        catalog_output: &mut Option<Box<dyn Write>>,
    ) -> RecordOutcome {
        for w in warnings {
            write_diagnostic(&format!("neotape-extractor: warning: {w}"));
        }
        self.maybe_warn_signature(signature_status);
        self.counters.input_bytes.fetch_add(
            u64::try_from(data.len()).expect("usize fits in u64"),
            Ordering::Relaxed,
        );
        if is_replay {
            write_diagnostic(&format!(
                "neotape-extractor: suppressed replay global_seq={}",
                header.global_frame_seq_num
            ));
            return RecordOutcome::Accepted {
                global_seq: header.global_frame_seq_num,
                emitted_new: false,
            };
        }

        self.processed_frames += 1;
        self.observed_payload_kind = Some(header.payload_kind);
        self.counters.items.fetch_add(1, Ordering::Relaxed);
        self.counters
            .volume
            .store(header.volume_seq_num, Ordering::Relaxed);
        self.counters
            .slice
            .store(header.slice_seq_num, Ordering::Relaxed);
        self.counters
            .frame
            .store(header.global_frame_seq_num, Ordering::Relaxed);
        let payload_len = usize::try_from(header.frame_payload_size)
            .expect("frame_payload_size fits in usize");
        let payload = &data[FIXED_HEADER_SIZE..FIXED_HEADER_SIZE + payload_len];
        if let Err(err) = self.emit_accepted_payload(header, payload, output, catalog_output) {
            return RecordOutcome::LocalIoError(err);
        }
        RecordOutcome::Accepted {
            global_seq: header.global_frame_seq_num,
            emitted_new: true,
        }
    }
}

/// Wait for `client` to become readable, or return `Ok(false)` immediately if salvage stop
/// was requested via `SIGINT`/`SIGTERM`.
fn wait_client_or_salvage_stop(
    client: &SocketStream,
    salvage_wake_fd: Option<RawFd>,
) -> io::Result<bool> {
    let Some(wake_fd) = salvage_wake_fd else {
        return Ok(true);
    };
    loop {
        if SALVAGE_STOP_REQUESTED.load(Ordering::SeqCst) {
            return Ok(false);
        }
        let (client_ready, wake_ready) = poll_two_readable(client.raw_fd(), wake_fd)?;
        if wake_ready || SALVAGE_STOP_REQUESTED.load(Ordering::SeqCst) {
            return Ok(false);
        }
        if client_ready {
            return Ok(true);
        }
    }
}

fn accept_reader_or_salvage_stop(
    listener: &SocketListener,
    salvage_guard: Option<&SalvageSignalGuard>,
    processed_frames: u64,
) -> Result<Option<SocketStream>, ExtractorError> {
    let Some(guard) = salvage_guard else {
        return Ok(Some(listener.accept()?));
    };
    loop {
        if SALVAGE_STOP_REQUESTED.load(Ordering::SeqCst) {
            write_diagnostic(&format!(
                "neotape-extractor: warning: SALVAGE MODE stopped before archive_end (output is NOT fully verified): processed_frames={processed_frames}"
            ));
            return Ok(None);
        }
        let (listener_ready, wake_ready) =
            poll_two_readable(listener.raw_fd(), guard.read_fd.as_raw_fd())?;
        if wake_ready || SALVAGE_STOP_REQUESTED.load(Ordering::SeqCst) {
            write_diagnostic(&format!(
                "neotape-extractor: warning: SALVAGE MODE stopped before archive_end (output is NOT fully verified): processed_frames={processed_frames}"
            ));
            return Ok(None);
        }
        if listener_ready {
            return Ok(Some(listener.accept()?));
        }
    }
}

enum FrameStep {
    Continue,
    Complete,
    Disconnect,
}

/// Send an error diagnostic, half-close writes, and briefly drain unread pipelined bytes
/// from `client` so closing the socket does not emit TCP RST before the reader receives the error.
fn send_error_and_drain(client: &mut SocketStream, text: &str) {
    use std::io::Read as _;
    use std::time::{Duration, Instant};

    let _ = client.send_error(text);
    let _ = client.shutdown_write();
    let _ = client.set_read_timeout(Some(Duration::from_millis(50)));
    let deadline = Instant::now() + Duration::from_millis(250);
    let mut discard = [0u8; 8192];
    while Instant::now() < deadline {
        match client.read(&mut discard) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => break,
        }
    }
}

fn handle_reader_frame(
    client: &mut SocketStream,
    payload: &[u8],
    state: &mut ExtractorState,
    output: &mut dyn ExtractorContentSink,
    catalog_output: &mut Option<Box<dyn Write>>,
    outstanding_credits: &mut u64,
    emitted_on_conn: &mut u64,
) -> FrameStep {
    if *outstanding_credits == 0 {
        let err = "frame_record exceeded granted credits".to_owned();
        send_error_and_drain(client, &err);
        state.fatal_error = Some(err);
        return FrameStep::Disconnect;
    }
    *outstanding_credits -= 1;

    let gseq = match state.process_record(payload, output, catalog_output) {
        RecordOutcome::Accepted {
            global_seq,
            emitted_new,
        } => {
            if emitted_new {
                *emitted_on_conn += 1;
            }
            global_seq
        }
        RecordOutcome::LocalIoError(err) => {
            write_diagnostic(&format!("neotape-extractor: {err}"));
            send_error_and_drain(client, &err);
            state.fatal_error = Some(err);
            return FrameStep::Disconnect;
        }
        RecordOutcome::ValidationRejected {
            message: err,
            wrong_volume_candidate,
        } => {
            send_error_and_drain(client, &format!("frame validation failed: {err}"));
            state.validator.abort_pending_replay();
            // Recoverable wrong-volume rejection: if prior volumes were already accepted
            // (or in partial restore before any frame was accepted) and this connection
            // mutated no validator state yet, keep listening.
            if *emitted_on_conn == 0
                && wrong_volume_candidate
                && (state.processed_frames > 0 || state.is_partial())
            {
                write_diagnostic(&format!(
                    "neotape-extractor: warning: rejected reader connection ({err}); waiting for correct volume"
                ));
                return FrameStep::Disconnect;
            }
            write_diagnostic(&format!("neotape-extractor: {err}"));
            state.fatal_error = Some(err);
            return FrameStep::Disconnect;
        }
    };

    if let Err(e) = client.write_message(&Message::ack_frame(gseq)) {
        state.validator.abort_pending_replay();
        write_diagnostic(&format!("neotape-extractor: send ack failed: {e}"));
        return if state.is_complete() {
            FrameStep::Complete
        } else {
            FrameStep::Disconnect
        };
    }
    if state.is_complete() {
        return FrameStep::Complete;
    }
    if let Err(e) = client.write_message(&Message::next_frame(1)) {
        state.validator.abort_pending_replay();
        write_diagnostic(&format!("neotape-extractor: send credit failed: {e}"));
        return FrameStep::Disconnect;
    }
    *outstanding_credits += 1;
    FrameStep::Continue
}

fn serve_reader_client(
    client: &mut SocketStream,
    state: &mut ExtractorState,
    output: &mut dyn ExtractorContentSink,
    catalog_output: &mut Option<Box<dyn Write>>,
    salvage_wake_fd: Option<RawFd>,
) -> bool {
    state.validator.begin_backend_volume();
    let mut outstanding_credits = u64::from(INITIAL_CREDITS);
    let mut emitted_on_conn = 0u64;
    if let Some(req) = state.current_select_request() {
        if state.debug {
            write_diagnostic(&format!(
                "neotape-extractor: sending select_slices uid={} slices={}",
                req.archive_uid
                    .map_or_else(|| "any".to_owned(), |u| neotape_core::common::hex_encode(&u)),
                req.slices
                    .as_ref()
                    .map_or_else(|| "all".to_owned(), ToString::to_string)
            ));
        }
        if let Err(e) = client.write_message(&Message::select_slices(&req)) {
            write_diagnostic(&format!("neotape-extractor: send select_slices failed: {e}"));
            return false;
        }
    }
    if state.debug {
        write_diagnostic(&format!(
            "neotape-extractor: granting initial credits={INITIAL_CREDITS}"
        ));
    }
    if let Err(e) = client.write_message(&Message::next_frame(INITIAL_CREDITS)) {
        write_diagnostic(&format!("neotape-extractor: reader connection failed: {e}"));
        return false;
    }

    loop {
        match wait_client_or_salvage_stop(client, salvage_wake_fd) {
            Ok(true) => {}
            Ok(false) => {
                state.validator.abort_pending_replay();
                return false;
            }
            Err(e) => {
                state.validator.abort_pending_replay();
                write_diagnostic(&format!("neotape-extractor: reader connection failed: {e}"));
                return false;
            }
        }
        let msg = match client.read_message() {
            Ok(Some(m)) => m,
            Ok(None) => {
                state.validator.abort_pending_replay();
                return false;
            }
            Err(e) => {
                state.validator.abort_pending_replay();
                write_diagnostic(&format!("neotape-extractor: reader connection failed: {e}"));
                return false;
            }
        };

        match msg.msg_type {
            MessageType::FrameRecord => match handle_reader_frame(
                client,
                &msg.payload,
                state,
                output,
                catalog_output,
                &mut outstanding_credits,
                &mut emitted_on_conn,
            ) {
                FrameStep::Continue => {}
                FrameStep::Complete => return true,
                FrameStep::Disconnect => return false,
            },
            MessageType::TapeEof => {
                state.validator.abort_pending_replay();
                if let Err(e) = output.flush() {
                    state.fatal_error = Some(format!("flush output failed: {e}"));
                }
                return false;
            }
            MessageType::Error => {
                state.validator.abort_pending_replay();
                let text = String::from_utf8_lossy(&msg.payload);
                write_diagnostic(&format!("neotape-extractor: reader error: {text}"));
                return false;
            }
            other => {
                state.validator.abort_pending_replay();
                let _ = client.send_error(format!("unexpected message {other:?}"));
                return false;
            }
        }
    }
}

/// Summary returned by [`run_tcp_extractor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtractorSummary {
    pub processed_frames: u64,
    pub reached_archive_end: bool,
    pub partial_complete: bool,
}

fn start_extractor_progress(
    counters: Arc<TransferCounters>,
    render_mode: ProgressRenderMode,
) -> Option<PeriodicProgress> {
    let mut sampler = RateSampler::new();
    PeriodicProgress::start_if_enabled(render_mode, move || {
        let input = counters.input_bytes.load(Ordering::Relaxed);
        let output = counters.output_bytes.load(Ordering::Relaxed);
        let frames = counters.items.load(Ordering::Relaxed);
        let vol = counters.volume.load(Ordering::Relaxed);
        let slice = counters.slice.load(Ordering::Relaxed);
        let gseq = counters.frame.load(Ordering::Relaxed);
        let skipped = counters.skipped.load(Ordering::Relaxed);
        let rates = sampler.sample(input, output, frames);
        let timing = format_total_and_timing(output, None, sampler.elapsed());
        let skip_suffix = if skipped > 0 {
            format!(" skip {skipped}")
        } else {
            String::new()
        };
        write_progress_rendered(
            render_mode,
            &format!(
                "in {:>5}/s out {:>5}/s | {timing}{skip_suffix} | v{} s{} f{} {}/s",
                humanize_bytes(rates.input_bps),
                humanize_bytes(rates.output_bps),
                fmt_seq_or_dash(vol),
                fmt_seq_or_dash(slice),
                fmt_seq_or_dash(gseq),
                count_rate(rates.items_per_sec),
            ),
        );
    })
}

fn finalize_extractor_outputs(
    state: &ExtractorState,
    salvage: bool,
    output: &mut dyn ExtractorContentSink,
    catalog_output: &mut Option<Box<dyn Write>>,
) -> Result<ExtractorSummary, ExtractorError> {
    let partial_complete = state.is_partial() && state.validator.partial_complete();
    // If salvage terminated early (e.g. SIGTERM/SIGINT) while a content slice had not
    // reached END, notify the sink BEFORE appending a synthetic PAX EOA marker so an
    // interrupted file cannot absorb trailing zero bytes as legitimate payload.
    if salvage
        && !state.saw_archive_end
        && let Some(prev) = state.last_content
        && !prev.ended
    {
        write_diagnostic(&format!(
            "neotape-extractor: warning: salvage ended before slice {} reached END",
            prev.slice
        ));
        output.on_salvage_gap(None);
    }
    // Append a 1024-byte zero PAX end-of-archive marker on partial payload_pax restore so
    // isolated non-final slices unpack cleanly in both native extractor and external tar tools.
    if state.is_partial()
        && state.observed_payload_kind == Some(PayloadKind::Pax)
        && state.emitted_content_bytes > 0
    {
        output.write_all(&[0u8; 1024])?;
    }
    if let Some(cat) = catalog_output.as_deref_mut() {
        cat.flush()?;
    }
    output.flush()?;
    if salvage
        && state.is_partial()
        && !partial_complete
        && let Some(rem) = state.validator.remaining_slices()
        && !rem.is_empty()
    {
        write_diagnostic(&format!(
            "neotape-extractor: warning: salvage did not complete requested slice(s): {rem}"
        ));
    }
    if salvage && !state.saw_archive_end && !partial_complete && state.processed_frames == 0 {
        return Err(ExtractorError::Validation(
            "salvage mode recovered no valid NeoTape frames".to_owned(),
        ));
    }
    Ok(ExtractorSummary {
        processed_frames: state.processed_frames,
        reached_archive_end: state.saw_archive_end,
        partial_complete,
    })
}

/// Listen for sequential `neotape-read` connections until clean `archive_end` (or selected
/// slices finish, or `SIGINT`/`SIGTERM` in salvage mode), returning an [`ExtractorSummary`].
pub fn run_tcp_extractor(
    opts: ExtractorOptions,
    output: &mut dyn ExtractorContentSink,
    mut catalog_output: Option<Box<dyn Write>>,
) -> Result<ExtractorSummary, ExtractorError> {
    let listener = SocketListener::bind(&opts.listen_address)?;
    write_diagnostic(&format!(
        "neotape-extractor: listening on {}",
        opts.listen_display
    ));

    let sig_warning = if opts.sig_policy.requires_signed() {
        SigWarningPolicy::RequireSigned
    } else if opts.sig_policy.keyring().is_some() {
        SigWarningPolicy::WarnUnsigned
    } else {
        SigWarningPolicy::IntegrityOnly
    };
    let mode = if opts.salvage {
        ValidationMode::Salvage
    } else {
        ValidationMode::Restore
    };
    let mut validator = if let Some(selection) = opts.slice_selection {
        FrameValidator::new_partial(mode, opts.sig_policy, selection)
    } else {
        FrameValidator::new(mode, opts.sig_policy)
    }
    .map_err(|e| ExtractorError::Validation(e.to_string()))?;
    if let Some(uid) = opts.archive_uid {
        validator.pin_archive_uid(uid);
    }

    let counters = Arc::new(TransferCounters::default());
    let mut state = ExtractorState {
        validator,
        mode,
        user_pinned_uid: opts.archive_uid,
        observed_payload_kind: None,
        sig_warning,
        require_payload_kind: opts.require_payload_kind,
        debug: opts.debug,
        saw_archive_end: false,
        warned_sig_notice: false,
        last_content: None,
        emitted_content_bytes: 0,
        processed_frames: 0,
        fatal_error: None,
        counters: Arc::clone(&counters),
    };

    let render_mode = resolve_progress_mode(opts.progress_mode, opts.stdout_streams_text);
    let mut _progress = start_extractor_progress(counters, render_mode);

    let salvage_guard = if opts.salvage {
        let guard = SalvageSignalGuard::install()?;
        write_diagnostic(
            "neotape-extractor: warning: SALVAGE MODE: output is not fully verified; invalid frames will be skipped (send SIGINT/SIGTERM after the final volume if archive_end is missing)",
        );
        Some(guard)
    } else {
        None
    };

    while !state.is_complete() {
        let Some(mut client) =
            accept_reader_or_salvage_stop(&listener, salvage_guard.as_ref(), state.processed_frames)?
        else {
            break;
        };
        if state.debug {
            write_diagnostic("neotape-extractor: accepted reader connection");
        }
        let salvage_wake_fd = salvage_guard.as_ref().map(|g| g.read_fd.as_raw_fd());
        let complete = serve_reader_client(
            &mut client,
            &mut state,
            output,
            &mut catalog_output,
            salvage_wake_fd,
        );
        if let Some(fatal) = state.fatal_error {
            return Err(ExtractorError::Validation(fatal));
        }
        if complete {
            break;
        }
        if salvage_guard.is_some() && SALVAGE_STOP_REQUESTED.load(Ordering::SeqCst) {
            write_diagnostic(&format!(
                "neotape-extractor: warning: SALVAGE MODE stopped before completion (output is NOT fully verified): processed_frames={}",
                state.processed_frames
            ));
            break;
        }
        if let Some(rem) = state.validator.remaining_slices()
            && !rem.is_empty()
        {
            write_diagnostic(&format!(
                "neotape-extractor: reader disconnected: processed_frames={}; remaining slice(s) {rem}; waiting for next reader",
                state.processed_frames
            ));
        } else {
            write_diagnostic(&format!(
                "neotape-extractor: reader disconnected: processed_frames={}; waiting for next reader",
                state.processed_frames
            ));
        }
    }

    finalize_extractor_outputs(&state, opts.salvage, output, &mut catalog_output)
}
