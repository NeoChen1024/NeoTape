//! Long-running multi-volume socket server (`neotape-archiver` and `neotape-raw-store`).
//!
//! Owns the 1-based `volume_seq_num`, credit-based pipelining, 104-byte `auth_response`
//! handshake, bounded replay retention buffer (`max_replay_window = 1024`), and ordered
//! `ack_frame` tracking across sequential short-lived `neotape-write` client connections.

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TryRecvError, bounded};
use neotape_core::format::{
    ArchiveUid, ChannelType, Hash, rebind_record_volume, validate_block_size_kib,
};
use neotape_core::protocol::{
    MAX_REPLAY_WINDOW, Message, MessageType, decode_ack_frame, decode_auth_challenge,
    decode_next_frame,
};
use neotape_core::signature::{SignifySecretKey, sign_auth_response, sign_frame_hash};
use neotape_media::socket::{
    EndpointAddress, SocketError, SocketListener, SocketStream, poll_two_readable,
};
use thiserror::Error;

use crate::frame_builder::BuiltFrame;
use crate::progress::{TransferCounters, write_diagnostic};

/// Errors returned by [`run_volume_server`].
#[derive(Debug, Error)]
pub enum VolumeServerError {
    #[error("{0}")]
    InvalidConfig(String),
    #[error("socket error: {0}")]
    Socket(#[from] SocketError),
    #[error("producer failed: {0}")]
    Producer(String),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

/// One stream item sent from the producer thread to the volume server.
#[derive(Debug)]
pub enum ProducerItem {
    Frame(BuiltFrame),
    /// Stream / slice boundary (causes Writer to write a tape filemark).
    TapeEof,
}

/// Optional callback invoked when a frame is acknowledged by a writer (`(frame_meta, volume_seq)`).
pub type AckCallback = Box<dyn FnMut(&RetainedFrameMeta, u64) -> Result<(), String> + Send>;

/// Compact metadata preserved in the retention window for ACK / resume / summary hooks.
#[derive(Debug, Clone, Copy)]
pub struct RetainedFrameMeta {
    pub global_frame_seq_num: u64,
    pub slice_seq_num: u64,
    pub channel_type: ChannelType,
    pub channel_frame_seq_num: u64,
    pub payload_size: u32,
    pub record_size: u32,
    pub content_bytes_before: u64,
    pub content_bytes_after: u64,
    pub archive_digest_before: Hash,
    pub archive_digest_after: Hash,
    pub total_slices: u64,
}

impl RetainedFrameMeta {
    fn from_built(frame: &BuiltFrame) -> Self {
        Self {
            global_frame_seq_num: frame.global_frame_seq_num,
            slice_seq_num: frame.slice_seq_num,
            channel_type: frame.channel_type,
            channel_frame_seq_num: frame.channel_frame_seq_num,
            payload_size: frame.payload_size,
            record_size: u32::try_from(frame.record.len()).expect("record <= 8 MiB fits in u32"),
            content_bytes_before: frame.content_bytes_before,
            content_bytes_after: frame.content_bytes_after,
            archive_digest_before: frame.archive_digest_before,
            archive_digest_after: frame.archive_digest_after,
            total_slices: frame.total_slices,
        }
    }
}

/// Configuration for [`run_volume_server`].
pub struct VolumeServerOptions {
    pub listen_address: EndpointAddress,
    pub listen_display: String,
    pub log_label: String,
    pub archive_uid: ArchiveUid,
    pub volume_block_size_kib: u16,
    pub replay_window: u64,
    pub queue_capacity: usize,
    pub first_global_seq: u64,
    pub initial_volume_seq_num: u64,
    pub frame_signer: Option<SignifySecretKey>,
    pub on_ack: Option<AckCallback>,
    pub progress_counters: Option<Arc<TransferCounters>>,
    pub debug: bool,
}

impl fmt::Debug for VolumeServerOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VolumeServerOptions")
            .field("listen_display", &self.listen_display)
            .field("volume_block_size_kib", &self.volume_block_size_kib)
            .field("replay_window", &self.replay_window)
            .field("signed", &self.frame_signer.is_some())
            .finish_non_exhaustive()
    }
}

/// Completion counters returned by [`run_volume_server`].
#[derive(Debug, Clone, Copy, Default)]
pub struct VolumeServerSummary {
    pub committed_volumes: u64,
    pub committed_frames: u64,
    pub frame_transmissions: u64,
    pub connections: u64,
    pub uncommitted_disconnects: u64,
}

/// Producer handle used to push frames and `TapeEof` markers into the server queue.
#[derive(Debug)]
pub struct VolumeQueueSender {
    tx: Sender<ProducerItem>,
    wake_tx: UnixStream,
}

impl VolumeQueueSender {
    fn notify(&self) {
        let mut s = &self.wake_tx;
        let _ = s.write(&[1u8]);
    }

    /// Push one [`ProducerItem`], returning `Err` if the server has shut down.
    pub fn send(&self, item: ProducerItem) -> Result<(), String> {
        self.tx
            .send(item)
            .map_err(|_| "frame consumer disconnected".to_owned())?;
        self.notify();
        Ok(())
    }

    /// Push a [`BuiltFrame`].
    pub fn send_frame(&self, frame: BuiltFrame) -> Result<(), String> {
        self.send(ProducerItem::Frame(frame))
    }

    /// Push a stream boundary (`tape_eof`).
    pub fn send_tape_eof(&self) -> Result<(), String> {
        self.send(ProducerItem::TapeEof)
    }
}

impl Drop for VolumeQueueSender {
    fn drop(&mut self) {
        self.notify();
    }
}

