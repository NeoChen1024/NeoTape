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
use neotape_core::format::{ChannelType, has_frame_magic, verify_record_integrity};
use neotape_core::protocol::{
    MAX_REPLAY_WINDOW, Message, MessageType, decode_ack_frame, decode_next_frame,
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
            MessageType::NextFrame => {
                let Ok(credit) = decode_next_frame(&msg.payload) else {
                    return Err(Self::reject(stream, "invalid next_frame credit payload"));
                };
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
    verified_archive_end: bool,
}

fn read_next_media_record(
    reader: &mut RecordReader,
    saw_neotape_frame: &mut bool,
    filemarks: &mut u64,
    skipped_prefix_records: &mut u64,
    counters: &TransferCounters,
) -> Result<Option<ForwardedRecord>, CliError> {
    loop {
        match reader
            .next_record()
            .map_err(|e| CliError::runtime(e.to_string()))?
        {
            RecordEvent::End => return Ok(None),
            RecordEvent::Filemark { .. } => {
                *filemarks += 1;
            }
            RecordEvent::Record { data, .. } => {
                counters.input_bytes.fetch_add(
                    u64::try_from(data.len()).expect("usize fits in u64"),
                    Ordering::Relaxed,
                );
                if !*saw_neotape_frame && !has_frame_magic(&data) {
                    *skipped_prefix_records += 1;
                    continue;
                }
                *saw_neotape_frame = true;
                // Forward even structurally damaged records to `neotape-extractor` so
                // normal mode fails with exact diagnostics and `--salvage` skips them
                // instead of aborting on a damaged first frame or deadlocking on a bad
                // `archive_end`. Only stop reading media on a hash-verified `archive_end`.
                let (ack_seq, volume_seq, slice_seq, verified_archive_end) =
                    match verify_record_integrity(&data) {
                        Ok((hdr, _)) => (
                            hdr.global_frame_seq_num,
                            hdr.volume_seq_num,
                            hdr.slice_seq_num,
                            hdr.channel_type == ChannelType::ArchiveEnd,
                        ),
                        Err(_) => (raw_global_seq(&data), 0, 0, false),
                    };
                return Ok(Some(ForwardedRecord {
                    data,
                    ack_seq,
                    volume_seq,
                    slice_seq,
                    verified_archive_end,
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
    let mut filemark_count = 0u64;
    let mut skipped_prefix_records = 0u64;
    let mut saw_neotape_frame = false;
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
            &mut saw_neotape_frame,
            &mut filemark_count,
            &mut skipped_prefix_records,
            counters,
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

        if skipped_prefix_records != 0 && record_count == 0 {
            write_diagnostic(&format!(
                "neotape-read: skipped {skipped_prefix_records} non-NeoTape BOT records"
            ));
        }

        session.credits -= 1;
        session.pending_acks.push_back(fwd.ack_seq);
        // Stop-on-archive_end rule: never read past a verified archive_end into a later archive.
        if fwd.verified_archive_end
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

    Ok((record_count, filemark_count))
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
}
