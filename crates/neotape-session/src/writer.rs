//! Volume writer client session (`neotape-write`): 104-byte challenge-response auth,
//! bounded credit-pipelined writer thread, EOT/capacity handling, and resume position guard.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;

use neotape_core::common::hex_encode;
use neotape_core::format::{
    ArchiveUid, ChannelType, FIXED_HEADER_SIZE, FrameHeader, decode_header, has_frame_magic,
    verify_record_integrity,
};
use neotape_core::protocol::{
    MAX_REPLAY_WINDOW, Message, MessageType, decode_auth_response,
};
use neotape_core::signature::{
    TrustedKeyRing, random_auth_nonce, verify_auth_response,
};
use neotape_core::validate::{
    FrameDecision, FrameValidator, SignaturePolicy, SignatureStatus, ValidationMode,
};
use neotape_media::spool::{scan_spool_files, spool_file_number};
use neotape_media::socket::SocketStream;
use neotape_media::tape::{MediaDevice, MediaError, RecordEvent};
use thiserror::Error;

use crate::progress::{
    PeriodicProgress, ProgressMode, ProgressRenderMode, RateSampler, buffer_percent, count_rate,
    fmt_seq_or_dash, format_total_and_timing, humanize_bytes, resolve_progress_mode,
    write_diagnostic, write_progress_rendered,
};

/// Errors returned by authentication, resume checks, or volume writing.
#[derive(Debug, Error)]
pub enum WriterError {
    #[error("{0}")]
    Auth(String),
    #[error("{0}")]
    ResumePosition(String),
    #[error("{0}")]
    Protocol(String),
    #[error("{0}")]
    Media(#[from] MediaError),
    #[error("{0}")]
    Runtime(String),
}

/// Terminal outcome of one [`write_volume`] invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteStatus {
    /// Complete archive (through `archive_end`) committed cleanly.
    Complete,
    /// Current volume reached EOT, `--max-volume-bytes`, or `ENOSPC`; another volume is needed.
    VolumeFull,
}

/// Summary returned by [`write_volume`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteResult {
    pub status: WriteStatus,
    pub frames: u64,
    pub final_global_seq: u64,
}

/// Optional callback invoked on the output thread before the first frame is written to media.
pub type BeforeFirstWrite =
    Box<dyn FnOnce(&FrameHeader, &mut dyn MediaDevice) -> Result<(), WriterError> + Send>;

/// Authenticate the source server using the 104-byte challenge-response exchange bound to
/// `archive_uid` (`docs/spec/07-tcp-protocol.md`). Returns the authenticated `archive_uid`.
pub fn authenticate_source_server(
    stream: &mut SocketStream,
    keyring: &TrustedKeyRing,
) -> Result<ArchiveUid, WriterError> {
    let nonce =
        random_auth_nonce().map_err(|e| WriterError::Auth(format!("CSPRNG failed: {e}")))?;
    stream
        .write_message(&Message::auth_challenge(&nonce))
        .map_err(|e| WriterError::Auth(format!("send auth_challenge failed: {e}")))?;
    let resp = stream
        .read_message()
        .map_err(|e| WriterError::Auth(format!("read auth_response failed: {e}")))?
        .ok_or_else(|| {
            WriterError::Auth("unexpected disconnect during auth handshake".to_owned())
        })?;
    match resp.msg_type {
        MessageType::AuthResponse => {
            let bytes = decode_auth_response(&resp.payload)
                .map_err(|e| WriterError::Auth(e.to_string()))?;
            let (authed_uid, _key_id) = verify_auth_response(&bytes, &nonce, keyring)
                .map_err(|e| WriterError::Auth(format!("auth_response verification failed: {e}")))?;
            Ok(authed_uid)
        }
        MessageType::Error => {
            let msg = String::from_utf8_lossy(&resp.payload);
            let detail = if msg.is_empty() {
                "archiver auth failure"
            } else {
                msg.as_ref()
            };
            Err(WriterError::Auth(detail.to_owned()))
        }
        other => Err(WriterError::Auth(format!(
            "expected auth_response, got {other:?}"
        ))),
    }
}

/// Capacity-accounting wrapper around a [`MediaDevice`] for volume writing.
#[derive(Debug)]
pub struct RecordSink {
    device: Box<dyn MediaDevice>,
    is_tape: bool,
    capacity: Option<u64>,
    used: u64,
}

impl RecordSink {
    pub fn new(
        device: Box<dyn MediaDevice>,
        is_tape: bool,
        capacity: Option<u64>,
        initial_used: u64,
    ) -> Result<Self, MediaError> {
        if let Some(cap) = capacity
            && initial_used > cap
        {
            return Err(MediaError::io(
                device.device_label().to_owned(),
                "capacity limit",
                std::io::Error::from_raw_os_error(libc::ENOSPC),
            ));
        }
        Ok(Self {
            device,
            is_tape,
            capacity,
            used: initial_used,
        })
    }

    pub fn device_mut(&mut self) -> &mut dyn MediaDevice {
        &mut *self.device
    }

    /// Write one complete record. Returns `Ok(true)` if the tape drive reported early EOT
    /// after this record committed cleanly.
    pub fn write(&mut self, record: &[u8]) -> Result<bool, MediaError> {
        let len = u64::try_from(record.len()).expect("usize fits in u64");
        if let Some(cap) = self.capacity
            && len > cap - self.used
        {
            return Err(MediaError::io(
                self.device.device_label().to_owned(),
                "capacity limit",
                std::io::Error::from_raw_os_error(libc::ENOSPC),
            ));
        }
        if self.is_tape && self.device.status()?.eot() {
            return Err(MediaError::io(
                self.device.device_label().to_owned(),
                "end of tape",
                std::io::Error::from_raw_os_error(libc::ENOSPC),
            ));
        }
        self.device.write_record(record)?;
        self.used += len;
        Ok(self.is_tape && self.device.status()?.eot())
    }

    pub fn filemark(&mut self) -> Result<(), MediaError> {
        self.device.write_filemark(1)
    }

    pub fn sync_pending(&mut self) -> Result<(), MediaError> {
        self.device.sync_pending()
    }

    pub fn eject(&mut self) -> Result<(), MediaError> {
        self.device.eject()
    }
}

// ---------------------------------------------------------------------------
// Resume position guard (1-based slices & leading ch_catalog)
// ---------------------------------------------------------------------------

fn validate_preceding_resume_record(
    bytes: &[u8],
    first_frame: &FrameHeader,
    allow_foreign_prefix: bool,
) -> Result<(), WriterError> {
    let magic_ok = has_frame_magic(bytes);
    if first_frame.global_frame_seq_num == 1 {
        if !magic_ok {
            if allow_foreign_prefix {
                return Ok(());
            }
            return Err(WriterError::ResumePosition(
                "preceding spool file is not a valid NeoTape frame (use --skip-position-check to override)"
                    .to_owned(),
            ));
        }
        let (prev, _) = verify_record_integrity(bytes).map_err(|_| {
            WriterError::ResumePosition(
                "preceding frame failed integrity check (use --skip-position-check to override)"
                    .to_owned(),
            )
        })?;
        if prev.channel_type != ChannelType::ArchiveEnd
            || prev.archive_uid == first_frame.archive_uid
        {
            return Err(WriterError::ResumePosition(
                "preceding archive on medium is incomplete or uses the same archive_uid (use --skip-position-check to override)"
                    .to_owned(),
            ));
        }
        return Ok(());
    }

    if !magic_ok {
        return Err(WriterError::ResumePosition(
            "preceding record on medium is not a NeoTape frame (use --skip-position-check to override)"
                .to_owned(),
        ));
    }
    let (prev, _) = verify_record_integrity(bytes).map_err(|_| {
        WriterError::ResumePosition(
            "preceding frame failed integrity check (use --skip-position-check to override)"
                .to_owned(),
        )
    })?;
    if prev.archive_uid != first_frame.archive_uid {
        return Err(WriterError::ResumePosition(format!(
            "resume position mismatch: medium ends with archive {}, expected {} (use --skip-position-check to override)",
            hex_encode(&prev.archive_uid),
            hex_encode(&first_frame.archive_uid)
        )));
    }
    if prev.channel_type == ChannelType::ArchiveEnd {
        return Err(WriterError::ResumePosition(
            "resume position mismatch: preceding record is already archive_end (use --skip-position-check to override)"
                .to_owned(),
        ));
    }
    if !prev.is_end() {
        return Err(WriterError::ResumePosition(format!(
            "resume position mismatch: preceding stream (slice {}) on medium lacks END flag; remove partial files or reposition (use --skip-position-check to override)",
            prev.slice_seq_num
        )));
    }
    if prev.global_frame_seq_num + 1 != first_frame.global_frame_seq_num {
        return Err(WriterError::ResumePosition(format!(
            "resume position mismatch: medium ends at global_seq {}, expected {} before global_seq {} (use --skip-position-check to override)",
            prev.global_frame_seq_num,
            first_frame.global_frame_seq_num - 1,
            first_frame.global_frame_seq_num
        )));
    }
    let stream_ok = match first_frame.channel_type {
        ChannelType::Content if first_frame.slice_seq_num == 1 => {
            prev.channel_type == ChannelType::Catalog
        }
        ChannelType::Content => {
            prev.channel_type == ChannelType::Content
                && prev.slice_seq_num + 1 == first_frame.slice_seq_num
        }
        ChannelType::ArchiveEnd => {
            matches!(
                prev.channel_type,
                ChannelType::Catalog | ChannelType::Content
            )
        }
        ChannelType::Catalog => false,
    };
    if !stream_ok {
        return Err(WriterError::ResumePosition(format!(
            "resume position mismatch: medium ends at {:?} slice {}, incompatible with resumed {:?} slice {} (use --skip-position-check to override)",
            prev.channel_type, prev.slice_seq_num, first_frame.channel_type, first_frame.slice_seq_num
        )));
    }
    Ok(())
}

