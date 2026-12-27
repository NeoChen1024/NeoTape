//! Binary TCP / Unix-domain socket wire protocol (`07-tcp-protocol.md`).

use std::io::{Read, Write};

use thiserror::Error;

use crate::signature::{AuthNonce, AuthResponseBytes};

/// Maximum message payload size permitted by `07-tcp-protocol.md` (16 MiB).
pub const MAX_MESSAGE_PAYLOAD_SIZE: u64 = 16 * 1024 * 1024;
/// Maximum unacknowledged in-flight `frame_record` messages in either pipeline.
pub const MAX_REPLAY_WINDOW: u64 = 1024;

/// Wire message type tags (`0x01..=0x07`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MessageType {
    NextFrame = 0x01,
    FrameRecord = 0x02,
    TapeEof = 0x03,
    Error = 0x04,
    AckFrame = 0x05,
    AuthChallenge = 0x06,
    AuthResponse = 0x07,
}

impl TryFrom<u8> for MessageType {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self, ProtocolError> {
        match value {
            0x01 => Ok(Self::NextFrame),
            0x02 => Ok(Self::FrameRecord),
            0x03 => Ok(Self::TapeEof),
            0x04 => Ok(Self::Error),
            0x05 => Ok(Self::AckFrame),
            0x06 => Ok(Self::AuthChallenge),
            0x07 => Ok(Self::AuthResponse),
            other => Err(ProtocolError::UnknownMessageType(other)),
        }
    }
}

/// Framed wire message (`[1B type][8B payload len LE][N bytes payload]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub msg_type: MessageType,
    pub payload: Vec<u8>,
}

/// Errors produced when reading, writing, or decoding wire protocol messages.
#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("unexpected EOF on protocol stream")]
    UnexpectedEof,
    #[error("unknown wire message type 0x{0:02x}")]
    UnknownMessageType(u8),
    #[error("message payload length {0} exceeds 16 MiB limit")]
    PayloadTooLarge(u64),
    #[error("invalid {name} payload: {reason}")]
    InvalidPayload {
        name: &'static str,
        reason: &'static str,
    },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl Message {
    #[must_use]
    pub fn next_frame(credit: u32) -> Self {
        Self {
            msg_type: MessageType::NextFrame,
            payload: credit.to_le_bytes().to_vec(),
        }
    }

    #[must_use]
    pub fn frame_record(record: Vec<u8>) -> Self {
        Self {
            msg_type: MessageType::FrameRecord,
            payload: record,
        }
    }

    #[must_use]
    pub fn tape_eof() -> Self {
        Self {
            msg_type: MessageType::TapeEof,
            payload: Vec::new(),
        }
    }

    #[must_use]
    pub fn error(diagnostic: impl Into<String>) -> Self {
        Self {
            msg_type: MessageType::Error,
            payload: diagnostic.into().into_bytes(),
        }
    }

    #[must_use]
    pub fn ack_frame(global_frame_seq_num: u64) -> Self {
        Self {
            msg_type: MessageType::AckFrame,
            payload: global_frame_seq_num.to_le_bytes().to_vec(),
        }
    }

    #[must_use]
    pub fn auth_challenge(nonce: &AuthNonce) -> Self {
        Self {
            msg_type: MessageType::AuthChallenge,
            payload: nonce.to_vec(),
        }
    }

    #[must_use]
    pub fn auth_response(response: &AuthResponseBytes) -> Self {
        Self {
            msg_type: MessageType::AuthResponse,
            payload: response.to_vec(),
        }
    }
}

/// Decode a `next_frame` payload (`uint32` LE, `>= 1`).
pub fn decode_next_frame(payload: &[u8]) -> Result<u32, ProtocolError> {
    let bytes: [u8; 4] = payload.try_into().map_err(|_| ProtocolError::InvalidPayload {
        name: "next_frame",
        reason: "must be 4 bytes",
    })?;
    let credit = u32::from_le_bytes(bytes);
    if credit == 0 {
        return Err(ProtocolError::InvalidPayload {
            name: "next_frame",
            reason: "credit must be >= 1",
        });
    }
    Ok(credit)
}

/// Decode an `ack_frame` payload (`uint64` LE).
pub fn decode_ack_frame(payload: &[u8]) -> Result<u64, ProtocolError> {
    let bytes: [u8; 8] = payload.try_into().map_err(|_| ProtocolError::InvalidPayload {
        name: "ack_frame",
        reason: "must be 8 bytes",
    })?;
    Ok(u64::from_le_bytes(bytes))
}

/// Decode a `tape_eof` payload (must be empty).
pub fn decode_tape_eof(payload: &[u8]) -> Result<(), ProtocolError> {
    if !payload.is_empty() {
        return Err(ProtocolError::InvalidPayload {
            name: "tape_eof",
            reason: "must be empty",
        });
    }
    Ok(())
}

/// Decode an `auth_challenge` payload (32-byte nonce).
pub fn decode_auth_challenge(payload: &[u8]) -> Result<AuthNonce, ProtocolError> {
    payload
        .try_into()
        .map_err(|_| ProtocolError::InvalidPayload {
            name: "auth_challenge",
            reason: "must be 32 bytes",
        })
}