struct VolumeQueueReceiver {
    rx: Receiver<ProducerItem>,
    wake_rx: UnixStream,
    wake_eof: bool,
}

impl VolumeQueueReceiver {
    fn drain_wake(&mut self) {
        if self.wake_eof {
            return;
        }
        let mut scratch = [0u8; 64];
        loop {
            match self.wake_rx.read(&mut scratch) {
                Ok(0) => {
                    self.wake_eof = true;
                    break;
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    self.wake_eof = true;
                    break;
                }
            }
        }
    }

    /// Block until the producer thread drops its final completion wake descriptor so any
    /// `producer_error` recorded after `queue_tx` dropped is guaranteed visible.
    fn wait_wake_eof(&mut self) {
        if self.wake_eof {
            return;
        }
        let fd = self.wake_rx.as_raw_fd();
        while !self.wake_eof {
            self.drain_wake();
            if self.wake_eof {
                break;
            }
            if poll_two_readable(fd, fd).is_err() {
                self.wake_eof = true;
                break;
            }
        }
    }

    /// Wait until either the client socket becomes readable (`Ok(false)`) or the producer
    /// queue has an item / closed (`Ok(true)`).
    fn wait_ready(&mut self, client_fd: std::os::fd::RawFd) -> io::Result<bool> {
        loop {
            self.drain_wake();
            if !self.rx.is_empty() || self.wake_eof {
                return Ok(true);
            }
            // Also detect closed channel without blocking.
            let (client_ready, wake_ready) = poll_two_readable(client_fd, self.wake_rx.as_raw_fd())?;
            if client_ready {
                return Ok(false);
            }
            if wake_ready {
                return Ok(true);
            }
        }
    }

    fn try_pop(&self) -> Result<ProducerItem, TryRecvError> {
        self.rx.try_recv()
    }
}

fn make_queue(capacity: usize) -> io::Result<(VolumeQueueSender, UnixStream, VolumeQueueReceiver)> {
    let (tx, rx) = bounded(capacity.max(1));
    let (wake_tx, wake_rx) = UnixStream::pair()?;
    wake_tx.set_nonblocking(true)?;
    wake_rx.set_nonblocking(true)?;
    let completion_wake_tx = wake_tx.try_clone()?;
    Ok((
        VolumeQueueSender { tx, wake_tx },
        completion_wake_tx,
        VolumeQueueReceiver {
            rx,
            wake_rx,
            wake_eof: false,
        },
    ))
}

struct RetainedFrame {
    meta: RetainedFrameMeta,
    record: Vec<u8>,
    logical_frame_hash: Hash,
    trailing_tape_eof: bool,
}

struct RetentionBuffer {
    limit: usize,
    frames: VecDeque<RetainedFrame>,
}

impl RetentionBuffer {
    fn new(limit: u64) -> Self {
        let cap = usize::try_from(limit).expect("replay window <= 1024 fits in usize");
        Self {
            limit: cap,
            frames: VecDeque::with_capacity(cap),
        }
    }

    fn add(&mut self, frame: BuiltFrame) {
        if self.frames.len() >= self.limit {
            self.frames.pop_front();
        }
        self.frames.push_back(RetainedFrame {
            meta: RetainedFrameMeta::from_built(&frame),
            record: frame.record,
            logical_frame_hash: frame.logical_frame_hash,
            trailing_tape_eof: false,
        });
    }

    fn find(&self, global_seq: u64) -> Option<&RetainedFrame> {
        self.frames
            .iter()
            .find(|f| f.meta.global_frame_seq_num == global_seq)
    }

    fn mark_trailing_tape_eof(&mut self, global_seq: u64) {
        if let Some(f) = self
            .frames
            .iter_mut()
            .rev()
            .find(|f| f.meta.global_frame_seq_num == global_seq)
        {
            f.trailing_tape_eof = true;
        }
    }

    fn ack(&mut self, global_seq: u64) -> Option<RetainedFrameMeta> {
        let mut acked = None;
        while self
            .frames
            .front()
            .is_some_and(|f| f.meta.global_frame_seq_num <= global_seq)
        {
            let popped = self.frames.pop_front().expect("front exists");
            if popped.meta.global_frame_seq_num == global_seq {
                acked = Some(popped.meta);
            }
        }
        acked
    }
}

struct ServeState {
    next_volume_seq_num: u64,
    first_global_seq: u64,
    last_acked_global_frame: Option<u64>,
    archive_complete: bool,
}

impl ServeState {
    fn next_unacked_global_frame(&self) -> u64 {
        self.last_acked_global_frame
            .map_or(self.first_global_seq, |last| last + 1)
    }
}

struct ClientServeResult {
    archive_complete: bool,
    volume_committed: bool,
    frame_transmissions: u64,
    disconnect_reason: String,
    fatal_error: Option<String>,
}

struct ClientSession<'a> {
    client: &'a mut SocketStream,
    opts: &'a mut VolumeServerOptions,
    state: &'a mut ServeState,
    retention: &'a mut RetentionBuffer,
    queue: &'a mut VolumeQueueReceiver,
    producer_error: &'a Arc<Mutex<Option<String>>>,
    volume_committed: bool,
    frames_served: u64,
    next_send_seq: u64,
    peer_credits: u64,
    archive_end_seq: Option<u64>,
    pending_replay_tape_eof: bool,
    fatal_error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestOutcome {
    Continue,
    Completed,
    Disconnect,
}