/// Detect a POSIX `ustar` tar header block (used to identify a BOT recovery bundle on tape).
#[must_use]
pub fn is_ustar_header(record: &[u8]) -> bool {
    if record.len() < 512 {
        return false;
    }
    if &record[257..265] != b"ustar\x0000" {
        return false;
    }
    let mut sum = 0u32;
    for (i, &b) in record[..512].iter().enumerate() {
        sum += if (148..156).contains(&i) {
            u32::from(b' ')
        } else {
            u32::from(b)
        };
    }
    let mut stored = 0u32;
    let mut digits = 0usize;
    for &c in &record[148..156] {
        if (b'0'..=b'7').contains(&c) {
            stored = stored * 8 + u32::from(c - b'0');
            digits += 1;
        } else if c != b' ' || digits != 0 {
            break;
        }
    }
    digits > 0 && stored == sum
}

fn return_to_file_start(device: &mut dyn MediaDevice, fileno: i32) -> Result<(), WriterError> {
    let move_res = if fileno == 0 {
        device.rewind()
    } else {
        device.status().and_then(|st| {
            if st.fileno < 0 {
                return Err(MediaError::io(
                    device.device_label().to_owned(),
                    "tape file number",
                    std::io::Error::from_raw_os_error(libc::EIO),
                ));
            }
            if st.fileno < fileno {
                device.space_fwd_filemarks(fileno - st.fileno)
            } else {
                device.space_back_filemarks(st.fileno - fileno + 1)?;
                device.space_fwd_filemarks(1)
            }
        })
    };

    let detail = match move_res.and_then(|()| device.status()) {
        Ok(st) if st.fileno == fileno && st.blkno == 0 => return Ok(()),
        Ok(st) => format!("drive reports file {} block {}", st.fileno, st.blkno),
        Err(e) => e.to_string(),
    };
    Err(WriterError::ResumePosition(format!(
        "tape position is unknown after the resume position check ({detail}); expected start of tape file {fileno}. Position the tape again before retrying"
    )))
}

struct VolumeStart {
    first_file: i32,
    last_file: i32,
    record: RecordEvent,
}

fn read_volume_start(device: &mut dyn MediaDevice) -> Result<VolumeStart, MediaError> {
    device.rewind()?;
    let mut first_file = 0;
    let mut last_file = 0;
    let mut record = device.read_record()?;
    if let RecordEvent::Record { ref data, .. } = record
        && is_ustar_header(data)
    {
        device.space_fwd_filemarks(1)?;
        first_file = 1;
        last_file = 1;
        record = device.read_record()?;
    }
    if matches!(record, RecordEvent::Filemark { .. }) {
        last_file += 1;
        record = device.read_record()?;
    }
    Ok(VolumeStart {
        first_file,
        last_file,
        record,
    })
}

fn validate_volume_start_record(
    next: &RecordEvent,
    first_frame: &FrameHeader,
) -> Result<(), WriterError> {
    let mismatch = |found: &str| {
        WriterError::ResumePosition(format!(
            "resume position mismatch: the medium {found} where slice {} (global_seq {}) is to start; position the tape after the previous tape file's filemark (use --skip-position-check to override)",
            first_frame.slice_seq_num, first_frame.global_frame_seq_num
        ))
    };
    match next {
        RecordEvent::End => Ok(()),
        RecordEvent::Filemark { .. } => Err(mismatch("has an empty tape file")),
        RecordEvent::Record { data, .. } => {
            if !has_frame_magic(data) {
                return Err(mismatch("has data that is not a NeoTape frame"));
            }
            let (hdr, _) = verify_record_integrity(data)
                .map_err(|e| mismatch(&format!("has an invalid frame ({e})")))?;
            if hdr.archive_uid != first_frame.archive_uid {
                return Err(mismatch(&format!(
                    "has archive {}",
                    hex_encode(&hdr.archive_uid)
                )));
            }
            if hdr.global_frame_seq_num != first_frame.global_frame_seq_num {
                return Err(mismatch(&format!(
                    "has global_seq {} of this archive",
                    hdr.global_frame_seq_num
                )));
            }
            Ok(())
        }
    }
}

/// Verify that a tape device is positioned at a valid resume boundary for `first_frame`,
/// returning the tape to the exact start of its tape file before returning.
pub fn verify_tape_resume_position(
    device: &mut dyn MediaDevice,
    first_frame: &FrameHeader,
) -> Result<(), WriterError> {
    let st = device.status()?;
    if st.blkno > 0 {
        return Err(WriterError::ResumePosition(
            "tape is positioned inside a tape file; expected position right after a filemark (use --skip-position-check to override)"
                .to_owned(),
        ));
    }
    if st.fileno < 0 {
        return Err(WriterError::ResumePosition(
            "the drive does not report the tape file number; cannot verify resume position (use --skip-position-check to override)"
                .to_owned(),
        ));
    }
    let fileno = st.fileno;
    let starts_archive = first_frame.global_frame_seq_num == 1;

    if starts_archive && st.bot() {
        if !st.eod() {
            return Err(WriterError::ResumePosition(
                "tape at BOT contains existing data; use --erase or --skip-position-check to override"
                    .to_owned(),
            ));
        }
        return Ok(());
    }

    // M10: starting a new archive mid-tape requires EOD at `fileno` so subsequent archives
    // on the same tape are never silently overwritten.
    if starts_archive && !st.eod() {
        let at_curr = device.read_record();
        return_to_file_start(device, fileno)?;
        match at_curr {
            Ok(RecordEvent::End) => {}
            Ok(_) => {
                return Err(WriterError::ResumePosition(format!(
                    "tape at file {fileno} is not at EOD and contains subsequent data; use --append to space to EOD or --skip-position-check to override"
                )));
            }
            Err(e) => {
                return Err(WriterError::ResumePosition(format!(
                    "cannot verify EOD at file {fileno}: {e} (use --skip-position-check to override)"
                )));
            }
        }
    }

    if !starts_archive && fileno <= 2 {
        let start_res = read_volume_start(device);
        let return_res = return_to_file_start(device, fileno);
        return_res?;
        let start = start_res.map_err(|e| {
            WriterError::ResumePosition(format!(
                "cannot read the medium around the resume position: {e} (use --skip-position-check to override)"
            ))
        })?;
        if fileno <= start.last_file {
            if fileno < start.first_file {
                return Err(WriterError::ResumePosition(
                    "tape is at BOT and begins with a recovery bundle; position the tape after the bundle (use --skip-position-check to override)"
                        .to_owned(),
                ));
            }
            if first_frame.volume_seq_num <= 1 {
                return Err(WriterError::ResumePosition(format!(
                    "tape holds no frame before this position, but archiver is resuming slice {} on volume 1 (use --skip-position-check to override)",
                    first_frame.slice_seq_num
                )));
            }
            return validate_volume_start_record(&start.record, first_frame);
        }
    }

    let prev_res = device
        .space_back_filemarks(1)
        .and_then(|()| device.space_back_records(1))
        .and_then(|()| device.read_record());
    let return_res = return_to_file_start(device, fileno);
    return_res?;
    let prev = prev_res.map_err(|e| {
        WriterError::ResumePosition(format!(
            "cannot read the medium around the resume position: {e} (use --skip-position-check to override)"
        ))
    })?;
    let RecordEvent::Record { data, .. } = prev else {
        return Err(WriterError::ResumePosition(
            "unable to read final record before filemark (use --skip-position-check to override)"
                .to_owned(),
        ));
    };
    validate_preceding_resume_record(&data, first_frame, true)
}

