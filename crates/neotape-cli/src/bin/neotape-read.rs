//! `neotape-read`: short-lived per-volume media reader client forwarding to `neotape-extractor`.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser};
use neotape_cli::{CliError, EXIT_OK, run_cli};
use neotape_core::format::{ChannelType, FrameHeader, decode_header, has_frame_magic};
use neotape_core::protocol::{
    MAX_REPLAY_WINDOW, Message, MessageType, decode_ack_frame, decode_next_frame,
};
use neotape_media::socket::{SocketStream, parse_endpoint};
use neotape_media::tape::{MediaSource, RecordEvent, RecordReader};
use neotape_session::progress::write_diagnostic;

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
            _ => unreachable!("clap group guarantees exactly one source"),
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "neotape-read",
    version,
    about = "Read one volume of NeoTape records from tape or spool and forward to neotape-extractor"
)]
struct Cli {
    #[command(flatten)]
    media: SingleMedia,

    /// Extractor server socket address (`tcp://host:port` or `unix:///path`).
    #[arg(short = 'c', long, value_name = "ADDR", required = true)]
    connect: String,

    /// Enable internal protocol debug diagnostics.
    #[arg(long)]
    debug: bool,
}

struct ReadSession {
    credits: u64,
    pending_acks: VecDeque<u64>,
    stop_reading_media: bool,
    sent_archive_end: bool,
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
                if !self.stop_reading_media {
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
                if (self.sent_archive_end || self.stop_reading_media)
                    && self.pending_acks.is_empty()
                {
                    return Ok(true);
                }
                return Err(self.fail_on_disconnect());
            };
            self.handle_message(stream, &msg)?;
            if self.stop_reading_media && !self.sent_archive_end && self.pending_acks.is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn read_next_valid_header(
    reader: &mut RecordReader,
    saw_neotape_frame: &mut bool,
    filemarks: &mut u64,
    skipped_prefix_records: &mut u64,
) -> Result<Option<(Vec<u8>, FrameHeader)>, CliError> {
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
                if !*saw_neotape_frame && !has_frame_magic(&data) {
                    *skipped_prefix_records += 1;
                    continue;
                }
                match decode_header(&data) {
                    Ok(hdr) => {
                        *saw_neotape_frame = true;
                        return Ok(Some((data, hdr)));
                    }
                    Err(err) => {
                        if !*saw_neotape_frame {
                            return Err(CliError::runtime(err.to_string()));
                        }
                        write_diagnostic(&format!("neotape-read: unavailable record: {err}"));
                    }
                }
            }
        }
    }
}

fn run(cli: Cli) -> Result<u8, CliError> {
    let connect_addr = parse_endpoint(&cli.connect).map_err(|e| CliError::usage(e.to_string()))?;
    let source = cli.media.into_source();
    let mut reader = RecordReader::open(&source).map_err(|e| CliError::runtime(e.to_string()))?;
    let mut stream =
        SocketStream::connect(&connect_addr).map_err(|e| CliError::runtime(e.to_string()))?;

    let mut session = ReadSession {
        credits: 0,
        pending_acks: VecDeque::new(),
        stop_reading_media: false,
        sent_archive_end: false,
        debug: cli.debug,
    };
    let mut record_count = 0u64;
    let mut filemark_count = 0u64;
    let mut skipped_prefix_records = 0u64;
    let mut saw_neotape_frame = false;
    let max_window = usize::try_from(MAX_REPLAY_WINDOW).expect("1024 fits in usize");

    loop {
        if session.drain_readable(&mut stream)? {
            break;
        }

        if session.stop_reading_media {
            if !session.sent_archive_end && session.pending_acks.is_empty() {
                break;
            }
            let msg = stream
                .read_message()
                .map_err(|e| CliError::runtime(e.to_string()))?;
            let Some(msg) = msg else {
                if session.sent_archive_end && session.pending_acks.is_empty() {
                    break;
                }
                return Err(session.fail_on_disconnect());
            };
            session.handle_message(&mut stream, &msg)?;
            continue;
        }

        if session.credits == 0 || session.pending_acks.len() >= max_window {
            let msg = stream
                .read_message()
                .map_err(|e| CliError::runtime(e.to_string()))?;
            let Some(msg) = msg else {
                return Err(session.fail_on_disconnect());
            };
            session.handle_message(&mut stream, &msg)?;
            continue;
        }

        let next = read_next_valid_header(
            &mut reader,
            &mut saw_neotape_frame,
            &mut filemark_count,
            &mut skipped_prefix_records,
        )?;
        let Some((record, header)) = next else {
            session.stop_reading_media = true;
            session.credits = 0;
            stream
                .write_message(&Message::tape_eof())
                .map_err(|e| CliError::runtime(e.to_string()))?;
            continue;
        };

        if skipped_prefix_records != 0 && record_count == 0 {
            write_diagnostic(&format!(
                "neotape-read: skipped {skipped_prefix_records} non-NeoTape BOT records"
            ));
        }

        session.credits -= 1;
        session.pending_acks.push_back(header.global_frame_seq_num);
        // Stop-on-archive_end rule: never read past archive_end into a subsequent archive.
        if header.channel_type == ChannelType::ArchiveEnd {
            session.sent_archive_end = true;
            session.stop_reading_media = true;
            session.credits = 0;
        }
        stream
            .write_message(&Message::frame_record(record))
            .map_err(|e| CliError::runtime(e.to_string()))?;
        record_count += 1;
    }

    write_diagnostic(&format!(
        "neotape-read: volume complete: forwarded_frames={record_count} filemarks={filemark_count}"
    ));
    Ok(EXIT_OK)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    run_cli("neotape-read", || run(cli))
}
