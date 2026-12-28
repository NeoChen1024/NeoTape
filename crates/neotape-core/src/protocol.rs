//! Binary TCP / Unix-domain socket wire protocol (`07-tcp-protocol.md`).

use std::fmt;
use std::io::{Read, Write};

use thiserror::Error;

use crate::format::ArchiveUid;
use crate::signature::{AuthNonce, AuthResponseBytes};

/// Maximum message payload size permitted by `07-tcp-protocol.md` (16 MiB).
pub const MAX_MESSAGE_PAYLOAD_SIZE: u64 = 16 * 1024 * 1024;
/// Maximum unacknowledged in-flight `frame_record` messages in either pipeline.
pub const MAX_REPLAY_WINDOW: u64 = 1024;
/// Maximum canonical disjoint slice ranges carried in one `select_slices` message.
pub const MAX_SLICE_RANGES: usize = 65_536;

/// Inclusive 1-based content slice range (`1 <= start <= end`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SliceRange {
    pub start: u64,
    pub end: u64,
}

impl SliceRange {
    /// Construct a validated inclusive 1-based range (`1 <= start <= end`).
    pub fn new(start: u64, end: u64) -> Result<Self, &'static str> {
        if start == 0 || end == 0 {
            return Err("slice numbers must be >= 1");
        }
        if start > end {
            return Err("slice range start must be <= end");
        }
        Ok(Self { start, end })
    }
}

/// Canonical, sorted, non-overlapping, non-adjacent set of 1-based content slice ranges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceSelection {
    ranges: Vec<SliceRange>,
}

impl SliceSelection {
    /// Parse a user-facing slice specification such as `"3"`, `"1,4,7-9"`, or `"10-12,2"`.
    pub fn parse_spec(spec: &str) -> Result<Self, String> {
        if spec.is_empty() {
            return Err("slice selection must not be empty".to_owned());
        }
        let mut parsed = Vec::new();
        for token in spec.split(',') {
            if token.is_empty() {
                return Err(format!("empty item in slice selection '{spec}'"));
            }
            let range = if let Some((a, b)) = token.split_once('-') {
                if a.is_empty() || b.is_empty() || b.contains('-') {
                    return Err(format!("invalid slice range '{token}'"));
                }
                let start = parse_positive_slice(a)?;
                let end = parse_positive_slice(b)?;
                SliceRange::new(start, end)
                    .map_err(|e| format!("invalid slice range '{token}': {e}"))?
            } else {
                let n = parse_positive_slice(token)?;
                SliceRange { start: n, end: n }
            };
            parsed.push(range);
        }
        parsed.sort_unstable_by_key(|r| (r.start, r.end));
        let mut merged: Vec<SliceRange> = Vec::with_capacity(parsed.len());
        for r in parsed {
            if let Some(last) = merged.last_mut()
                && r.start <= last.end.saturating_add(1)
            {
                if r.end > last.end {
                    last.end = r.end;
                }
                continue;
            }
            merged.push(r);
        }
        if merged.is_empty() {
            return Err("slice selection must contain at least one slice".to_owned());
        }
        if merged.len() > MAX_SLICE_RANGES {
            return Err(format!(
                "slice selection exceeds maximum {MAX_SLICE_RANGES} disjoint ranges"
            ));
        }
        Ok(Self { ranges: merged })
    }

    /// Construct from already-canonical strictly increasing, non-adjacent ranges.
    pub fn from_canonical_ranges(ranges: Vec<SliceRange>) -> Result<Self, &'static str> {
        if ranges.is_empty() {
            return Err("slice selection must contain at least one range");
        }
        if ranges.len() > MAX_SLICE_RANGES {
            return Err("slice selection exceeds maximum range count");
        }
        let mut prev_end = 0u64;
        for r in &ranges {
            if r.start == 0 || r.start > r.end {
                return Err("slice range must satisfy 1 <= start <= end");
            }
            if prev_end > 0 && r.start <= prev_end.saturating_add(1) {
                return Err("slice ranges must be strictly increasing and non-adjacent");
            }
            prev_end = r.end;
        }
        Ok(Self { ranges })
    }

    #[must_use]
    pub fn ranges(&self) -> &[SliceRange] {
        &self.ranges
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    #[must_use]
    pub fn contains(&self, slice: u64) -> bool {
        if slice == 0 {
            return false;
        }
        let idx = self.ranges.partition_point(|r| r.end < slice);
        self.ranges
            .get(idx)
            .is_some_and(|r| slice >= r.start && slice <= r.end)
    }

    #[must_use]
    pub fn min_slice(&self) -> Option<u64> {
        self.ranges.first().map(|r| r.start)
    }

    #[must_use]
    pub fn max_slice(&self) -> Option<u64> {
        self.ranges.last().map(|r| r.end)
    }

    /// Return the smallest selected slice `>= slice`, or `None` if all selected slices are `< slice`.
    #[must_use]
    pub fn next_at_or_after(&self, slice: u64) -> Option<u64> {
        let query = slice.max(1);
        let idx = self.ranges.partition_point(|r| r.end < query);
        self.ranges.get(idx).map(|r| r.start.max(query))
    }

    /// Remove `slice` from the pending set, returning `true` if it was present.
    pub fn remove_slice(&mut self, slice: u64) -> bool {
        let idx = self.ranges.partition_point(|r| r.end < slice);
        let Some(&r) = self.ranges.get(idx) else {
            return false;
        };
        if slice < r.start || slice > r.end {
            return false;
        }
        if r.start == r.end {
            self.ranges.remove(idx);
        } else if slice == r.start {
            self.ranges[idx].start = slice + 1;
        } else if slice == r.end {
            self.ranges[idx].end = slice - 1;
        } else {
            self.ranges[idx].end = slice - 1;
            self.ranges.insert(
                idx + 1,
                SliceRange {
                    start: slice + 1,
                    end: r.end,
                },
            );
        }
        true
    }
}