/// Verify that a spool directory ends at a valid resume boundary for `first_frame`.
pub fn verify_spool_resume_position(
    spool_root: &Path,
    first_frame: &FrameHeader,
) -> Result<(), WriterError> {
    let scan = scan_spool_files(spool_root)?;
    let starts_archive = first_frame.global_frame_seq_num == 1;
    if scan.files.is_empty() {
        if starts_archive || first_frame.volume_seq_num > 1 {
            return Ok(());
        }
        return Err(WriterError::ResumePosition(format!(
            "spool has no finalized tape files, but archiver is resuming slice {} on volume 1 (use --skip-position-check to override)",
            first_frame.slice_seq_num
        )));
    }

    let (_, ref last_file) = scan.files[scan.files.len() - 1];
    if !starts_archive
        && first_frame.volume_seq_num > 1
        && scan.files.len() == 1
        && spool_file_number(last_file) == Some(0)
        && std::fs::metadata(last_file).is_ok_and(|m| m.len() == 0)
    {
        return Ok(());
    }

    let mut input = File::open(last_file).map_err(|e| {
        WriterError::ResumePosition(format!("cannot open spool file {}: {e}", last_file.display()))
    })?;
    let file_size = input
        .metadata()
        .map_err(|e| WriterError::ResumePosition(format!("stat {}: {e}", last_file.display())))?
        .len();
    if file_size < u64::try_from(FIXED_HEADER_SIZE).expect("512 fits in u64") {
        return Err(WriterError::ResumePosition(format!(
            "spool file {} is smaller than a frame header (use --skip-position-check to override)",
            last_file.display()
        )));
    }
    let mut head = [0u8; FIXED_HEADER_SIZE];
    input.read_exact(&mut head).map_err(|e| {
        WriterError::ResumePosition(format!(
            "failed to read header from {}: {e}",
            last_file.display()
        ))
    })?;
    if !has_frame_magic(&head) {
        return Err(WriterError::ResumePosition(format!(
            "spool file {} does not begin with a NeoTape frame (use --skip-position-check to override)",
            last_file.display()
        )));
    }
    let hdr = decode_header(&head).map_err(|e| {
        WriterError::ResumePosition(format!(
            "spool file {} has invalid header ({e}) (use --skip-position-check to override)",
            last_file.display()
        ))
    })?;
    let block_size = u64::try_from(hdr.record_size()).expect("usize fits in u64");
    if file_size < block_size || !file_size.is_multiple_of(block_size) {
        return Err(WriterError::ResumePosition(format!(
            "spool file {} contains a partial trailing record; remove incomplete slice files first (use --skip-position-check to override)",
            last_file.display()
        )));
    }

    let mut record = vec![0u8; hdr.record_size()];
    input
        .seek(SeekFrom::Start(file_size - block_size))
        .and_then(|_| input.read_exact(&mut record))
        .map_err(|e| {
            WriterError::ResumePosition(format!(
                "failed to read final record from {}: {e}",
                last_file.display()
            ))
        })?;
    validate_preceding_resume_record(&record, first_frame, false)
}

// ---------------------------------------------------------------------------
// Pipelined volume writer session
// ---------------------------------------------------------------------------

enum PendingItem {
    Frame {
        header: Box<FrameHeader>,
        bytes: Vec<u8>,
    },
    Filemark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionStatus {
    Running,
    Complete,
    VolumeFull,
    Failed,
}

struct SessionState {
    queue: VecDeque<PendingItem>,
    queued_bytes: usize,
    slot_limit: usize,
    granted_credits: u64,
    in_flight_frames: u64,
    stop_credits: bool,
    input_closed: bool,
    status: SessionStatus,
    error: Option<WriterError>,
    tx_error: Option<String>,
    input_bytes: u64,
    output_bytes: u64,
    frames: u64,
    last_volume_seq: u64,
    last_slice_seq: u64,
    last_global_seq: u64,
    last_was_archive_end: bool,
}

impl SessionState {
    fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            queued_bytes: 0,
            slot_limit: 1,
            granted_credits: 0,
            in_flight_frames: 0,
            stop_credits: false,
            input_closed: false,
            status: SessionStatus::Running,
            error: None,
            tx_error: None,
            input_bytes: 0,
            output_bytes: 0,
            frames: 0,
            last_volume_seq: 0,
            last_slice_seq: 0,
            last_global_seq: 0,
            last_was_archive_end: false,
        }
    }

    fn reserve_credit_delta(&mut self) -> u32 {
        if self.status != SessionStatus::Running || self.stop_credits {
            return 0;
        }
        let active = self.in_flight_frames + self.granted_credits;
        let limit = u64::try_from(self.slot_limit).expect("usize fits in u64");
        if active >= limit {
            return 0;
        }
        let avail = limit - active;
        let delta = u32::try_from(avail.min(u64::from(u32::MAX))).unwrap_or(u32::MAX);
        self.granted_credits += u64::from(delta);
        delta
    }
}

enum TxCommand {
    Credit(u32),
    AckAndCredit { ack_seq: u64, credit_delta: u32 },
    ShutdownWrite,
    SendErrorAndShutdownWrite(String),
}

struct SharedSession {
    state: Mutex<SessionState>,
    cv: Condvar,
    tx_chan: Mutex<Option<mpsc::Sender<TxCommand>>>,
}

impl SharedSession {
    fn send_tx(&self, cmd: TxCommand) -> Result<(), WriterError> {
        let guard = self
            .tx_chan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(ref tx) = *guard else {
            return Err(WriterError::Protocol("writer tx channel closed".to_owned()));
        };
        tx.send(cmd)
            .map_err(|_| WriterError::Protocol("writer tx thread disconnected".to_owned()))
    }

    fn close_tx_chan(&self) {
        let mut guard = self
            .tx_chan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = guard.take();
    }

    /// Reserve and enqueue `next_frame` credits without blocking on socket writes (breaks the
    /// Unix-socket 3-way deadlock between archiver send, writer ACK send, and `receive_loop` — M1).
    fn replenish_credits(&self) -> Result<(), WriterError> {
        let delta = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.reserve_credit_delta()
        };
        if delta > 0 {
            self.send_tx(TxCommand::Credit(delta))?;
        }
        Ok(())
    }
}

fn tx_thread_main(
    shared: &Arc<SharedSession>,
    mut tx_stream: SocketStream,
    rx: &mpsc::Receiver<TxCommand>,
) -> Option<String> {
    let mut write_err: Option<String> = None;
    while let Ok(cmd) = rx.recv() {
        match cmd {
            TxCommand::Credit(delta) => {
                if let Err(e) = tx_stream.write_message(&Message::next_frame(delta)) {
                    write_err = Some(e.to_string());
                    break;
                }
            }
            TxCommand::AckAndCredit {
                ack_seq,
                credit_delta,
            } => {
                if let Err(e) = tx_stream.write_message(&Message::ack_frame(ack_seq)) {
                    write_err = Some(e.to_string());
                    break;
                }
                if credit_delta > 0
                    && let Err(e) = tx_stream.write_message(&Message::next_frame(credit_delta))
                {
                    write_err = Some(e.to_string());
                    break;
                }
            }
            TxCommand::ShutdownWrite => {
                let _ = tx_stream.shutdown_write();
                return None;
            }
            TxCommand::SendErrorAndShutdownWrite(msg) => {
                let _ = tx_stream.send_error(msg);
                let _ = tx_stream.shutdown_write();
                return None;
            }
        }
    }

    if let Some(ref msg) = write_err {
        {
            let mut st = shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.stop_credits = true;
            st.tx_error = Some(msg.clone());
            if st.status == SessionStatus::Running {
                st.status = SessionStatus::Failed;
                st.error = Some(WriterError::Protocol(msg.clone()));
            }
        }
        shared.cv.notify_all();
    }
    write_err
}

/// Options for [`write_volume`].
pub struct WriteVolumeOptions {
    pub sig_policy: SignaturePolicy,
    pub pinned_uid: Option<ArchiveUid>,
    pub buffer_capacity: usize,
    pub resume_mode: bool,
    pub before_first_write: Option<BeforeFirstWrite>,
    pub progress_mode: ProgressMode,
    pub total_bytes: Option<u64>,
    pub debug: bool,
}

impl std::fmt::Debug for WriteVolumeOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteVolumeOptions")
            .field("buffer_capacity", &self.buffer_capacity)
            .field("resume_mode", &self.resume_mode)
            .field("debug", &self.debug)
            .finish_non_exhaustive()
    }
}