impl ClientSession<'_> {
    fn outstanding(&self) -> u64 {
        self.next_send_seq
            .saturating_sub(self.state.next_unacked_global_frame())
    }

    fn handle_auth_challenge(&mut self, payload: &[u8]) -> bool {
        let Ok(nonce) = decode_auth_challenge(payload) else {
            let _ = self
                .client
                .send_error("auth_challenge payload must be 32 bytes");
            return false;
        };
        let Some(ref signer) = self.opts.frame_signer else {
            let _ = self
                .client
                .send_error("auth challenge requires configured frame signer");
            return false;
        };
        match sign_auth_response(signer, &nonce, &self.opts.archive_uid) {
            Ok(resp) => self.client.write_message(&Message::auth_response(&resp)).is_ok(),
            Err(e) => {
                let _ = self.client.send_error(format!("auth signing failed: {e}"));
                false
            }
        }
    }

    fn log_writer_error(&self, payload: &[u8]) {
        let text = String::from_utf8_lossy(payload);
        let msg = if text.is_empty() {
            "writer reported error"
        } else {
            text.as_ref()
        };
        write_diagnostic(&format!(
            "{}: writer reported error: {msg}",
            self.opts.log_label
        ));
    }

    fn process_ack(&mut self, payload: &[u8]) -> RequestOutcome {
        let Ok(gseq) = decode_ack_frame(payload) else {
            self.send_error_and_drain("ack_frame payload must be 8 bytes", false);
            return RequestOutcome::Disconnect;
        };
        let expected = self.state.next_unacked_global_frame();
        if gseq != expected || gseq >= self.next_send_seq {
            self.send_error_and_drain(
                &format!("ack {gseq} out of order; expected {expected}"),
                false,
            );
            return RequestOutcome::Disconnect;
        }
        if !self.volume_committed {
            self.volume_committed = true;
            if self.opts.debug {
                write_diagnostic(&format!(
                    "{}: volume {} committed",
                    self.opts.log_label, self.state.next_volume_seq_num
                ));
            }
        }
        self.state.last_acked_global_frame = Some(gseq);
        if self.opts.debug {
            write_diagnostic(&format!(
                "{}: ack frame global_seq={gseq}",
                self.opts.log_label
            ));
        }
        if let Some(meta) = self.retention.ack(gseq)
            && let Some(ref mut cb) = self.opts.on_ack
            && let Err(err) = cb(&meta, self.state.next_volume_seq_num)
        {
            self.send_error_and_drain(&err, false);
            self.fatal_error = Some(err);
            return RequestOutcome::Disconnect;
        }
        if self.archive_end_seq.is_some_and(|end| gseq >= end) {
            return RequestOutcome::Completed;
        }
        RequestOutcome::Continue
    }

    /// Send a fatal `error` message, half-close writes (`FIN`), and boundedly drain incoming
    /// client traffic (optionally accepting in-flight `ack_frame` messages per spec 07 step 8)
    /// until EOF so unread ACKs never trigger a TCP RST that discards the queued `error` frame.
    fn send_error_and_drain(&mut self, reason: &str, accept_acks: bool) {
        const DRAIN_DEADLINE: Duration = Duration::from_secs(5);
        let _ = self.client.send_error(reason);
        let _ = self.client.shutdown_write();

        let deadline = Instant::now() + DRAIN_DEADLINE;
        let mut on_ack_failed = false;
        while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
            let poll_ms = i32::try_from(rem.as_millis()).unwrap_or(200).min(200);
            match self.client.poll_readable_ms(poll_ms) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => break,
            }
            let _ = self
                .client
                .set_read_timeout(Some(rem.max(Duration::from_millis(1))));
            match self.client.read_message() {
                Ok(Some(req)) => match req.msg_type {
                    MessageType::AckFrame if accept_acks => {
                        let expected = self.state.next_unacked_global_frame();
                        if let Ok(gseq) = decode_ack_frame(&req.payload)
                            && gseq == expected
                            && gseq < self.next_send_seq
                        {
                            self.volume_committed = true;
                            self.state.last_acked_global_frame = Some(gseq);
                            if let Some(meta) = self.retention.ack(gseq)
                                && !on_ack_failed
                                && let Some(ref mut cb) = self.opts.on_ack
                                && let Err(err) = cb(&meta, self.state.next_volume_seq_num)
                            {
                                on_ack_failed = true;
                                write_diagnostic(&format!(
                                    "{}: warning: ack callback failed during shutdown drain: {err}",
                                    self.opts.log_label
                                ));
                            }
                        }
                    }
                    MessageType::Error => {
                        self.log_writer_error(&req.payload);
                    }
                    _ => {}
                },
                Ok(None) | Err(_) => break,
            }
        }
        let _ = self.client.set_read_timeout(None);
    }

    fn handle_request(&mut self, req: &Message) -> RequestOutcome {
        if req.msg_type == MessageType::Error {
            self.log_writer_error(&req.payload);
            return RequestOutcome::Disconnect;
        }
        if self.archive_end_seq.is_some()
            && !matches!(req.msg_type, MessageType::AckFrame | MessageType::NextFrame)
        {
            self.send_error_and_drain("unexpected request after archive end", false);
            return RequestOutcome::Disconnect;
        }
        match req.msg_type {
            MessageType::NextFrame => {
                let Ok(credit) = decode_next_frame(&req.payload) else {
                    self.send_error_and_drain(
                        "next_frame payload must be 4-byte non-zero credit",
                        false,
                    );
                    return RequestOutcome::Disconnect;
                };
                if self.archive_end_seq.is_some() {
                    return RequestOutcome::Continue;
                }
                let Some(next) = self.peer_credits.checked_add(u64::from(credit)) else {
                    self.send_error_and_drain("next_frame credit overflow", false);
                    return RequestOutcome::Disconnect;
                };
                self.peer_credits = next;
                RequestOutcome::Continue
            }
            MessageType::AckFrame => self.process_ack(&req.payload),
            MessageType::AuthChallenge => {
                self.send_error_and_drain("auth_challenge must be the first request", false);
                RequestOutcome::Disconnect
            }
            MessageType::TapeEof
            | MessageType::AuthResponse
            | MessageType::FrameRecord
            | MessageType::SelectSlices
            | MessageType::Error => {
                self.send_error_and_drain("unexpected request type", false);
                RequestOutcome::Disconnect
            }
        }
    }

    /// Drain any `ack_frame` (and diagnostic `error`) messages already queued in the kernel
    /// receive buffer after a send error.
    fn drain_received_acks(&mut self) -> bool {
        while self.client.is_readable().unwrap_or(false) {
            let Ok(Some(req)) = self.client.read_message() else {
                return false;
            };
            if req.msg_type == MessageType::Error {
                self.log_writer_error(&req.payload);
                return false;
            }
            if req.msg_type != MessageType::AckFrame {
                continue;
            }
            match self.process_ack(&req.payload) {
                RequestOutcome::Completed => return true,
                RequestOutcome::Disconnect => return false,
                RequestOutcome::Continue => {}
            }
        }
        false
    }

    fn send_rebound_frame(
        &mut self,
        mut record: Vec<u8>,
        logical_hash: Hash,
        meta: RetainedFrameMeta,
    ) -> Result<(), String> {
        let gseq = meta.global_frame_seq_num;
        let vol = self.state.next_volume_seq_num;
        let res = if let Some(ref signer) = self.opts.frame_signer {
            rebind_record_volume(
                &mut record,
                vol,
                &logical_hash,
                Some(|fh: &[u8; 32]| sign_frame_hash(signer, fh)),
            )
        } else {
            rebind_record_volume::<fn(&[u8; 32]) -> [u8; 72]>(&mut record, vol, &logical_hash, None)
        };
        res.map_err(|e| format!("rebind frame {gseq}: {e}"))?;
        if self.opts.debug {
            write_diagnostic(&format!(
                "{}: sending frame global_seq={gseq} volume={vol}",
                self.opts.log_label
            ));
        }
        let rec_len = u64::try_from(record.len()).expect("usize fits in u64");
        self.client
            .write_message(&Message::frame_record(record))
            .map_err(|e| e.to_string())?;
        if let Some(ref counters) = self.opts.progress_counters {
            counters.output_bytes.fetch_add(rec_len, Ordering::Relaxed);
            counters.items.fetch_add(1, Ordering::Relaxed);
            counters.volume.store(vol, Ordering::Relaxed);
            counters.slice.store(meta.slice_seq_num, Ordering::Relaxed);
            counters.frame.store(gseq, Ordering::Relaxed);
            if meta.channel_type == ChannelType::Content {
                counters
                    .payload_bytes
                    .store(meta.content_bytes_after, Ordering::Relaxed);
            }
        }
        self.frames_served += 1;
        self.next_send_seq += 1;
        Ok(())
    }

    fn finish(&self, complete: bool, reason: String) -> ClientServeResult {
        ClientServeResult {
            archive_complete: complete,
            volume_committed: self.volume_committed,
            frame_transmissions: self.frames_served,
            disconnect_reason: reason,
            fatal_error: self.fatal_error.clone(),
        }
    }

    fn read_client_message(&mut self) -> Result<Option<Message>, neotape_core::protocol::ProtocolError> {
        const MID_MSG_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
        self.client
            .read_message_with_active_timeout(MID_MSG_IDLE_TIMEOUT, || false)
    }

    fn read_and_handle_one(&mut self) -> Result<RequestOutcome, ClientServeResult> {
        match self.read_client_message() {
            Ok(None) => Err(self.finish(false, String::new())),
            Err(e) => {
                let done = self.drain_received_acks();
                Err(self.finish(done, e.to_string()))
            }
            Ok(Some(req)) => Ok(self.handle_request(&req)),
        }
    }

    fn send_next_outbound(&mut self) -> Result<(), ClientServeResult> {
        if self.pending_replay_tape_eof {
            self.pending_replay_tape_eof = false;
            self.peer_credits -= 1;
            if let Err(e) = self.client.write_message(&Message::tape_eof()) {
                let done = self.drain_received_acks();
                return Err(self.finish(done, e.to_string()));
            }
            return Ok(());
        }

        if let Some(retained) = self.retention.find(self.next_send_seq) {
            let record = retained.record.clone();
            let logical_hash = retained.logical_frame_hash;
            let meta = retained.meta;
            let is_end = meta.channel_type == ChannelType::ArchiveEnd;
            let trailing_eof = retained.trailing_tape_eof;
            if is_end {
                self.archive_end_seq = Some(meta.global_frame_seq_num);
                self.peer_credits = 0;
            } else {
                self.peer_credits -= 1;
                if trailing_eof {
                    self.pending_replay_tape_eof = true;
                }
            }
            if let Err(e) = self.send_rebound_frame(record, logical_hash, meta) {
                let done = self.drain_received_acks();
                return Err(self.finish(done, e));
            }
            return Ok(());
        }

        let item = match self.queue.try_pop() {
            Ok(it) => Some(it),
            Err(TryRecvError::Disconnected) => None,
            Err(TryRecvError::Empty) => match self.queue.wait_ready(self.client.raw_fd()) {
                Ok(false) => return Ok(()),
                Ok(true) => match self.queue.try_pop() {
                    Ok(it) => Some(it),
                    Err(TryRecvError::Empty) => return Ok(()),
                    Err(TryRecvError::Disconnected) => None,
                },
                Err(e) => return Err(self.finish(false, e.to_string())),
            },
        };

        let Some(item) = item else {
            self.queue.wait_wake_eof();
            let reason = self
                .producer_error
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "frame queue closed before archive_end".to_owned());
            self.send_error_and_drain(&reason, true);
            self.fatal_error = Some(reason.clone());
            return Err(self.finish(false, reason));
        };

        match item {
            ProducerItem::TapeEof => {
                if self.next_send_seq > self.state.first_global_seq {
                    self.retention
                        .mark_trailing_tape_eof(self.next_send_seq - 1);
                }
                self.peer_credits -= 1;
                if let Err(e) = self.client.write_message(&Message::tape_eof()) {
                    let done = self.drain_received_acks();
                    return Err(self.finish(done, e.to_string()));
                }
            }
            ProducerItem::Frame(frame) => {
                let gseq = frame.global_frame_seq_num;
                if gseq != self.next_send_seq {
                    self.send_error_and_drain("requested frame sequence mismatch", false);
                    return Err(self.finish(false, "frame sequence mismatch".to_owned()));
                }
                let is_end = frame.channel_type == ChannelType::ArchiveEnd;
                if is_end {
                    self.archive_end_seq = Some(gseq);
                    self.peer_credits = 0;
                } else {
                    self.peer_credits -= 1;
                }
                let record = frame.record.clone();
                let logical_hash = frame.logical_frame_hash;
                let meta = RetainedFrameMeta::from_built(&frame);
                self.retention.add(frame);
                if let Err(e) = self.send_rebound_frame(record, logical_hash, meta) {
                    let done = self.drain_received_acks();
                    return Err(self.finish(done, e));
                }
            }
        }
        Ok(())
    }

    fn run(mut self) -> ClientServeResult {
        // Bound mid-message stalls from stray peers without timing out legitimate waits before
        // byte 0 (such as tape rewind / --append positioning).
        let _ = self.client.set_read_timeout(Some(Duration::from_secs(5)));
        match self.read_client_message() {
            Ok(None) => return self.finish(false, String::new()),
            Err(e) => return self.finish(false, e.to_string()),
            Ok(Some(first)) => {
                if first.msg_type == MessageType::AuthChallenge {
                    if !self.handle_auth_challenge(&first.payload) {
                        return self.finish(false, "auth_challenge failed".to_owned());
                    }
                } else {
                    match self.handle_request(&first) {
                        RequestOutcome::Continue => {}
                        RequestOutcome::Completed => return self.finish(true, String::new()),
                        RequestOutcome::Disconnect => return self.finish(false, String::new()),
                    }
                }
            }
        }

        loop {
            while self.client.is_readable().unwrap_or(false) {
                match self.read_and_handle_one() {
                    Ok(RequestOutcome::Continue) => {}
                    Ok(RequestOutcome::Completed) => return self.finish(true, String::new()),
                    Ok(RequestOutcome::Disconnect) => return self.finish(false, String::new()),
                    Err(res) => return res,
                }
            }

            if self.archive_end_seq.is_some()
                || self.peer_credits == 0
                || self.outstanding() >= self.opts.replay_window
            {
                match self.read_and_handle_one() {
                    Ok(RequestOutcome::Continue) => continue,
                    Ok(RequestOutcome::Completed) => return self.finish(true, String::new()),
                    Ok(RequestOutcome::Disconnect) => return self.finish(false, String::new()),
                    Err(res) => return res,
                }
            }

            if let Err(res) = self.send_next_outbound() {
                return res;
            }
        }
    }
}