impl fmt::Display for SliceSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (idx, r) in self.ranges.iter().enumerate() {
            if idx > 0 {
                f.write_str(",")?;
            }
            if r.start == r.end {
                write!(f, "{}", r.start)?;
            } else {
                write!(f, "{}-{}", r.start, r.end)?;
            }
        }
        Ok(())
    }
}

fn parse_positive_slice(token: &str) -> Result<u64, String> {
    if !token.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid slice number '{token}'"));
    }
    let val: u64 = token
        .parse()
        .map_err(|_| format!("slice number out of range: '{token}'"))?;
    if val == 0 {
        return Err("slice numbers are 1-based and must be >= 1".to_owned());
    }
    Ok(val)
}

/// Optional slice / archive selection sent by Extractor to Reader before `next_frame` (`0x08`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectSlicesRequest {
    /// Optional target `archive_uid` to pin/seek to on multi-archive media.
    pub archive_uid: Option<ArchiveUid>,
    /// Selected 1-based content slices, or `None` to request the entire archive.
    pub slices: Option<SliceSelection>,
}

const SELECT_FLAG_HAS_UID: u8 = 0x01;
const SELECT_FLAG_ALL_SLICES: u8 = 0x02;

/// Wire message type tags (`0x01..=0x08`).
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
    SelectSlices = 0x08,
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
            0x08 => Ok(Self::SelectSlices),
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

    #[must_use]
    pub fn select_slices(req: &SelectSlicesRequest) -> Self {
        let range_count = req.slices.as_ref().map_or(0usize, |s| s.ranges().len());
        let mut payload = Vec::with_capacity(37 + range_count * 16);
        let mut flags = 0u8;
        if req.archive_uid.is_some() {
            flags |= SELECT_FLAG_HAS_UID;
        }
        if req.slices.is_none() {
            flags |= SELECT_FLAG_ALL_SLICES;
        }
        payload.push(flags);
        payload.extend_from_slice(&req.archive_uid.unwrap_or([0u8; 32]));
        let count_u32 = u32::try_from(range_count).expect("<= MAX_SLICE_RANGES fits u32");
        payload.extend_from_slice(&count_u32.to_le_bytes());
        if let Some(ref sel) = req.slices {
            for r in sel.ranges() {
                payload.extend_from_slice(&r.start.to_le_bytes());
                payload.extend_from_slice(&r.end.to_le_bytes());
            }
        }
        Self {
            msg_type: MessageType::SelectSlices,
            payload,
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

/// Decode a `select_slices` (`0x08`) payload sent from Extractor to Reader.
pub fn decode_select_slices(payload: &[u8]) -> Result<SelectSlicesRequest, ProtocolError> {
    if payload.len() < 37 {
        return Err(ProtocolError::InvalidPayload {
            name: "select_slices",
            reason: "must be at least 37 bytes",
        });
    }
    let flags = payload[0];
    if (flags & !(SELECT_FLAG_HAS_UID | SELECT_FLAG_ALL_SLICES)) != 0 {
        return Err(ProtocolError::InvalidPayload {
            name: "select_slices",
            reason: "unknown flag bits set",
        });
    }
    let has_uid = (flags & SELECT_FLAG_HAS_UID) != 0;
    let all_slices = (flags & SELECT_FLAG_ALL_SLICES) != 0;
    let uid_bytes: ArchiveUid = payload[1..33].try_into().expect("32 bytes");
    let uid_is_zero = uid_bytes == [0u8; 32];
    if has_uid && uid_is_zero {
        return Err(ProtocolError::InvalidPayload {
            name: "select_slices",
            reason: "archive_uid must be non-zero when HAS_UID flag is set",
        });
    }
    if !has_uid && !uid_is_zero {
        return Err(ProtocolError::InvalidPayload {
            name: "select_slices",
            reason: "archive_uid must be zero when HAS_UID flag is clear",
        });
    }
    let range_count = usize::try_from(u32::from_le_bytes(
        payload[33..37].try_into().expect("4 bytes"),
    ))
    .expect("u32 fits in usize");
    if range_count > MAX_SLICE_RANGES {
        return Err(ProtocolError::InvalidPayload {
            name: "select_slices",
            reason: "range_count exceeds maximum 65536",
        });
    }
    let expected_len = 37usize.saturating_add(range_count.saturating_mul(16));
    if payload.len() != expected_len {
        return Err(ProtocolError::InvalidPayload {
            name: "select_slices",
            reason: "payload length does not match range_count",
        });
    }
    let slices = if all_slices {
        if !has_uid {
            return Err(ProtocolError::InvalidPayload {
                name: "select_slices",
                reason: "ALL_SLICES flag requires HAS_UID flag",
            });
        }
        if range_count != 0 {
            return Err(ProtocolError::InvalidPayload {
                name: "select_slices",
                reason: "range_count must be 0 when ALL_SLICES flag is set",
            });
        }
        None
    } else {
        let mut ranges = Vec::with_capacity(range_count);
        for i in 0..range_count {
            let off = 37 + i * 16;
            let start = u64::from_le_bytes(payload[off..off + 8].try_into().expect("8 bytes"));
            let end = u64::from_le_bytes(payload[off + 8..off + 16].try_into().expect("8 bytes"));
            ranges.push(SliceRange { start, end });
        }
        let sel = SliceSelection::from_canonical_ranges(ranges).map_err(|reason| {
            ProtocolError::InvalidPayload {
                name: "select_slices",
                reason,
            }
        })?;
        Some(sel)
    };
    Ok(SelectSlicesRequest {
        archive_uid: has_uid.then_some(uid_bytes),
        slices,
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

    #[test]
    fn slice_selection_parsing_operations_and_select_slices_wire_roundtrip() {
        let mut sel = SliceSelection::parse_spec("10-12,2,4-6,5-7,1").unwrap();
        assert_eq!(sel.to_string(), "1-2,4-7,10-12");
        assert!(sel.contains(1) && sel.contains(6) && !sel.contains(3) && !sel.contains(0));
        assert_eq!(sel.min_slice(), Some(1));
        assert_eq!(sel.max_slice(), Some(12));
        assert_eq!(sel.next_at_or_after(3), Some(4));
        assert_eq!(sel.next_at_or_after(5), Some(5));
        assert_eq!(sel.next_at_or_after(13), None);

        assert!(sel.remove_slice(5));
        assert_eq!(sel.to_string(), "1-2,4,6-7,10-12");
        assert!(!sel.remove_slice(5));

        for bad in ["", "0", "0-2", "5-3", "1,,2", ",1", "1-", "-2", "1-2-3", "abc"] {
            assert!(SliceSelection::parse_spec(bad).is_err(), "should reject '{bad}'");
        }

        let req = SelectSlicesRequest {
            archive_uid: Some([0xABu8; 32]),
            slices: Some(sel),
        };
        let mut wire = Vec::new();
        write_message(&mut wire, &Message::select_slices(&req)).unwrap();
        let all_req = SelectSlicesRequest {
            archive_uid: Some([0xCDu8; 32]),
            slices: None,
        };
        write_message(&mut wire, &Message::select_slices(&all_req)).unwrap();

        let mut cur = Cursor::new(wire);
        let m1 = read_message(&mut cur).unwrap().unwrap();
        assert_eq!(m1.msg_type, MessageType::SelectSlices);
        assert_eq!(decode_select_slices(&m1.payload).unwrap(), req);
        let m2 = read_message(&mut cur).unwrap().unwrap();
        assert_eq!(decode_select_slices(&m2.payload).unwrap(), all_req);

        // Reject malformed select_slices payloads (unknown flag, zero uid with HAS_UID,
        // ALL_SLICES without HAS_UID, and adjacent unmerged slice ranges).
        let mut bad_flag = m1.payload.clone();
        bad_flag[0] |= 0x80;
        assert!(decode_select_slices(&bad_flag).is_err());
        let mut zero_uid = m2.payload.clone();
        zero_uid[1..33].fill(0);
        assert!(decode_select_slices(&zero_uid).is_err());
        let mut all_without_uid = vec![0u8; 37];
        all_without_uid[0] = 0x02; // ALL_SLICES=1, HAS_UID=0
        assert!(decode_select_slices(&all_without_uid).is_err());
        let mut adjacent = vec![0u8; 37 + 32];
        adjacent[33..37].copy_from_slice(&2u32.to_le_bytes());
        adjacent[37..45].copy_from_slice(&1u64.to_le_bytes());
        adjacent[45..53].copy_from_slice(&2u64.to_le_bytes());
        adjacent[53..61].copy_from_slice(&3u64.to_le_bytes());
        adjacent[61..69].copy_from_slice(&3u64.to_le_bytes());
        assert!(decode_select_slices(&adjacent).is_err());
    }
}