fn commit_frame_item(
    shared: &Arc<SharedSession>,
    sink: &mut RecordSink,
    before_first_write: &mut Option<BeforeFirstWrite>,
    checked_first: &mut bool,
    buffer_capacity: usize,
    header: &FrameHeader,
    bytes: &[u8],
) -> Result<Option<SessionStatus>, WriterError> {
    if !*checked_first {
        if let Some(check) = before_first_write.take() {
            check(header, sink.device_mut())?;
        }
        *checked_first = true;
        if header.channel_type != ChannelType::ArchiveEnd {
            let max_slots = usize::try_from(MAX_REPLAY_WINDOW).expect("1024 fits in usize");
            let slots = (buffer_capacity / header.record_size()).clamp(1, max_slots);
            let mut st = shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.slot_limit = slots;
        }
    }

    let at_eot = match sink.write(bytes) {
        Ok(eot) => eot,
        Err(err) if err.is_enospc() => {
            // This record was not written or ACKed. Durably flush any earlier ACKed
            // records in the current spool file; if THAT fsync fails (even with ENOSPC),
            // propagate a fatal error rather than silently losing ACKed frames (B2).
            sink.sync_pending()?;
            return Ok(Some(SessionStatus::VolumeFull));
        }
        Err(err) => return Err(WriterError::Media(err)),
    };
    let is_archive_end = header.channel_type == ChannelType::ArchiveEnd;
    let stop_after = at_eot || is_archive_end;

    let delta = {
        let mut st = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.output_bytes += u64::try_from(bytes.len()).expect("usize fits in u64");
        st.frames += 1;
        st.last_volume_seq = header.volume_seq_num;
        st.last_slice_seq = header.slice_seq_num;
        st.last_global_seq = header.global_frame_seq_num;
        st.last_was_archive_end = is_archive_end;
        st.in_flight_frames = st.in_flight_frames.saturating_sub(1);
        if stop_after {
            st.stop_credits = true;
            0
        } else {
            st.reserve_credit_delta()
        }
    };
    shared.send_tx(TxCommand::AckAndCredit {
        ack_seq: header.global_frame_seq_num,
        credit_delta: delta,
    })?;

    if is_archive_end {
        sink.filemark()?;
        return Ok(Some(SessionStatus::Complete));
    }
    if at_eot {
        sink.sync_pending()?;
        return Ok(Some(SessionStatus::VolumeFull));
    }
    Ok(None)
}