fn record_client_outcome(
    log_label: &str,
    state: &mut ServeState,
    summary: &mut VolumeServerSummary,
    result: &ClientServeResult,
    committed_before: u64,
    committed_after: u64,
) {
    if result.archive_complete {
        if result.volume_committed {
            summary.committed_volumes += 1;
        }
        state.archive_complete = true;
    } else if result.volume_committed {
        summary.committed_volumes += 1;
        write_diagnostic(&format!(
            "{log_label}: volume committed: volume={} frames={} committed_through_global_seq={} next_volume={}",
            state.next_volume_seq_num,
            committed_after.saturating_sub(committed_before),
            state.last_acked_global_frame.unwrap_or(0),
            state.next_volume_seq_num + 1
        ));
        state.next_volume_seq_num += 1;
    } else {
        summary.uncommitted_disconnects += 1;
        let suffix = if result.disconnect_reason.is_empty() {
            String::new()
        } else {
            format!(" ({})", result.disconnect_reason)
        };
        write_diagnostic(&format!(
            "{log_label}: warning: client disconnected before commit{suffix}; retrying volume={}",
            state.next_volume_seq_num
        ));
    }
}

fn accept_next_client_or_fail(
    listener: &SocketListener,
    queue_rx: &mut VolumeQueueReceiver,
    producer_error: &Mutex<Option<String>>,
) -> Result<SocketStream, VolumeServerError> {
    loop {
        if let Ok(guard) = producer_error.lock()
            && let Some(ref err) = *guard
        {
            return Err(VolumeServerError::Producer(err.clone()));
        }
        if queue_rx.wake_eof {
            // Producer thread has exited and committed any error before closing the final
            // wake fd; block directly on accept instead of busy-polling a permanent POLLHUP.
            return Ok(listener.accept()?);
        }
        let (listener_ready, wake_ready) =
            poll_two_readable(listener.raw_fd(), queue_rx.wake_rx.as_raw_fd())?;
        if wake_ready {
            queue_rx.drain_wake();
            if let Ok(guard) = producer_error.lock()
                && let Some(ref err) = *guard
            {
                return Err(VolumeServerError::Producer(err.clone()));
            }
            if !listener_ready {
                continue;
            }
        }
        if listener_ready {
            return Ok(listener.accept()?);
        }
    }
}

