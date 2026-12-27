//! Long-running extractor server (`neotape-extractor`): validates frames across sequential
//! per-volume `neotape-read` connections and emits `ch_content` and optional `ch_catalog`.

use std::fmt;
use std::io::{self, Write};

use neotape_core::format::{ChannelType, FIXED_HEADER_SIZE};
use neotape_core::protocol::{Message, MessageType};
use neotape_core::validate::{
    FrameDecision, FrameValidator, SignaturePolicy, SignatureStatus, ValidationMode,
};
use neotape_media::socket::{EndpointAddress, SocketError, SocketListener, SocketStream};
use thiserror::Error;

use crate::progress::write_diagnostic;

const INITIAL_CREDITS: u32 = 16;
const OFF_GLOBAL_FRAME_SEQ_NUM: usize = 192;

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

/// Configuration for [`run_tcp_extractor`].
pub struct ExtractorOptions {
    pub listen_address: EndpointAddress,
    pub listen_display: String,
    pub sig_policy: SignaturePolicy,
    pub salvage: bool,
    pub debug: bool,
}

impl fmt::Debug for ExtractorOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtractorOptions")
            .field("listen_display", &self.listen_display)
            .field("salvage", &self.salvage)
            .field("debug", &self.debug)
            .finish_non_exhaustive()
    }
}

struct ExtractorState {
    validator: FrameValidator,
    debug: bool,
    saw_archive_end: bool,
    warned_signed_unverified: bool,
    output_slice_seq: Option<u64>,
    processed_frames: u64,
    fatal_error: Option<String>,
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
    fn process_record(
        &mut self,
        data: &[u8],
        output: &mut dyn Write,
        catalog_output: &mut Option<Box<dyn Write>>,
    ) -> Result<u64, String> {
        let decision = self
            .validator
            .validate_record(data)
            .map_err(|e| e.to_string())?;

        match decision {
            FrameDecision::SalvageSkipped { warning } => {
                write_diagnostic(&format!("neotape-extractor: {warning}"));
                Ok(raw_global_seq(data))
            }
            FrameDecision::AdvisoryCatalogDropped { header, warning } => {
                write_diagnostic(&format!("neotape-extractor: warning: {warning}"));
                self.processed_frames += 1;
                Ok(header.global_frame_seq_num)
            }
            FrameDecision::Accepted {
                header,
                is_replay,
                signature_status,
                warnings,
                ..
            } => {
                for w in warnings {
                    write_diagnostic(&format!("neotape-extractor: warning: {w}"));
                }
                if signature_status == SignatureStatus::SignedUnverified
                    && !self.warned_signed_unverified
                {
                    write_diagnostic(
                        "neotape-extractor: warning: signed frames are not authenticated because no public key is configured",
                    );
                    self.warned_signed_unverified = true;
                }
                if is_replay {
                    write_diagnostic(&format!(
                        "neotape-extractor: suppressed replay global_seq={}",
                        header.global_frame_seq_num
                    ));
                    return Ok(header.global_frame_seq_num);
                }

                self.processed_frames += 1;
                let payload_len = usize::try_from(header.frame_payload_size)
                    .expect("frame_payload_size fits in usize");
                let payload = &data[FIXED_HEADER_SIZE..FIXED_HEADER_SIZE + payload_len];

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
                            .output_slice_seq
                            .is_some_and(|prev| prev != header.slice_seq_num)
                        {
                            output
                                .flush()
                                .map_err(|e| format!("flush output failed: {e}"))?;
                        }
                        output
                            .write_all(payload)
                            .map_err(|e| format!("write output failed: {e}"))?;
                        self.output_slice_seq = Some(header.slice_seq_num);
                    }
                    ChannelType::ArchiveEnd => {
                        output
                            .flush()
                            .map_err(|e| format!("flush output failed: {e}"))?;
                        self.saw_archive_end = true;
                    }
                }
                Ok(header.global_frame_seq_num)
            }
        }
    }
}