fn output_thread_main(
    shared: &Arc<SharedSession>,
    mut sink: RecordSink,
    mut before_first_write: Option<BeforeFirstWrite>,
    buffer_capacity: usize,
    abort_rx: &SocketStream,
) -> RecordSink {
    let mut final_status = SessionStatus::Failed;
    let mut final_error: Option<WriterError> = None;
    let mut checked_first = false;

    let res: Result<SessionStatus, WriterError> = (|| loop {
        let item = {
            let mut st = shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while st.status == SessionStatus::Running && !st.input_closed && st.queue.is_empty() {
                st = shared
                    .cv
                    .wait(st)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            if st.status != SessionStatus::Running {
                return Ok(st.status);
            }
            let Some(item) = st.queue.pop_front() else {
                return Ok(SessionStatus::Failed);
            };
            if let PendingItem::Frame { ref bytes, .. } = item {
                st.queued_bytes = st.queued_bytes.saturating_sub(bytes.len());
            }
            shared.cv.notify_all();
            item
        };

        match item {
            PendingItem::Filemark => sink.filemark()?,
            PendingItem::Frame { header, bytes } => {
                if let Some(done) = commit_frame_item(
                    shared,
                    &mut sink,
                    &mut before_first_write,
                    &mut checked_first,
                    buffer_capacity,
                    &header,
                    &bytes,
                )? {
                    return Ok(done);
                }
            }
        }
    })();

    match res {
        Ok(status) => final_status = status,
        Err(err) => final_error = Some(err),
    }

    let is_protocol_err = matches!(final_error, Some(WriterError::Protocol(_)));
    let local_err_msg = match &final_error {
        Some(WriterError::Media(e)) => Some(e.to_string()),
        Some(WriterError::ResumePosition(m) | WriterError::Runtime(m)) => Some(m.clone()),
        _ => None,
    };

    let already_failed = {
        let mut st = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.stop_credits = true;
        if st.status == SessionStatus::Running {
            st.status = final_status;
            st.error = final_error;
            false
        } else {
            true
        }
    };
    shared.cv.notify_all();

    if final_status == SessionStatus::Failed {
        if let Some(msg) = local_err_msg {
            let _ = shared.send_tx(TxCommand::SendErrorAndShutdownWrite(msg));
            // Abort the reader half on local media/resume faults so an archiver blocked sending
            // a frame unblocks immediately, drains our Error message, and lets tx_thread finish.
            if !is_protocol_err {
                let _ = abort_rx.shutdown_read();
            }
        } else if !already_failed && !is_protocol_err {
            let _ = shared.send_tx(TxCommand::ShutdownWrite);
        }
    } else if !already_failed {
        let _ = shared.send_tx(TxCommand::ShutdownWrite);
    }
    sink
}

fn discard_until_close(rx: &mut SocketStream, shared: &SharedSession) {
    let _ = rx.set_read_timeout(Some(std::time::Duration::from_millis(200)));
    let mut scratch = vec![0u8; 65536];
    loop {
        match rx.read(&mut scratch) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                let tx_failed = shared
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .tx_error
                    .is_some();
                if tx_failed {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = rx.set_read_timeout(None);
}

fn start_writer_progress(
    shared: &Arc<SharedSession>,
    capacity: usize,
    render_mode: ProgressRenderMode,
    total_bytes: Option<u64>,
) -> Option<PeriodicProgress> {
    let progress_shared = Arc::clone(shared);
    let mut sampler = RateSampler::new();
    PeriodicProgress::start_if_enabled(render_mode, move || {
        let (input, output, frames, queued, vol, slice, gseq) = {
            let st = progress_shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                st.input_bytes,
                st.output_bytes,
                st.frames,
                st.queued_bytes,
                st.last_volume_seq,
                st.last_slice_seq,
                st.last_global_seq,
            )
        };
        let rates = sampler.sample(input, output, frames);
        let timing = format_total_and_timing(output, total_bytes, sampler.elapsed());
        let (v, s, f) = if frames > 0 {
            (
                fmt_seq_or_dash(vol),
                fmt_seq_or_dash(slice),
                fmt_seq_or_dash(gseq),
            )
        } else {
            ("-".to_owned(), "-".to_owned(), "-".to_owned())
        };
        write_progress_rendered(
            render_mode,
            &format!(
                "in {:>5}/s out {:>5}/s | {timing} | buf {:>3}% | v{v} s{s} f{f} {}/s",
                humanize_bytes(rates.input_bps),
                humanize_bytes(rates.output_bps),
                buffer_percent(queued, capacity),
                count_rate(rates.items_per_sec),
            ),
        );
    })
}

struct ReceiverContext {
    sig_policy: SignaturePolicy,
    pinned_uid: Option<ArchiveUid>,
    resume_mode: bool,
    debug: bool,
    validator: Option<FrameValidator>,
    warned_unverified: bool,
}

impl ReceiverContext {
    fn decode_message(&mut self, message: Message) -> Result<(PendingItem, bool), WriterError> {
        match message.msg_type {
            MessageType::TapeEof => {
                let discard = self.resume_mode && self.validator.is_none();
                Ok((PendingItem::Filemark, discard))
            }
            MessageType::FrameRecord => {
                let data = message.payload;
                if self.validator.is_none() {
                    let hdr = decode_header(&data)
                        .map_err(|e| WriterError::Protocol(e.to_string()))?;
                    let mut v = if hdr.global_frame_seq_num == 1 {
                        FrameValidator::new(ValidationMode::Normal, self.sig_policy.clone())
                    } else {
                        FrameValidator::new_mid_archive(
                            ValidationMode::Normal,
                            self.sig_policy.clone(),
                        )
                    }
                    .map_err(|e| WriterError::Protocol(e.to_string()))?;
                    if let Some(uid) = self.pinned_uid {
                        v.pin_archive_uid(uid);
                    }
                    if self.debug {
                        write_diagnostic(&format!(
                            "neotape-write: first frame: block_size={} archive_name=\"{}\" volume_seq={} slice_seq={} global_seq={}",
                            hdr.record_size(),
                            hdr.archive_name,
                            hdr.volume_seq_num,
                            hdr.slice_seq_num,
                            hdr.global_frame_seq_num
                        ));
                    }
                    self.validator = Some(v);
                }
                let v = self.validator.as_mut().expect("validator initialized");
                let decision = v
                    .validate_record(&data)
                    .map_err(|e| WriterError::Protocol(e.to_string()))?;
                let FrameDecision::Accepted {
                    header,
                    is_replay,
                    signature_status,
                    warnings,
                    ..
                } = decision
                else {
                    return Err(WriterError::Protocol(
                        "unexpected validation decision".to_owned(),
                    ));
                };
                if is_replay {
                    return Err(WriterError::Protocol(
                        "producer replay within writer connection".to_owned(),
                    ));
                }
                for w in warnings {
                    write_diagnostic(&format!("neotape-write: warning: {w}"));
                }
                if signature_status == SignatureStatus::SignedUnverified && !self.warned_unverified
                {
                    write_diagnostic(
                        "neotape-write: warning: signed frames are being written without authentication because no public key is configured",
                    );
                    self.warned_unverified = true;
                }
                Ok((
                    PendingItem::Frame {
                        header: Box::new(header),
                        bytes: data,
                    },
                    false,
                ))
            }
            MessageType::Error => {
                let text = String::from_utf8_lossy(&message.payload);
                Err(WriterError::Protocol(format!("source error: {text}")))
            }
            other => Err(WriterError::Protocol(format!(
                "unexpected writer response: {other:?}"
            ))),
        }
    }
}

/// Wait for the next wire message using the active 200ms socket `SO_RCVTIMEO`, exiting cleanly
/// with `Ok(None)` when `output_thread_main` already ended the session (including if a stray or
/// misbehaving peer stalls mid-message — m1 / Nit 2), aborting stalled incomplete messages after
/// 30s of zero progress, and surfacing producer `MessageType::Error` frames even if the output
/// thread transitioned to `Failed` (M1c).
fn read_next_message_or_stop(
    shared: &SharedSession,
    rx_stream: &mut SocketStream,
) -> Result<Option<Message>, WriterError> {
    const MID_MSG_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
    let msg = match rx_stream.read_message_with_active_timeout(MID_MSG_IDLE_TIMEOUT, || {
        let st = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.status != SessionStatus::Running
    }) {
        Ok(m) => m,
        Err(err) => {
            let st = shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.status != SessionStatus::Running {
                return Ok(None);
            }
            return Err(WriterError::Protocol(err.to_string()));
        }
    };
    let Some(message) = msg else {
        let st = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.status != SessionStatus::Running {
            return Ok(None);
        }
        return Err(WriterError::Protocol("unexpected disconnect".to_owned()));
    };
    if message.msg_type == MessageType::Error {
        let text = String::from_utf8_lossy(&message.payload);
        return Err(WriterError::Protocol(format!("source error: {text}")));
    }
    let st = shared
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if st.status != SessionStatus::Running {
        return Ok(None);
    }
    Ok(Some(message))
}

fn receive_loop(
    shared: &Arc<SharedSession>,
    rx_stream: &mut SocketStream,
    ctx: &mut ReceiverContext,
) -> Result<(), WriterError> {
    // Configure a 200ms SO_RCVTIMEO once for the session so both pre-message waits and partial
    // mid-message stalls wake promptly without per-frame setsockopt/poll overhead.
    let _ = rx_stream.set_read_timeout(Some(std::time::Duration::from_millis(200)));
    let res = receive_loop_inner(shared, rx_stream, ctx);
    let _ = rx_stream.set_read_timeout(None);
    res
}

fn receive_loop_inner(
    shared: &Arc<SharedSession>,
    rx_stream: &mut SocketStream,
    ctx: &mut ReceiverContext,
) -> Result<(), WriterError> {
    loop {
        {
            let mut st = shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while st.status == SessionStatus::Running && st.queue.len() >= st.slot_limit * 2 + 2 {
                st = shared
                    .cv
                    .wait(st)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            if st.status != SessionStatus::Running {
                return Ok(());
            }
        }

        if let Err(err) = shared.replenish_credits() {
            let st = shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let local_failed = st.status != SessionStatus::Running
                && !matches!(st.error, Some(WriterError::Protocol(_)));
            drop(st);
            if local_failed {
                return Ok(());
            }
            if let Some(msg) = rx_stream.read_pending_error_message() {
                return Err(WriterError::Protocol(format!("source error: {msg}")));
            }
            return Err(err);
        }

        let Some(message) = read_next_message_or_stop(shared, rx_stream)? else {
            return Ok(());
        };

        let (item, discard) = ctx.decode_message(message)?;
        let mut reached_archive_end = false;
        {
            let mut st = shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.status != SessionStatus::Running {
                return Ok(());
            }
            if st.granted_credits == 0 {
                return Err(WriterError::Protocol(
                    "received unrequested item from source".to_owned(),
                ));
            }
            st.granted_credits -= 1;
            if discard {
                continue;
            }
            if let PendingItem::Frame {
                ref header,
                ref bytes,
            } = item
            {
                st.in_flight_frames += 1;
                st.input_bytes += u64::try_from(bytes.len()).expect("usize fits in u64");
                st.queued_bytes += bytes.len();
                if header.channel_type == ChannelType::ArchiveEnd {
                    st.stop_credits = true;
                    st.input_closed = true;
                    reached_archive_end = true;
                }
            }
            st.queue.push_back(item);
        }
        shared.cv.notify_all();
        if reached_archive_end {
            return Ok(());
        }
    }
}

fn finish_write_volume(
    shared: &SharedSession,
    rx_stream: &mut SocketStream,
    returned_sink: RecordSink,
    receive_error: Option<WriterError>,
    tx_handle: thread::JoinHandle<Option<String>>,
) -> Result<(RecordSink, WriteResult), WriterError> {
    let is_source_err = |e: &WriterError| {
        matches!(e, WriterError::Protocol(msg) if msg.starts_with("source error:"))
    };
    let cur_status = shared
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .status;
    if matches!(cur_status, SessionStatus::Complete | SessionStatus::VolumeFull) {
        // Drain any remaining inbound bytes BEFORE joining tx_handle so an archiver blocked
        // mid-frame unblocks, drains our final ACKs + ShutdownWrite, and closes cleanly.
        discard_until_close(rx_stream, shared);
    } else if receive_error.as_ref().is_some_and(|e| !is_source_err(e)) {
        // Local receiver error (not a producer Error frame): unblock a peer stuck writing so
        // tx_handle cannot stall waiting to flush earlier ACKs.
        let _ = rx_stream.shutdown_read();
    }
    shared.close_tx_chan();
    let tx_err = tx_handle
        .join()
        .unwrap_or_else(|_| Some("writer tx thread panicked".to_owned()));

    let (status, out_err, frames, final_global_seq) = {
        let mut st = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (st.status, st.error.take(), st.frames, st.last_global_seq)
    };
    if let Some(err) = receive_error.as_ref()
        && is_source_err(err)
        && matches!(out_err, None | Some(WriterError::Protocol(_)))
    {
        return Err(receive_error.expect("checked Some"));
    }
    if let Some(err) = out_err {
        if matches!(err, WriterError::Protocol(_))
            && let Some(msg) = rx_stream.read_pending_error_message()
        {
            return Err(WriterError::Protocol(format!("source error: {msg}")));
        }
        return Err(err);
    }
    if let Some(err) = receive_error {
        return Err(err);
    }
    // m3: surface final-ACK delivery failures even when output_thread already reached
    // Complete or VolumeFull (so the caller knows the source never got the final ACK).
    if let Some(msg) = tx_err {
        return Err(WriterError::Protocol(format!(
            "failed to send acknowledgement to source: {msg}"
        )));
    }

    match status {
        SessionStatus::Complete => Ok((
            returned_sink,
            WriteResult {
                status: WriteStatus::Complete,
                frames,
                final_global_seq,
            },
        )),
        SessionStatus::VolumeFull => Ok((
            returned_sink,
            WriteResult {
                status: WriteStatus::VolumeFull,
                frames,
                final_global_seq,
            },
        )),
        SessionStatus::Running | SessionStatus::Failed => Err(WriterError::Protocol(
            "archive ended without archive_end".to_owned(),
        )),
    }
}

/// Execute one pipelined per-volume write session over an already-connected (and optionally
/// authenticated) socket stream, returning the sink and [`WriteResult`].
pub fn write_volume(
    mut rx_stream: SocketStream,
    sink: RecordSink,
    opts: WriteVolumeOptions,
) -> Result<(RecordSink, WriteResult), WriterError> {
    if opts.buffer_capacity == 0 {
        return Err(WriterError::Runtime(
            "output buffer must not be empty".to_owned(),
        ));
    }
    let tx_stream = rx_stream
        .try_clone()
        .map_err(|e| WriterError::Protocol(format!("clone socket failed: {e}")))?;
    let abort_rx = rx_stream
        .try_clone()
        .map_err(|e| WriterError::Protocol(format!("clone socket failed: {e}")))?;

    let (tx_sender, tx_receiver) = mpsc::channel();
    let shared = Arc::new(SharedSession {
        state: Mutex::new(SessionState::new()),
        cv: Condvar::new(),
        tx_chan: Mutex::new(Some(tx_sender)),
    });

    let render_mode = resolve_progress_mode(opts.progress_mode, false);
    let mut progress =
        start_writer_progress(&shared, opts.buffer_capacity, render_mode, opts.total_bytes);
    let tx_shared = Arc::clone(&shared);
    let tx_handle = thread::spawn(move || tx_thread_main(&tx_shared, tx_stream, &tx_receiver));
    let out_shared = Arc::clone(&shared);
    let capacity = opts.buffer_capacity;
    let before_first = opts.before_first_write;
    let out_handle = thread::spawn(move || {
        output_thread_main(&out_shared, sink, before_first, capacity, &abort_rx)
    });

    let mut ctx = ReceiverContext {
        sig_policy: opts.sig_policy,
        pinned_uid: opts.pinned_uid,
        resume_mode: opts.resume_mode,
        debug: opts.debug,
        validator: None,
        warned_unverified: false,
    };
    let receive_error = receive_loop(&shared, &mut rx_stream, &mut ctx).err();

    {
        let mut st = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.stop_credits = true;
        st.input_closed = true;
    }
    shared.cv.notify_all();

    let returned_sink = out_handle
        .join()
        .map_err(|_| WriterError::Runtime("output thread panicked".to_owned()))?;
    if let Some(ref mut p) = progress {
        p.stop();
    }

    finish_write_volume(&shared, &mut rx_stream, returned_sink, receive_error, tx_handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use neotape_core::format::{
        ArchiveEndSideband, FLAG_END, FLAG_SIDEBAND, PayloadKind, build_record,
        chain_archive_digest_step, default_header_template,
    };
    use neotape_media::ioctl::{GMT_BOT, GMT_EOD, GMT_ONLINE, TapeStatus};
    use neotape_media::socket::{EndpointAddress, SocketListener};
    use tempfile::TempDir;

    fn make_frame(
        uid: [u8; 32],
        ch: ChannelType,
        slice: u64,
        gseq: u64,
        flags: u64,
        payload: &[u8],
        sideband: [u8; 128],
    ) -> (Vec<u8>, FrameHeader, [u8; 32]) {
        let mut h = default_header_template(
            PayloadKind::Pax,
            4,
            "writer-test".to_owned(),
            uid,
            [0u8; 32],
            1_718_400_000,
        );
        h.channel_type = ch;
        h.slice_seq_num = slice;
        h.global_frame_seq_num = gseq;
        h.channel_frame_seq_num = u64::from(ch != ChannelType::ArchiveEnd);
        h.flags = flags;
        h.sideband_data = sideband;
        let (rec, lh, _) = build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h, payload, None).unwrap();
        let (decoded, _) = verify_record_integrity(&rec).unwrap();
        (rec, decoded, lh)
    }

    #[derive(Debug)]
    struct FaultySinkDevice {
        label: String,
        fail_write_at: Option<usize>,
        fail_filemark_enospc: bool,
        fail_sync_enospc: bool,
        writes: usize,
        synced: Arc<AtomicBool>,
    }

    impl MediaDevice for FaultySinkDevice {
        fn device_label(&self) -> &str {
            &self.label
        }

        fn read_record(&mut self) -> Result<RecordEvent, MediaError> {
            Ok(RecordEvent::End)
        }

        fn write_record(&mut self, _data: &[u8]) -> Result<(), MediaError> {
            self.writes += 1;
            if self.fail_write_at == Some(self.writes) {
                return Err(MediaError::io(
                    "mock-faulty-sink",
                    "write_record",
                    io::Error::from_raw_os_error(libc::ENOSPC),
                ));
            }
            Ok(())
        }

        fn write_filemark(&mut self, _count: i32) -> Result<(), MediaError> {
            if self.fail_filemark_enospc {
                return Err(MediaError::io(
                    "mock-faulty-sink",
                    "write_filemark",
                    io::Error::from_raw_os_error(libc::ENOSPC),
                ));
            }
            Ok(())
        }

        fn sync_pending(&mut self) -> Result<(), MediaError> {
            self.synced.store(true, Ordering::SeqCst);
            if self.fail_sync_enospc {
                return Err(MediaError::io(
                    "mock-faulty-sink",
                    "fsync",
                    io::Error::from_raw_os_error(libc::ENOSPC),
                ));
            }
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

    fn run_writer_against_frames(
        items: Vec<Message>,
        device: FaultySinkDevice,
    ) -> Result<WriteResult, WriterError> {
        let dir = TempDir::new().unwrap();
        let addr = EndpointAddress::Unix(dir.path().join("w.sock"));
        let listener = SocketListener::bind(&addr).unwrap();
        let client_addr = addr.clone();

        let srv = thread::spawn(move || {
            let mut stream = listener.accept().unwrap();
            let mut idx = 0usize;
            while let Ok(Some(msg)) = stream.read_message() {
                if msg.msg_type == MessageType::NextFrame {
                    let credits = neotape_core::protocol::decode_next_frame(&msg.payload).unwrap();
                    for _ in 0..credits {
                        if idx < items.len() {
                            if stream.write_message(&items[idx]).is_err() {
                                return;
                            }
                            idx += 1;
                        }
                    }
                }
            }
        });

        let stream = SocketStream::connect(&client_addr).unwrap();
        let sink = RecordSink::new(Box::new(device), false, None, 0).unwrap();
        let res = write_volume(
            stream,
            sink,
            WriteVolumeOptions {
                buffer_capacity: 64 * 1024,
                sig_policy: SignaturePolicy::IntegrityOnly,
                pinned_uid: None,
                resume_mode: false,
                progress_mode: ProgressMode::Never,
                total_bytes: None,
                debug: false,
                before_first_write: None,
            },
        )
        .map(|(_, r)| r);
        let _ = srv.join();
        res
    }

    #[test]
    fn writer_enospc_on_filemark_or_sync_is_fatal_while_record_enospc_is_volume_full() {
        let uid = [0x77u8; 32];
        let (f1, _, lh1) = make_frame(
            uid,
            ChannelType::Content,
            1,
            1,
            FLAG_END,
            b"payload-1",
            [0u8; 128],
        );
        let sb = ArchiveEndSideband {
            total_slices: 1,
            total_content_bytes: 9,
            archive_digest: chain_archive_digest_step(&[0u8; 32], &lh1),
        }
        .encode();
        let (f2, _, _) = make_frame(
            uid,
            ChannelType::ArchiveEnd,
            0,
            2,
            FLAG_END | FLAG_SIDEBAND,
            &[],
            sb,
        );
        let msgs = vec![
            Message::frame_record(f1),
            Message::tape_eof(),
            Message::frame_record(f2),
        ];

        // B2 case 1: ENOSPC on write_filemark AFTER frame 1 was ACKed MUST be fatal (Err),
        // never VolumeFull!
        let err_fm = run_writer_against_frames(
            msgs.clone(),
            FaultySinkDevice {
                label: "mock-faulty-sink".to_owned(),
                fail_write_at: None,
                fail_filemark_enospc: true,
                fail_sync_enospc: false,
                writes: 0,
                synced: Arc::new(AtomicBool::new(false)),
            },
        );
        assert!(
            err_fm.is_err(),
            "filemark ENOSPC after ACK must be fatal, got {err_fm:?}"
        );

        // B2 case 2: ENOSPC on write_record #2 with clean sync_pending -> VolumeFull!
        let synced_ok = Arc::new(AtomicBool::new(false));
        let ok_full = run_writer_against_frames(
            msgs.clone(),
            FaultySinkDevice {
                label: "mock-faulty-sink".to_owned(),
                fail_write_at: Some(2),
                fail_filemark_enospc: false,
                fail_sync_enospc: false,
                writes: 0,
                synced: Arc::clone(&synced_ok),
            },
        )
        .unwrap();
        assert_eq!(ok_full.status, WriteStatus::VolumeFull);
        assert_eq!(ok_full.frames, 1);
        assert!(synced_ok.load(Ordering::SeqCst));

        // B2 case 3: ENOSPC on write_record #2 where sync_pending fails -> fatal Err!
        let err_sync = run_writer_against_frames(
            msgs,
            FaultySinkDevice {
                label: "mock-faulty-sink".to_owned(),
                fail_write_at: Some(2),
                fail_filemark_enospc: false,
                fail_sync_enospc: true,
                writes: 0,
                synced: Arc::new(AtomicBool::new(false)),
            },
        );
        assert!(
            err_sync.is_err(),
            "sync_pending ENOSPC after ACKed frames must be fatal, got {err_sync:?}"
        );
    }

    /// Stateful tape simulator modelling files (each a list of records) and a `(fileno, blkno)` head.
    #[derive(Debug)]
    struct VirtualTape {
        label: String,
        files: Vec<Vec<Vec<u8>>>,
        fileno: i32,
        blkno: i32,
        override_unknown_pos: bool,
    }

    impl VirtualTape {
        fn new(files: Vec<Vec<Vec<u8>>>, fileno: i32, blkno: i32) -> Self {
            Self {
                label: "virtual-tape".to_owned(),
                files,
                fileno,
                blkno,
                override_unknown_pos: false,
            }
        }

        fn is_eod(&self) -> bool {
            self.fileno >= i32::try_from(self.files.len()).expect("fits")
        }
    }

    impl MediaDevice for VirtualTape {
        fn device_label(&self) -> &str {
            &self.label
        }

        fn read_record(&mut self) -> Result<RecordEvent, MediaError> {
            if self.is_eod() {
                return Ok(RecordEvent::End);
            }
            let fidx = usize::try_from(self.fileno).expect("non-negative");
            let bidx = usize::try_from(self.blkno).expect("non-negative");
            if bidx < self.files[fidx].len() {
                let data = self.files[fidx][bidx].clone();
                self.blkno += 1;
                Ok(RecordEvent::Record {
                    data,
                    file_num: u64::try_from(fidx).unwrap(),
                    source_name: "virtual-tape".to_owned(),
                })
            } else {
                let fnum = u64::try_from(fidx).unwrap();
                self.fileno += 1;
                self.blkno = 0;
                Ok(RecordEvent::Filemark {
                    file_num: fnum,
                    source_name: "virtual-tape".to_owned(),
                })
            }
        }

        fn write_record(&mut self, _data: &[u8]) -> Result<(), MediaError> {
            Ok(())
        }
        fn write_filemark(&mut self, _count: i32) -> Result<(), MediaError> {
            Ok(())
        }

        fn rewind(&mut self) -> Result<(), MediaError> {
            self.fileno = 0;
            self.blkno = 0;
            Ok(())
        }

        fn space_to_eod(&mut self) -> Result<(), MediaError> {
            self.fileno = i32::try_from(self.files.len()).expect("fits");
            self.blkno = 0;
            Ok(())
        }

        fn space_fwd_filemarks(&mut self, count: i32) -> Result<(), MediaError> {
            let max_f = i32::try_from(self.files.len()).expect("fits");
            self.fileno = (self.fileno + count).min(max_f);
            self.blkno = 0;
            Ok(())
        }

        fn space_back_filemarks(&mut self, count: i32) -> Result<(), MediaError> {
            self.fileno -= count;
            if self.fileno < 0 {
                self.fileno = 0;
                self.blkno = 0;
            } else {
                let fidx = usize::try_from(self.fileno).expect("non-negative");
                self.blkno = i32::try_from(self.files[fidx].len()).expect("fits");
            }
            Ok(())
        }

        fn space_fwd_records(&mut self, count: i32) -> Result<(), MediaError> {
            self.blkno += count;
            Ok(())
        }

        fn space_back_records(&mut self, count: i32) -> Result<(), MediaError> {
            self.blkno = (self.blkno - count).max(0);
            Ok(())
        }

        fn set_variable_block_mode(&mut self) -> Result<(), MediaError> {
            Ok(())
        }

        fn status(&self) -> Result<TapeStatus, MediaError> {
            if self.override_unknown_pos {
                return Ok(TapeStatus {
                    gstat: GMT_ONLINE,
                    fileno: -1,
                    blkno: -1,
                    ..TapeStatus::default()
                });
            }
            let mut gstat = GMT_ONLINE;
            if self.fileno == 0 && self.blkno == 0 {
                gstat |= GMT_BOT;
            }
            if self.is_eod() {
                gstat |= GMT_EOD;
            }
            Ok(TapeStatus {
                gstat,
                fileno: self.fileno,
                blkno: self.blkno,
                ..TapeStatus::default()
            })
        }
    }

    #[test]
    fn verify_tape_resume_position_covers_bot_mid_tape_catalog_slices_and_guards() {
        let uid = [0x91u8; 32];
        let other_uid = [0x92u8; 32];

        let (cat_rec, cat_hdr, _) = make_frame(
            uid,
            ChannelType::Catalog,
            0,
            1,
            FLAG_END,
            b"/neotape-plan/1\0\n",
            [0u8; 128],
        );
        let (slice1_rec, slice1_hdr, _) = make_frame(
            uid,
            ChannelType::Content,
            1,
            2,
            FLAG_END,
            b"slice-1-bytes",
            [0u8; 128],
        );
        let (_slice2_rec, slice2_hdr, _) = make_frame(
            uid,
            ChannelType::Content,
            2,
            3,
            FLAG_END,
            b"slice-2-bytes",
            [0u8; 128],
        );
        let (s1_no_end, _, _) = make_frame(
            uid,
            ChannelType::Content,
            1,
            2,
            0,
            &vec![0xAAu8; 4096 - 512],
            [0u8; 128],
        );
        let sb_other = ArchiveEndSideband {
            total_slices: 0,
            total_content_bytes: 0,
            archive_digest: [0u8; 32],
        }
        .encode();
        let (other_end, _, _) = make_frame(
            other_uid,
            ChannelType::ArchiveEnd,
            0,
            1,
            FLAG_END | FLAG_SIDEBAND,
            &[],
            sb_other,
        );

        // 1. BOT blank tape -> accepted for global_seq=1.
        let mut blank_bot = VirtualTape::new(vec![], 0, 0);
        verify_tape_resume_position(&mut blank_bot, &cat_hdr).unwrap();
        assert_eq!((blank_bot.fileno, blank_bot.blkno), (0, 0));

        // 2. BOT non-blank tape -> rejected for global_seq=1.
        let mut occupied_bot = VirtualTape::new(vec![vec![other_end.clone()]], 0, 0);
        assert!(verify_tape_resume_position(&mut occupied_bot, &cat_hdr).is_err());

        // 3. M10: Mid-tape [A][B] positioned at file 1 (not EOD!) -> MUST reject starting
        //    new archive at file 1 because file 1 already contains data!
        let mut mid_occupied =
            VirtualTape::new(vec![vec![other_end.clone()], vec![cat_rec.clone()]], 1, 0);
        assert!(verify_tape_resume_position(&mut mid_occupied, &cat_hdr).is_err());
        assert_eq!((mid_occupied.fileno, mid_occupied.blkno), (1, 0));

        // 4. Mid-tape [A]<EOD> positioned at file 1 (EOD) -> accepted for new archive!
        let mut mid_eod = VirtualTape::new(vec![vec![other_end]], 1, 0);
        verify_tape_resume_position(&mut mid_eod, &cat_hdr).unwrap();
        assert_eq!((mid_eod.fileno, mid_eod.blkno), (1, 0));

        // 5. Resume after leading ch_catalog (file 0) -> positioned at file 1 (EOD) -> accepted for slice 1 (global_seq=2)!
        let mut after_cat = VirtualTape::new(vec![vec![cat_rec.clone()]], 1, 0);
        verify_tape_resume_position(&mut after_cat, &slice1_hdr).unwrap();
        assert_eq!((after_cat.fileno, after_cat.blkno), (1, 0));

        // 6. Resume after slice 1 (file 1) -> positioned at file 2 (EOD) -> accepted for slice 2 (global_seq=3)!
        let mut after_s1 = VirtualTape::new(vec![vec![cat_rec.clone()], vec![slice1_rec]], 2, 0);
        verify_tape_resume_position(&mut after_s1, &slice2_hdr).unwrap();
        assert_eq!((after_s1.fileno, after_s1.blkno), (2, 0));

        // 7. Preceding stream missing END flag -> rejected!
        let mut incomplete = VirtualTape::new(vec![vec![cat_rec], vec![s1_no_end]], 2, 0);
        assert!(verify_tape_resume_position(&mut incomplete, &slice2_hdr).is_err());

        // 8. Non-zero blkno or unknown fileno (< 0) -> rejected!
        let mut mid_block = VirtualTape::new(vec![], 0, 3);
        assert!(verify_tape_resume_position(&mut mid_block, &cat_hdr).is_err());
        let mut unknown = VirtualTape::new(vec![], 0, 0);
        unknown.override_unknown_pos = true;
        assert!(verify_tape_resume_position(&mut unknown, &cat_hdr).is_err());

        // 9. Blank cartridge at BOT: rejected for volume 1 (previous slices must precede),
        //    accepted for continuation volume >= 2!
        let mut cont_blank = VirtualTape::new(vec![], 0, 0);
        assert!(verify_tape_resume_position(&mut cont_blank, &slice2_hdr).is_err());
        let mut slice2_vol2 = slice2_hdr;
        slice2_vol2.volume_seq_num = 2;
        verify_tape_resume_position(&mut cont_blank, &slice2_vol2).unwrap();
        assert_eq!((cont_blank.fileno, cont_blank.blkno), (0, 0));
    }

    #[test]
    fn misbehaving_peer_closing_read_half_only_does_not_hang_writer() {
        use std::io::Write;

        for trailing_partial in [false, true] {
            let dir = TempDir::new().unwrap();
            let sock = dir.path().join("half-close-hang.sock");
            let listener = SocketListener::bind(&EndpointAddress::Unix(sock.clone())).unwrap();
            let (f1, _, _) = make_frame(
                [0xABu8; 32],
                ChannelType::Content,
                1,
                1,
                FLAG_END,
                b"one-frame",
                [0u8; 128],
            );
            let done = Arc::new(AtomicBool::new(false));
            let done_srv = Arc::clone(&done);
            let server = thread::spawn(move || {
                let mut client = listener.accept().unwrap();
                let req = client.read_message().unwrap().unwrap();
                assert_eq!(req.msg_type, MessageType::NextFrame);
                client.write_message(&Message::frame_record(f1)).unwrap();
                // Close ONLY the server's read half so writer's AckFrame hits EPIPE while the
                // server intentionally keeps its write half open (m1) and optionally sends a
                // valid-type partial 3-byte header and stalls (Nit 2).
                client.shutdown_read().unwrap();
                if trailing_partial {
                    let _ = client.write_all(&[MessageType::FrameRecord as u8, 0x00, 0x10]);
                }
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while !done_srv.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
                    thread::sleep(std::time::Duration::from_millis(20));
                }
            });

            let stream = SocketStream::connect(&EndpointAddress::Unix(sock)).unwrap();
            let sink =
                RecordSink::new(Box::new(neotape_media::null::NullDevice::new()), false, None, 0)
                    .unwrap();
            let start = std::time::Instant::now();
            let res = write_volume(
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
            );
            let elapsed = start.elapsed();
            done.store(true, Ordering::Relaxed);
            server.join().unwrap();

        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "trailing_partial={trailing_partial}: writer hung for {elapsed:?}"
        );
        assert!(matches!(res, Err(WriterError::Protocol(_))));
        }
    }

    #[derive(Debug)]
    struct StallingDevice {
        writes: usize,
    }

    impl MediaDevice for StallingDevice {
        fn device_label(&self) -> &'static str {
            "stalling-dev"
        }
        fn read_record(&mut self) -> Result<RecordEvent, MediaError> {
            Ok(RecordEvent::End)
        }
        fn write_record(&mut self, _data: &[u8]) -> Result<(), MediaError> {
            self.writes += 1;
            if self.writes.is_multiple_of(32) {
                thread::sleep(std::time::Duration::from_millis(25));
            }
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
                gstat: GMT_ONLINE | GMT_BOT | GMT_EOD,
                ..TapeStatus::default()
            })
        }
    }

    #[test]
    fn unix_socket_stalled_sink_does_not_deadlock_with_volume_server_m1() {
        use crate::frame_builder::{FrameBuilder, FrameBuilderConfig};
        use crate::volume_server::{VolumeServerOptions, run_volume_server};

        // Stream 128 x 256 KiB frames (32 MiB > Unix socket send/recv buffer) with periodic
        // sink stalls so both directions of the Unix socket experience heavy backpressure.
        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("m1-deadlock.sock");
        let uid = [0x91u8; 32];
        let opts = VolumeServerOptions {
            listen_address: EndpointAddress::Unix(sock.clone()),
            listen_display: format!("unix://{}", sock.display()),
            log_label: "m1-test-srv".to_owned(),
            archive_uid: uid,
            volume_block_size_kib: 256,
            replay_window: 256,
            queue_capacity: 16,
            first_global_seq: 1,
            initial_volume_seq_num: 1,
            frame_signer: None,
            on_ack: None,
            progress_counters: None,
            debug: false,
        };
        let srv = thread::spawn(move || {
            run_volume_server(opts, move |q| {
                let mut fb = FrameBuilder::new(FrameBuilderConfig {
                    payload_kind: PayloadKind::Raw,
                    volume_block_size_kib: 256,
                    archive_name: "m1-unix".to_owned(),
                    archive_uid: uid,
                    base_archive_uid: [0u8; 32],
                    created_utc: 1_718_400_000,
                    signed: false,
                    first_global_seq: 1,
                    initial_content_bytes: 0,
                    initial_archive_digest: [0u8; 32],
                })
                .map_err(|e| e.to_string())?;
                fb.begin_content_slice(1).map_err(|e| e.to_string())?;
                let payload = vec![0x5Au8; 256 * 1024 - 512];
                for _ in 0..128 {
                    for f in fb.feed(&payload).map_err(|e| e.to_string())? {
                        q.send_frame(f)?;
                    }
                }
                q.send_frame(fb.finish_stream().map_err(|e| e.to_string())?)?;
                q.send_tape_eof()?;
                q.send_frame(fb.build_archive_end().map_err(|e| e.to_string())?)?;
                Ok(())
            })
        });
        let dl = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !sock.exists() {
            assert!(std::time::Instant::now() < dl);
            thread::sleep(std::time::Duration::from_millis(10));
        }

        let start = std::time::Instant::now();
        let stream = SocketStream::connect(&EndpointAddress::Unix(sock)).unwrap();
        let sink = RecordSink::new(Box::new(StallingDevice { writes: 0 }), false, None, 0).unwrap();
        let (_sink, result) = write_volume(
            stream,
            sink,
            WriteVolumeOptions {
                sig_policy: SignaturePolicy::IntegrityOnly,
                pinned_uid: None,
                buffer_capacity: 16 * 1024 * 1024,
                resume_mode: false,
                before_first_write: None,
                progress_mode: ProgressMode::Never,
                total_bytes: None,
                debug: false,
            },
        )
        .unwrap();
        assert_eq!(result.status, WriteStatus::Complete);
        assert_eq!(result.frames, 129);
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
        let summary = srv.join().unwrap().unwrap();
        assert_eq!(summary.committed_frames, 129);
    }

    #[test]
    fn writer_returns_error_when_peer_closes_read_half_before_final_ack_m3() {
        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("m3-final-ack.sock");
        let listener = SocketListener::bind(&EndpointAddress::Unix(sock.clone())).unwrap();
        let uid = [0xC3u8; 32];
        let (f1, _, lh1) = make_frame(
            uid,
            ChannelType::Content,
            1,
            1,
            FLAG_END,
            b"final-ack-test",
            [0u8; 128],
        );
        let sb = ArchiveEndSideband {
            total_slices: 1,
            total_content_bytes: 14,
            archive_digest: chain_archive_digest_step(&[0u8; 32], &lh1),
        }
        .encode();
        let (f2, _, _) = make_frame(
            uid,
            ChannelType::ArchiveEnd,
            0,
            2,
            FLAG_END | FLAG_SIDEBAND,
            &[],
            sb,
        );

        let done = Arc::new(AtomicBool::new(false));
        let done_srv = Arc::clone(&done);
        let srv = thread::spawn(move || {
            let mut client = listener.accept().unwrap();
            let req = client.read_message().unwrap().unwrap();
            assert_eq!(req.msg_type, MessageType::NextFrame);
            client.write_message(&Message::frame_record(f1)).unwrap();
            let ack1 = client.read_message().unwrap().unwrap();
            assert_eq!(ack1.msg_type, MessageType::AckFrame);
            // Minor 3: send tape_eof and wait briefly so all Running-phase credit/ACK traffic
            // finishes before closing the read half, isolating the post-Complete tx_err check.
            client.write_message(&Message::tape_eof()).unwrap();
            thread::sleep(std::time::Duration::from_millis(100));
            client.shutdown_read().unwrap();
            client.write_message(&Message::frame_record(f2)).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !done_srv.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
                thread::sleep(std::time::Duration::from_millis(20));
            }
        });

        let start = std::time::Instant::now();
        let stream = SocketStream::connect(&EndpointAddress::Unix(sock)).unwrap();
        let sink =
            RecordSink::new(Box::new(neotape_media::null::NullDevice::new()), false, None, 0)
                .unwrap();
        let res = write_volume(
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
        );
        let elapsed = start.elapsed();
        done.store(true, Ordering::Relaxed);
        srv.join().unwrap();

        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "writer hung waiting for half-closed peer after Complete: {elapsed:?}"
        );
        assert!(
            matches!(
                res,
                Err(WriterError::Protocol(ref msg))
                    if msg.contains("failed to send acknowledgement to source")
            ),
            "expected post-Complete final ACK delivery error, got {res:?}"
        );
    }
}