fn spawn_producer_thread<F>(
    queue_tx: VolumeQueueSender,
    mut completion_wake_tx: UnixStream,
    producer: F,
) -> (Arc<Mutex<Option<String>>>, thread::JoinHandle<()>)
where
    F: FnOnce(VolumeQueueSender) -> Result<(), String> + Send + 'static,
{
    let producer_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let err_slot = Arc::clone(&producer_error);
    let handle = thread::spawn(move || {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| producer(queue_tx)));
        let msg = match outcome {
            Ok(Ok(())) => None,
            Ok(Err(err)) => Some(err),
            Err(_) => Some("producer thread panicked".to_owned()),
        };
        if let Some(err_msg) = msg
            && let Ok(mut guard) = err_slot.lock()
            && guard.is_none()
        {
            *guard = Some(err_msg);
        }
        // Signal and drop the final write end AFTER `producer_error` is visible.
        let _ = completion_wake_tx.write(&[1u8]);
        drop(completion_wake_tx);
    });
    (producer_error, handle)
}

/// Bind the listening socket, spawn `producer`, and serve volumes until `archive_end` is
/// acknowledged.
pub fn run_volume_server<F>(
    mut opts: VolumeServerOptions,
    producer: F,
) -> Result<VolumeServerSummary, VolumeServerError>
where
    F: FnOnce(VolumeQueueSender) -> Result<(), String> + Send + 'static,
{
    validate_block_size_kib(opts.volume_block_size_kib)
        .map_err(|e| VolumeServerError::InvalidConfig(e.to_string()))?;
    if opts.replay_window == 0 || opts.replay_window > MAX_REPLAY_WINDOW {
        return Err(VolumeServerError::InvalidConfig(format!(
            "replay window must be from 1 to {MAX_REPLAY_WINDOW}"
        )));
    }
    if opts.first_global_seq == 0 {
        return Err(VolumeServerError::InvalidConfig(
            "first_global_seq must be >= 1".to_owned(),
        ));
    }

    let listener = SocketListener::bind(&opts.listen_address)?;
    write_diagnostic(&format!(
        "{}: listening on {}",
        opts.log_label, opts.listen_display
    ));

    let (queue_tx, completion_wake_tx, mut queue_rx) = make_queue(opts.queue_capacity)?;
    let (producer_error, producer_handle) =
        spawn_producer_thread(queue_tx, completion_wake_tx, producer);

    let mut retention = RetentionBuffer::new(opts.replay_window);
    let mut state = ServeState {
        next_volume_seq_num: opts.initial_volume_seq_num,
        first_global_seq: opts.first_global_seq,
        last_acked_global_frame: None,
        archive_complete: false,
    };
    let mut summary = VolumeServerSummary::default();
    let mut server_err: Option<VolumeServerError> = None;

    while !state.archive_complete {
        let mut client = match accept_next_client_or_fail(&listener, &mut queue_rx, &producer_error)
        {
            Ok(c) => c,
            Err(e) => {
                server_err = Some(e);
                break;
            }
        };
        summary.connections += 1;
        let committed_before = state.next_unacked_global_frame();
        let result = ClientSession {
            client: &mut client,
            opts: &mut opts,
            state: &mut state,
            retention: &mut retention,
            queue: &mut queue_rx,
            producer_error: &producer_error,
            volume_committed: false,
            frames_served: 0,
            next_send_seq: committed_before,
            peer_credits: 0,
            archive_end_seq: None,
            pending_replay_tape_eof: false,
            fatal_error: None,
        }
        .run();

        summary.frame_transmissions += result.frame_transmissions;
        let committed_after = state.next_unacked_global_frame();
        summary.committed_frames = committed_after.saturating_sub(opts.first_global_seq);

        if let Some(fatal) = result.fatal_error {
            server_err = Some(VolumeServerError::Producer(fatal));
            break;
        }
        if !result.archive_complete
            && let Ok(guard) = producer_error.lock()
            && let Some(ref err) = *guard
        {
            server_err = Some(VolumeServerError::Producer(err.clone()));
            break;
        }
        record_client_outcome(
            &opts.log_label,
            &mut state,
            &mut summary,
            &result,
            committed_before,
            committed_after,
        );
    }

    drop(queue_rx);
    let _ = producer_handle.join();

    if let Some(err) = server_err {
        return Err(err);
    }
    if let Ok(guard) = producer_error.lock()
        && let Some(ref err) = *guard
    {
        return Err(VolumeServerError::Producer(err.clone()));
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::thread;
    use std::time::{Duration, Instant};

    use crate::frame_builder::{FrameBuilder, FrameBuilderConfig};
    use neotape_core::format::PayloadKind;
    use neotape_media::socket::{EndpointAddress, SocketStream};
    use tempfile::TempDir;

    fn test_opts(sock: PathBuf, uid: [u8; 32]) -> VolumeServerOptions {
        let display = format!("unix://{}", sock.display());
        VolumeServerOptions {
            listen_address: EndpointAddress::Unix(sock),
            listen_display: display,
            log_label: "test-vol-srv".to_owned(),
            archive_uid: uid,
            volume_block_size_kib: 4,
            replay_window: 16,
            queue_capacity: 8,
            first_global_seq: 1,
            initial_volume_seq_num: 1,
            frame_signer: None,
            on_ack: None,
            progress_counters: None,
            debug: false,
        }
    }

    #[test]
    fn producer_panic_and_error_before_client_connects_terminate_promptly() {
        let dir = TempDir::new().unwrap();

        // M7: producer panic with NO client connected must return Err immediately (not hang!).
        let start = Instant::now();
        let res = run_volume_server(
            test_opts(dir.path().join("panic.sock"), [0x11u8; 32]),
            |_q| -> Result<(), String> { panic!("simulated producer panic") },
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "server hung waiting for client after producer panic"
        );
        assert!(matches!(res, Err(VolumeServerError::Producer(ref msg)) if msg.contains("panicked")));

        // Idle producer error with NO client connected must also exit immediately.
        let start = Instant::now();
        let res = run_volume_server(
            test_opts(dir.path().join("err.sock"), [0x22u8; 32]),
            |_q| Err("simulated producer error".to_owned()),
        );
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(
            matches!(res, Err(VolumeServerError::Producer(ref msg)) if msg.contains("simulated producer error"))
        );
    }

    #[test]
    fn rejects_unsent_frame_ack_and_drains_archive_end_ack_on_half_close() {
        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("srv.sock");
        let uid = [0x33u8; 32];

        let mut fb = FrameBuilder::new(FrameBuilderConfig {
            payload_kind: PayloadKind::Raw,
            volume_block_size_kib: 4,
            archive_name: "srv-unit".to_owned(),
            archive_uid: uid,
            base_archive_uid: [0u8; 32],
            created_utc: 1_718_400_000,
            signed: false,
            first_global_seq: 1,
            initial_content_bytes: 0,
            initial_archive_digest: [0u8; 32],
        })
        .unwrap();
        fb.begin_content_slice(1).unwrap();
        let _ = fb.feed(b"hello").unwrap();
        let f1 = fb.finish_stream().unwrap();
        let f2 = fb.build_archive_end().unwrap();

        let opts = test_opts(sock.clone(), uid);
        let srv = thread::spawn(move || {
            run_volume_server(opts, move |q| {
                q.send_frame(f1)?;
                q.send_frame(f2)?;
                Ok(())
            })
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while !sock.exists() {
            assert!(Instant::now() < deadline, "server socket timeout");
            thread::sleep(Duration::from_millis(10));
        }

        // Client 1 sends an ACK for frame 1 BEFORE requesting any frame -> server rejects with Error.
        let mut c1 = SocketStream::connect(&EndpointAddress::Unix(sock.clone())).unwrap();
        c1.write_message(&Message::ack_frame(1)).unwrap();
        let err_msg = c1.read_message().unwrap().unwrap();
        assert_eq!(err_msg.msg_type, MessageType::Error);
        drop(c1);

        // Client 2 receives both frames, ACKs them, and immediately half-closes write side.
        let mut c2 = SocketStream::connect(&EndpointAddress::Unix(sock)).unwrap();
        c2.write_message(&Message::next_frame(2)).unwrap();
        let m1 = c2.read_message().unwrap().unwrap();
        let m2 = c2.read_message().unwrap().unwrap();
        assert_eq!(m1.msg_type, MessageType::FrameRecord);
        assert_eq!(m2.msg_type, MessageType::FrameRecord);
        c2.write_message(&Message::ack_frame(1)).unwrap();
        c2.write_message(&Message::ack_frame(2)).unwrap();
        c2.shutdown_write().unwrap();
        drop(c2);

        let summary = srv.join().unwrap().unwrap();
        assert_eq!(summary.committed_volumes, 1);
        assert_eq!(summary.committed_frames, 2);
        assert_eq!(summary.uncommitted_disconnects, 1);
    }

    #[test]
    fn server_handles_writer_error_cleanly() {
        // Writer sending MessageType::Error must cause clean disconnect (no "unexpected request type").
        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("writer-err.sock");
        let uid = [0x44u8; 32];
        let mut fb = FrameBuilder::new(FrameBuilderConfig {
            payload_kind: PayloadKind::Raw,
            volume_block_size_kib: 4,
            archive_name: "writer-err".to_owned(),
            archive_uid: uid,
            base_archive_uid: [0u8; 32],
            created_utc: 1_718_400_000,
            signed: false,
            first_global_seq: 1,
            initial_content_bytes: 0,
            initial_archive_digest: [0u8; 32],
        })
        .unwrap();
        fb.begin_content_slice(1).unwrap();
        let _ = fb.feed(b"body").unwrap();
        let f1 = fb.finish_stream().unwrap();
        let f2 = fb.build_archive_end().unwrap();

        let opts = test_opts(sock.clone(), uid);
        let srv = thread::spawn(move || {
            run_volume_server(opts, move |q| {
                q.send_frame(f1)?;
                q.send_frame(f2)?;
                Ok(())
            })
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !sock.exists() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }

        let mut bad_writer = SocketStream::connect(&EndpointAddress::Unix(sock.clone())).unwrap();
        bad_writer
            .write_message(&Message::error("simulated local media EIO"))
            .unwrap();
        // Server should log the writer error and close without echoing an Error reply (m2).
        assert_eq!(bad_writer.read_message().unwrap(), None);
        drop(bad_writer);

        // Next healthy writer completes the archive.
        let mut ok_writer = SocketStream::connect(&EndpointAddress::Unix(sock)).unwrap();
        ok_writer.write_message(&Message::next_frame(2)).unwrap();
        assert_eq!(
            ok_writer.read_message().unwrap().unwrap().msg_type,
            MessageType::FrameRecord
        );
        assert_eq!(
            ok_writer.read_message().unwrap().unwrap().msg_type,
            MessageType::FrameRecord
        );
        ok_writer.write_message(&Message::ack_frame(1)).unwrap();
        ok_writer.write_message(&Message::ack_frame(2)).unwrap();
        ok_writer.shutdown_write().unwrap();
        drop(ok_writer);

        let summary = srv.join().unwrap().unwrap();
        assert_eq!(summary.committed_frames, 2);
        assert_eq!(summary.uncommitted_disconnects, 1);
    }

    #[test]
    fn server_drains_acks_and_delivers_tcp_producer_error() {
        // TCP producer error queued behind >20 unread frames + in-flight ACKs must still
        // deliver the producer Error message cleanly without TCP RST (M1a + M1b).
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let tcp_addr = EndpointAddress::Tcp {
            host: "127.0.0.1".to_owned(),
            port,
        };
        let mut tcp_opts = test_opts(PathBuf::new(), [0x55u8; 32]);
        tcp_opts.listen_address = tcp_addr.clone();
        tcp_opts.listen_display = format!("tcp://127.0.0.1:{port}");
        // Keep queue_capacity (8) smaller than 24 frames so the producer blocks until the
        // client connects and drains frames, firing the error mid-session rather than idle;
        // set replay_window (64) > 24 so all 24 frames + the trailing Error queue ahead of
        // the client's reads (testing M1b beyond the old 16-message cap).
        tcp_opts.queue_capacity = 8;
        tcp_opts.replay_window = 64;

        let tcp_srv = thread::spawn(move || {
            run_volume_server(tcp_opts, move |q| {
                let mut b = FrameBuilder::new(FrameBuilderConfig {
                    payload_kind: PayloadKind::Raw,
                    volume_block_size_kib: 4,
                    archive_name: "tcp-m1".to_owned(),
                    archive_uid: [0x55u8; 32],
                    base_archive_uid: [0u8; 32],
                    created_utc: 1_718_400_000,
                    signed: false,
                    first_global_seq: 1,
                    initial_content_bytes: 0,
                    initial_archive_digest: [0u8; 32],
                })
                .map_err(|e| e.to_string())?;
                b.begin_content_slice(1).map_err(|e| e.to_string())?;
                let chunk = vec![0x77u8; 24 * 3584];
                for frame in b.feed(&chunk).map_err(|e| e.to_string())? {
                    q.send_frame(frame)?;
                }
                Err("strict BLAKE3 mismatch after 24 frames".to_owned())
            })
        });

        let connect_deadline = Instant::now() + Duration::from_secs(5);
        let mut client = loop {
            match SocketStream::connect(&tcp_addr) {
                Ok(s) => break s,
                Err(e) => {
                    assert!(
                        Instant::now() < connect_deadline,
                        "TCP server did not accept connection: {e}"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
            }
        };
        client.write_message(&Message::next_frame(64)).unwrap();
        let m1 = client.read_message().unwrap().unwrap();
        assert_eq!(m1.msg_type, MessageType::FrameRecord);
        client.write_message(&Message::ack_frame(1)).unwrap();
        let err_text = client
            .read_pending_error_message()
            .expect("expected producer error behind >20 queued TCP frames");
        assert!(
            err_text.contains("strict BLAKE3 mismatch"),
            "unexpected error text: {err_text}"
        );
        drop(client);
        let srv_res = tcp_srv.join().unwrap();
        assert!(matches!(srv_res, Err(VolumeServerError::Producer(_))));
    }

    #[test]
    fn shutdown_drain_stops_calling_on_ack_after_first_callback_error() {
        use std::sync::atomic::AtomicUsize;

        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("drain-ack-err.sock");
        let uid = [0x66u8; 32];
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);

        let mut opts = test_opts(sock.clone(), uid);
        opts.queue_capacity = 2;
        opts.replay_window = 16;
        opts.on_ack = Some(Box::new(move |meta, _vol| {
            calls_cb.fetch_add(1, Ordering::SeqCst);
            if meta.global_frame_seq_num == 2 {
                Err("simulated resume log write failure".to_owned())
            } else {
                Ok(())
            }
        }));

        let srv = thread::spawn(move || {
            run_volume_server(opts, move |q| {
                let mut b = FrameBuilder::new(FrameBuilderConfig {
                    payload_kind: PayloadKind::Raw,
                    volume_block_size_kib: 4,
                    archive_name: "drain-cb".to_owned(),
                    archive_uid: uid,
                    base_archive_uid: [0u8; 32],
                    created_utc: 1_718_400_000,
                    signed: false,
                    first_global_seq: 1,
                    initial_content_bytes: 0,
                    initial_archive_digest: [0u8; 32],
                })
                .map_err(|e| e.to_string())?;
                b.begin_content_slice(1).map_err(|e| e.to_string())?;
                // FrameBuilder holds the final full chunk pending FLAG_END, so 5 chunks emit 4 frames.
                let chunk = vec![0x33u8; 5 * 3584];
                for frame in b.feed(&chunk).map_err(|e| e.to_string())? {
                    q.send_frame(frame)?;
                }
                Err("producer strict failure".to_owned())
            })
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while !sock.exists() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        let mut client = SocketStream::connect(&EndpointAddress::Unix(sock)).unwrap();
        client.write_message(&Message::next_frame(16)).unwrap();
        // Read all 4 frames plus the trailing producer Error BEFORE ACKing frames 1..=3 so
        // ACKs 1, 2, 3 all arrive during send_error_and_drain().
        for _ in 0..4 {
            assert_eq!(
                client.read_message().unwrap().unwrap().msg_type,
                MessageType::FrameRecord
            );
        }
        assert_eq!(
            client.read_message().unwrap().unwrap().msg_type,
            MessageType::Error
        );
        client.write_message(&Message::ack_frame(1)).unwrap();
        client.write_message(&Message::ack_frame(2)).unwrap();
        client.write_message(&Message::ack_frame(3)).unwrap();
        client.shutdown_write().unwrap();
        drop(client);

        let res = srv.join().unwrap();
        assert!(matches!(res, Err(VolumeServerError::Producer(_))));
        // Callback must run for frame 1 (Ok) and frame 2 (Err), and STOP before frame 3.
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