/// Decode an `auth_response` payload (104 bytes: `archive_uid || key_id || ed25519_sig`).
pub fn decode_auth_response(payload: &[u8]) -> Result<AuthResponseBytes, ProtocolError> {
    payload
        .try_into()
        .map_err(|_| ProtocolError::InvalidPayload {
            name: "auth_response",
            reason: "must be 104 bytes",
        })
}

/// Write a framed wire message to `writer`.
pub fn write_message<W: Write>(writer: &mut W, msg: &Message) -> Result<(), ProtocolError> {
    let len = u64::try_from(msg.payload.len()).expect("usize fits in u64");
    if len > MAX_MESSAGE_PAYLOAD_SIZE {
        return Err(ProtocolError::PayloadTooLarge(len));
    }
    let mut header = [0u8; 9];
    header[0] = msg.msg_type as u8;
    header[1..9].copy_from_slice(&len.to_le_bytes());
    writer.write_all(&header)?;
    if !msg.payload.is_empty() {
        writer.write_all(&msg.payload)?;
    }
    Ok(())
}

/// Read one framed wire message from `reader`. Returns `Ok(None)` only on clean EOF at
/// message boundary (0 header bytes read).
pub fn read_message<R: Read>(reader: &mut R) -> Result<Option<Message>, ProtocolError> {
    let mut header = [0u8; 9];
    let mut read_so_far = 0usize;
    let mut msg_type = None;
    while read_so_far < header.len() {
        match reader.read(&mut header[read_so_far..]) {
            Ok(0) => {
                if read_so_far == 0 {
                    return Ok(None);
                }
                return Err(ProtocolError::UnexpectedEof);
            }
            Ok(n) => {
                if read_so_far == 0 {
                    // Reject unrecognized message types on the first byte so a stray non-NeoTape
                    // peer sending a short banner (< 9 bytes) fails immediately.
                    msg_type = Some(MessageType::try_from(header[0])?);
                }
                read_so_far += n;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(ProtocolError::Io(e)),
        }
    }

    let msg_type = msg_type.expect("header[0] validated on first byte");
    let payload_len = u64::from_le_bytes(header[1..9].try_into().expect("8 bytes"));
    if payload_len > MAX_MESSAGE_PAYLOAD_SIZE {
        return Err(ProtocolError::PayloadTooLarge(payload_len));
    }
    let len = usize::try_from(payload_len).expect("<= 16 MiB fits in usize");
    let mut payload = vec![0u8; len];
    let mut offset = 0usize;
    while offset < len {
        match reader.read(&mut payload[offset..]) {
            Ok(0) => return Err(ProtocolError::UnexpectedEof),
            Ok(n) => offset += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(ProtocolError::Io(e)),
        }
    }
    Ok(Some(Message { msg_type, payload }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signature::{AUTH_NONCE_SIZE, AUTH_RESPONSE_SIZE};
    use std::io::Cursor;

    #[test]
    fn wire_framing_round_trip_and_limits() {
        let mut buf = Vec::new();
        let nonce = [0x42u8; AUTH_NONCE_SIZE];
        let resp = [0x99u8; AUTH_RESPONSE_SIZE];
        write_message(&mut buf, &Message::next_frame(16)).unwrap();
        write_message(&mut buf, &Message::ack_frame(7)).unwrap();
        write_message(&mut buf, &Message::tape_eof()).unwrap();
        write_message(&mut buf, &Message::auth_challenge(&nonce)).unwrap();
        write_message(&mut buf, &Message::auth_response(&resp)).unwrap();

        let mut cur = Cursor::new(buf);
        let m1 = read_message(&mut cur).unwrap().unwrap();
        assert_eq!(m1.msg_type, MessageType::NextFrame);
        assert_eq!(decode_next_frame(&m1.payload).unwrap(), 16);

        let m2 = read_message(&mut cur).unwrap().unwrap();
        assert_eq!(decode_ack_frame(&m2.payload).unwrap(), 7);

        let m3 = read_message(&mut cur).unwrap().unwrap();
        decode_tape_eof(&m3.payload).unwrap();

        let m4 = read_message(&mut cur).unwrap().unwrap();
        assert_eq!(decode_auth_challenge(&m4.payload).unwrap(), nonce);

        let m5 = read_message(&mut cur).unwrap().unwrap();
        assert_eq!(decode_auth_response(&m5.payload).unwrap(), resp);

        assert!(read_message(&mut cur).unwrap().is_none());
    }

    #[test]
    fn rejects_zero_credit_and_oversized_payload_before_alloc() {
        assert!(decode_next_frame(&0u32.to_le_bytes()).is_err());
        assert!(decode_next_frame(&[1, 2, 3]).is_err());
        assert!(decode_auth_response(&[0u8; 72]).is_err());

        let mut oversized = [0u8; 9];
        oversized[0] = MessageType::FrameRecord as u8;
        oversized[1..9].copy_from_slice(&(MAX_MESSAGE_PAYLOAD_SIZE + 1).to_le_bytes());
        let mut cur = Cursor::new(&oversized[..]);
        assert!(matches!(
            read_message(&mut cur),
            Err(ProtocolError::PayloadTooLarge(_))
        ));

        // Short foreign banner (< 9 bytes) must fail on byte 0 rather than waiting for 9 bytes.
        let mut short_banner = Cursor::new(&b"OK\n"[..]);
        assert!(matches!(
            read_message(&mut short_banner),
            Err(ProtocolError::UnknownMessageType(b'O'))
        ));
    }
}