fn serve_reader_client(
    client: &mut SocketStream,
    state: &mut ExtractorState,
    output: &mut dyn Write,
    catalog_output: &mut Option<Box<dyn Write>>,
) -> bool {
    let mut outstanding_credits = u64::from(INITIAL_CREDITS);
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
        let msg = match client.read_message() {
            Ok(Some(m)) => m,
            Ok(None) => return false,
            Err(e) => {
                write_diagnostic(&format!("neotape-extractor: reader connection failed: {e}"));
                return false;
            }
        };

        match msg.msg_type {
            MessageType::FrameRecord => {
                if outstanding_credits == 0 {
                    let err = "frame_record exceeded granted credits".to_owned();
                    let _ = client.send_error(&err);
                    state.fatal_error = Some(err);
                    return false;
                }
                outstanding_credits -= 1;

                let gseq = match state.process_record(&msg.payload, output, catalog_output) {
                    Ok(seq) => seq,
                    Err(err) => {
                        write_diagnostic(&format!("neotape-extractor: {err}"));
                        let _ = client.send_error("frame validation failed");
                        state.fatal_error = Some(err);
                        return false;
                    }
                };

                if let Err(e) = client.write_message(&Message::ack_frame(gseq)) {
                    write_diagnostic(&format!("neotape-extractor: send ack failed: {e}"));
                    return state.saw_archive_end;
                }
                if state.saw_archive_end {
                    return true;
                }
                if let Err(e) = client.write_message(&Message::next_frame(1)) {
                    write_diagnostic(&format!("neotape-extractor: send credit failed: {e}"));
                    return false;
                }
                outstanding_credits += 1;
            }
            MessageType::TapeEof => {
                if let Err(e) = output.flush() {
                    state.fatal_error = Some(format!("flush output failed: {e}"));
                }
                return false;
            }
            MessageType::Error => {
                let text = String::from_utf8_lossy(&msg.payload);
                write_diagnostic(&format!("neotape-extractor: reader error: {text}"));
                return false;
            }
            other => {
                let _ = client.send_error(format!("unexpected message {other:?}"));
                return false;
            }
        }
    }
}

/// Listen for sequential `neotape-read` connections until clean `archive_end`, returning
/// the number of unique processed frames.
pub fn run_tcp_extractor(
    opts: ExtractorOptions,
    mut output: Box<dyn Write>,
    mut catalog_output: Option<Box<dyn Write>>,
) -> Result<u64, ExtractorError> {
    let listener = SocketListener::bind(&opts.listen_address)?;
    write_diagnostic(&format!(
        "neotape-extractor: listening on {}",
        opts.listen_display
    ));

    let mode = if opts.salvage {
        ValidationMode::Salvage
    } else {
        ValidationMode::Restore
    };
    let validator = FrameValidator::new(mode, opts.sig_policy)
        .map_err(|e| ExtractorError::Validation(e.to_string()))?;

    let mut state = ExtractorState {
        validator,
        debug: opts.debug,
        saw_archive_end: false,
        warned_signed_unverified: false,
        output_slice_seq: None,
        processed_frames: 0,
        fatal_error: None,
    };

    if opts.salvage {
        write_diagnostic(
            "neotape-extractor: warning: SALVAGE MODE: output is not fully verified; invalid frames will be skipped",
        );
    }

    while !state.saw_archive_end {
        let mut client = listener.accept()?;
        if state.debug {
            write_diagnostic("neotape-extractor: accepted reader connection");
        }
        let complete = serve_reader_client(&mut client, &mut state, &mut *output, &mut catalog_output);
        if let Some(fatal) = state.fatal_error {
            return Err(ExtractorError::Validation(fatal));
        }
        if complete {
            break;
        }
        write_diagnostic(&format!(
            "neotape-extractor: reader disconnected: processed_frames={}; waiting for next reader",
            state.processed_frames
        ));
    }

    if let Some(ref mut cat) = catalog_output {
        cat.flush()?;
    }
    output.flush()?;
    Ok(state.processed_frames)
}
