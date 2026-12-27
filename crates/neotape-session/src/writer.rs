//! Volume writer client session (`neotape-write`): 104-byte challenge-response auth,
//! bounded credit-pipelined writer thread, EOT/capacity handling, and resume position guard.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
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
    PeriodicProgress, RateSampler, buffer_percent, humanize_bytes, write_diagnostic, write_progress,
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

struct SharedSession {
    state: Mutex<SessionState>,
    cv: Condvar,
    tx: Mutex<SocketStream>,
}

impl SharedSession {
    fn replenish_credits(&self) -> Result<(), WriterError> {
        let mut tx = self
            .tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let delta = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.reserve_credit_delta()
        };
        if delta > 0 {
            tx.write_message(&Message::next_frame(delta))
                .map_err(|e| WriterError::Protocol(e.to_string()))?;
        }
        Ok(())
    }
}

/// Options for [`write_volume`].
pub struct WriteVolumeOptions {
    pub sig_policy: SignaturePolicy,
    pub pinned_uid: Option<ArchiveUid>,
    pub buffer_capacity: usize,
    pub resume_mode: bool,
    pub before_first_write: Option<BeforeFirstWrite>,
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

    let at_eot = sink.write(bytes)?;
    let is_archive_end = header.channel_type == ChannelType::ArchiveEnd;
    let stop_after = at_eot || is_archive_end;

    {
        let mut tx = shared
            .tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        tx.write_message(&Message::ack_frame(header.global_frame_seq_num))
            .map_err(|e| WriterError::Protocol(e.to_string()))?;
        if delta > 0 {
            tx.write_message(&Message::next_frame(delta))
                .map_err(|e| WriterError::Protocol(e.to_string()))?;
        }
    }

    if is_archive_end {
        sink.filemark()?;
        return Ok(Some(SessionStatus::Complete));
    }
    if at_eot {
        return Ok(Some(SessionStatus::VolumeFull));
    }
    Ok(None)
}

fn output_thread_main(
    shared: &Arc<SharedSession>,
    mut sink: RecordSink,
    mut before_first_write: Option<BeforeFirstWrite>,
    buffer_capacity: usize,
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
            while !st.input_closed && st.queue.is_empty() {
                st = shared
                    .cv
                    .wait(st)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        Err(WriterError::Media(ref m)) if m.is_enospc() => {
            let ended = shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .last_was_archive_end;
            if ended {
                final_error = Some(res.unwrap_err());
            } else {
                final_status = SessionStatus::VolumeFull;
            }
        }
        Err(err) => final_error = Some(err),
    }

    {
        let mut st = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.stop_credits = true;
        st.status = final_status;
        st.error = final_error;
    }
    shared.cv.notify_all();

    let tx = shared
        .tx
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if final_status == SessionStatus::Failed {
        let _ = tx.shutdown_read();
    } else {
        let _ = tx.shutdown_write();
    }
    sink
}

fn discard_until_close(rx: &mut SocketStream) {
    let mut scratch = vec![0u8; 65536];
    loop {
        match rx.read(&mut scratch) {
            Ok(0) => return,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

fn start_writer_progress(shared: &Arc<SharedSession>, capacity: usize) -> PeriodicProgress {
    let progress_shared = Arc::clone(shared);
    let mut sampler = RateSampler::new();
    PeriodicProgress::start(move || {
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
        let fmt_or_dash = |n: u64| {
            if frames > 0 {
                n.to_string()
            } else {
                "-".to_owned()
            }
        };
        write_progress(&format!(
            "in @ {:>6}/s, out @ {:>6}/s, frames @ {:>6}/s, volume {:>6}, slice {:>6}, frame {:>10}, {:>6} total, buffer {:3}% full  ",
            humanize_bytes(rates.input_bps),
            humanize_bytes(rates.output_bps),
            rates.items_per_sec,
            fmt_or_dash(vol),
            fmt_or_dash(slice),
            fmt_or_dash(gseq),
            humanize_bytes(output),
            buffer_percent(queued, capacity)
        ));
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

fn receive_loop(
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
            if st.status != SessionStatus::Running {
                return Ok(());
            }
            return Err(err);
        }

        let msg = match rx_stream.read_message() {
            Ok(m) => m,
            Err(err) => {
                let st = shared
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if st.status != SessionStatus::Running {
                    return Ok(());
                }
                return Err(WriterError::Protocol(err.to_string()));
            }
        };
        {
            let st = shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.status != SessionStatus::Running {
                return Ok(());
            }
        }
        let Some(message) = msg else {
            return Err(WriterError::Protocol("unexpected disconnect".to_owned()));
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

    let shared = Arc::new(SharedSession {
        state: Mutex::new(SessionState::new()),
        cv: Condvar::new(),
        tx: Mutex::new(tx_stream),
    });

    let mut progress = start_writer_progress(&shared, opts.buffer_capacity);
    let out_shared = Arc::clone(&shared);
    let capacity = opts.buffer_capacity;
    let before_first = opts.before_first_write;
    let out_handle =
        thread::spawn(move || output_thread_main(&out_shared, sink, before_first, capacity));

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
    progress.stop();

    let (status, out_err, frames, final_global_seq) = {
        let mut st = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (st.status, st.error.take(), st.frames, st.last_global_seq)
    };
    if let Some(err) = out_err {
        return Err(err);
    }
    if let Some(err) = receive_error {
        return Err(err);
    }
    discard_until_close(&mut rx_stream);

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
