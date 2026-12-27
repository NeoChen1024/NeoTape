//! Resume state file codec (`.resume`) and streaming file BLAKE3 helper.

use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;

use thiserror::Error;

use crate::common::{
    CREATED_UTC_UNSPECIFIED, hex_decode_fixed, hex_encode, is_lower_hex, parse_u64_range,
};
use crate::format::{
    ARCHIVE_UID_SIZE, ArchiveUid, HASH_SIZE, Hash, KEY_ID_SIZE, KeyId, MAX_BLOCK_SIZE_KIB,
    MIN_BLOCK_SIZE_KIB, PayloadKind, encode_archive_name, validate_archive_uid,
};

/// Mandatory first record of every Resume v1 file.
pub const RESUME_VERSION_HEADER: &[u8] = b"/neotape-resume/1";

/// Archive identity fields a resumed run must match verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeHeader {
    pub archive_uid: ArchiveUid,
    pub base_archive_uid: ArchiveUid,
    pub payload_kind: PayloadKind,
    pub block_size_kib: u16,
    pub created_utc: i64,
    pub sign_key_id: Option<KeyId>,
    pub plan_blake3: Option<Hash>,
    pub archive_name: String,
}

/// Acknowledged start of a slice and cumulative logical state immediately before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResumePoint {
    pub slice: u64,
    pub global_seq: u64,
    pub volume: u64,
    pub content_bytes: u64,
    pub archive_digest: Hash,
}

/// Complete parsed state of a `.resume` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeState {
    pub header: ResumeHeader,
    /// Effective slice checkpoints in strictly increasing slice order.
    pub points: Vec<ResumePoint>,
    /// Global sequence number of acknowledged `archive_end`, once complete.
    pub archive_end: Option<u64>,
    /// Byte length of the leading run of complete records.
    pub valid_size: u64,
}

/// Errors produced when reading or encoding `.resume` state files.
#[derive(Debug, Error)]
pub enum ResumeError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid resume record: {0}")]
    Invalid(String),
}

/// Encode a `ResumeHeader` into NUL+LF terminated records.
pub fn encode_resume_header(header: &ResumeHeader) -> Result<Vec<u8>, ResumeError> {
    validate_archive_uid(&header.archive_uid, &header.base_archive_uid)
        .map_err(|e| ResumeError::Invalid(e.to_string()))?;
    encode_archive_name(&header.archive_name).map_err(|e| ResumeError::Invalid(e.to_string()))?;
    if !(MIN_BLOCK_SIZE_KIB..=MAX_BLOCK_SIZE_KIB).contains(&header.block_size_kib) {
        return Err(ResumeError::Invalid(format!(
            "block_size_kib {} out of range",
            header.block_size_kib
        )));
    }
    let mut out = Vec::new();
    out.extend_from_slice(RESUME_VERSION_HEADER);
    out.extend_from_slice(b"\0\n");
    let mut push_kv = |k: &str, v: &str| {
        out.extend_from_slice(b"/header/");
        out.extend_from_slice(k.as_bytes());
        out.push(b'/');
        out.extend_from_slice(v.as_bytes());
        out.extend_from_slice(b"\0\n");
    };
    push_kv("archive_uid", &hex_encode(&header.archive_uid));
    if header.base_archive_uid != [0u8; ARCHIVE_UID_SIZE] {
        push_kv("base_archive_uid", &hex_encode(&header.base_archive_uid));
    }
    push_kv(
        "payload_kind",
        match header.payload_kind {
            PayloadKind::Raw => "raw",
            PayloadKind::Pax => "pax",
        },
    );
    push_kv("block_size_kib", &header.block_size_kib.to_string());
    if header.created_utc != CREATED_UTC_UNSPECIFIED {
        push_kv("created_utc", &header.created_utc.to_string());
    }
    if let Some(kid) = header.sign_key_id {
        push_kv("sign_key_id", &hex_encode(&kid));
    }
    if let Some(plan_hash) = header.plan_blake3 {
        push_kv("plan_blake3", &hex_encode(&plan_hash));
    }
    if !header.archive_name.is_empty() {
        push_kv("archive_name", &header.archive_name);
    }
    Ok(out)
}

/// Encode one slice checkpoint record.
#[must_use]
pub fn encode_resume_point(point: &ResumePoint) -> Vec<u8> {
    format!(
        "/slice/{}/{}/{}/{}/{}\0\n",
        point.slice,
        point.global_seq,
        point.volume,
        point.content_bytes,
        hex_encode(&point.archive_digest)
    )
    .into_bytes()
}

/// Encode an `archive_end` completion record.
#[must_use]
pub fn encode_resume_archive_end(global_seq: u64) -> Vec<u8> {
    format!("/archive_end/{global_seq}\0\n").into_bytes()
}

#[derive(Default)]
struct ResumeHeaderBuilder {
    archive_uid: Option<ArchiveUid>,
    base_archive_uid: ArchiveUid,
    payload_kind: Option<PayloadKind>,
    block_size_kib: Option<u16>,
    created_utc: i64,
    sign_key_id: Option<KeyId>,
    plan_blake3: Option<Hash>,
    archive_name: String,
}

impl ResumeHeaderBuilder {
    fn new() -> Self {
        Self {
            created_utc: CREATED_UTC_UNSPECIFIED,
            ..Self::default()
        }
    }

    fn apply_kv(&mut self, key: &str, val: &str) -> Result<(), ResumeError> {
        match key {
            "archive_uid" => {
                self.archive_uid = Some(
                    hex_decode_fixed::<ARCHIVE_UID_SIZE>(val, "archive_uid")
                        .map_err(|e| ResumeError::Invalid(e.to_string()))?,
                );
            }
            "base_archive_uid" => {
                self.base_archive_uid =
                    hex_decode_fixed::<ARCHIVE_UID_SIZE>(val, "base_archive_uid")
                        .map_err(|e| ResumeError::Invalid(e.to_string()))?;
            }
            "payload_kind" => {
                self.payload_kind = Some(match val {
                    "raw" => PayloadKind::Raw,
                    "pax" => PayloadKind::Pax,
                    other => {
                        return Err(ResumeError::Invalid(format!(
                            "invalid payload_kind '{other}'"
                        )));
                    }
                });
            }
            "block_size_kib" => {
                let v = parse_u64_range(
                    val,
                    "block_size_kib",
                    u64::from(MIN_BLOCK_SIZE_KIB),
                    u64::from(MAX_BLOCK_SIZE_KIB),
                )
                .map_err(|e| ResumeError::Invalid(e.to_string()))?;
                self.block_size_kib = Some(u16::try_from(v).expect("range fits in u16"));
            }
            "created_utc" => {
                let sec: i64 = val
                    .parse()
                    .map_err(|_| ResumeError::Invalid("invalid created_utc".to_owned()))?;
                if sec == CREATED_UTC_UNSPECIFIED {
                    return Err(ResumeError::Invalid(
                        "created_utc sentinel must be omitted".to_owned(),
                    ));
                }
                self.created_utc = sec;
            }
            "sign_key_id" => {
                self.sign_key_id = Some(
                    hex_decode_fixed::<KEY_ID_SIZE>(val, "sign_key_id")
                        .map_err(|e| ResumeError::Invalid(e.to_string()))?,
                );
            }
            "plan_blake3" => {
                self.plan_blake3 = Some(
                    hex_decode_fixed::<HASH_SIZE>(val, "plan_blake3")
                        .map_err(|e| ResumeError::Invalid(e.to_string()))?,
                );
            }
            "archive_name" => {
                encode_archive_name(val).map_err(|e| ResumeError::Invalid(e.to_string()))?;
                val.clone_into(&mut self.archive_name);
            }
            other => {
                return Err(ResumeError::Invalid(format!(
                    "unknown resume header key '{other}'"
                )));
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<ResumeHeader, ResumeError> {
        let uid = self
            .archive_uid
            .ok_or_else(|| ResumeError::Invalid("missing archive_uid header".to_owned()))?;
        validate_archive_uid(&uid, &self.base_archive_uid)
            .map_err(|e| ResumeError::Invalid(e.to_string()))?;
        Ok(ResumeHeader {
            archive_uid: uid,
            base_archive_uid: self.base_archive_uid,
            payload_kind: self
                .payload_kind
                .ok_or_else(|| ResumeError::Invalid("missing payload_kind header".to_owned()))?,
            block_size_kib: self
                .block_size_kib
                .ok_or_else(|| ResumeError::Invalid("missing block_size_kib header".to_owned()))?,
            created_utc: self.created_utc,
            sign_key_id: self.sign_key_id,
            plan_blake3: self.plan_blake3,
            archive_name: self.archive_name,
        })
    }
}

fn parse_slice_point(rest: &str) -> Result<ResumePoint, ResumeError> {
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.len() != 5 {
        return Err(ResumeError::Invalid(
            "/slice/ record must have 5 fields".to_owned(),
        ));
    }
    let slice = parse_u64_range(parts[0], "slice", 1, u64::MAX)
        .map_err(|e| ResumeError::Invalid(e.to_string()))?;
    let global_seq = parse_u64_range(parts[1], "global_seq", 1, u64::MAX)
        .map_err(|e| ResumeError::Invalid(e.to_string()))?;
    let volume = parse_u64_range(parts[2], "volume", 0, u64::MAX)
        .map_err(|e| ResumeError::Invalid(e.to_string()))?;
    let content_bytes = parse_u64_range(parts[3], "content_bytes", 0, u64::MAX)
        .map_err(|e| ResumeError::Invalid(e.to_string()))?;
    if !is_lower_hex(parts[4], 64) {
        return Err(ResumeError::Invalid(
            "invalid archive_digest hex in /slice/".to_owned(),
        ));
    }
    let archive_digest = hex_decode_fixed::<HASH_SIZE>(parts[4], "archive_digest")
        .map_err(|e| ResumeError::Invalid(e.to_string()))?;
    Ok(ResumePoint {
        slice,
        global_seq,
        volume,
        content_bytes,
        archive_digest,
    })
}

/// Parse `.resume` state bytes (ignoring an incomplete trailing record after a crash,
/// reporting the complete prefix length in `ResumeState::valid_size`).
pub fn parse_resume_bytes(data: &[u8]) -> Result<ResumeState, ResumeError> {
    let mut offset = 0usize;
    let mut saw_version = false;
    let mut header_builder = ResumeHeaderBuilder::new();
    let mut in_body = false;
    let mut points: Vec<ResumePoint> = Vec::new();
    let mut archive_end: Option<u64> = None;

    while offset < data.len() {
        let Some(rel_nul) = data[offset..].iter().position(|&b| b == 0) else {
            break;
        };
        let nul_pos = offset + rel_nul;
        if nul_pos + 1 >= data.len() || data[nul_pos + 1] != b'\n' {
            break;
        }
        let rec = &data[offset..nul_pos];
        offset = nul_pos + 2;

        if !saw_version {
            if rec != RESUME_VERSION_HEADER {
                return Err(ResumeError::Invalid(
                    "missing or invalid resume version header (expected /neotape-resume/1)"
                        .to_owned(),
                ));
            }
            saw_version = true;
            continue;
        }

        let rec_str = std::str::from_utf8(rec)
            .map_err(|_| ResumeError::Invalid("non-UTF-8 resume record".to_owned()))?;

        if let Some(rest) = rec_str.strip_prefix("/header/") {
            if in_body {
                return Err(ResumeError::Invalid(
                    "header record after slice/archive_end record".to_owned(),
                ));
            }
            let (key, val) = rest
                .split_once('/')
                .ok_or_else(|| ResumeError::Invalid("malformed /header/ record".to_owned()))?;
            header_builder.apply_kv(key, val)?;
        } else if let Some(rest) = rec_str.strip_prefix("/slice/") {
            if archive_end.is_some() {
                return Err(ResumeError::Invalid(
                    "slice record after /archive_end/".to_owned(),
                ));
            }
            in_body = true;
            let point = parse_slice_point(rest)?;
            while points.last().is_some_and(|p| p.slice >= point.slice) {
                points.pop();
            }
            points.push(point);
        } else if let Some(rest) = rec_str.strip_prefix("/archive_end/") {
            if archive_end.is_some() {
                return Err(ResumeError::Invalid(
                    "duplicate /archive_end/ record".to_owned(),
                ));
            }
            in_body = true;
            let gseq = parse_u64_range(rest, "archive_end", 1, u64::MAX)
                .map_err(|e| ResumeError::Invalid(e.to_string()))?;
            archive_end = Some(gseq);
        } else {
            return Err(ResumeError::Invalid(format!(
                "unknown resume record '{rec_str}'"
            )));
        }
    }

    if !saw_version {
        return Err(ResumeError::Invalid(
            "missing /neotape-resume/1 version header".to_owned(),
        ));
    }

    Ok(ResumeState {
        header: header_builder.finish()?,
        points,
        archive_end,
        valid_size: u64::try_from(offset).expect("usize fits in u64"),
    })
}

/// Read and parse a `.resume` file from disk.
pub fn read_resume_file(path: &Path) -> Result<ResumeState, ResumeError> {
    let data = std::fs::read(path)?;
    parse_resume_bytes(&data)
}

/// Compute the BLAKE3 digest of a file using streaming reads.
pub fn blake3_file(path: &Path) -> Result<Hash, io::Error> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(*hasher.finalize().as_bytes())
}

/// Compute the 64-character lowercase hexadecimal BLAKE3 digest of a file.
pub fn blake3_file_hex(path: &Path) -> Result<String, io::Error> {
    Ok(hex_encode(&blake3_file(path)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_round_trip_truncates_partial_tail_and_supersedes_slices() {
        let header = ResumeHeader {
            archive_uid: [0x11u8; 32],
            base_archive_uid: [0u8; 32],
            payload_kind: PayloadKind::Pax,
            block_size_kib: 256,
            created_utc: 1_718_400_000,
            sign_key_id: Some([0x22u8; 8]),
            plan_blake3: Some([0x33u8; 32]),
            archive_name: "home-backup".to_owned(),
        };
        let mut raw = encode_resume_header(&header).unwrap();
        let p1 = ResumePoint {
            slice: 1,
            global_seq: 2,
            volume: 1,
            content_bytes: 0,
            archive_digest: [0x12u8; 32],
        };
        let p2 = ResumePoint {
            slice: 2,
            global_seq: 50,
            volume: 1,
            content_bytes: 1_000_000,
            archive_digest: [0x44u8; 32],
        };
        let p2_retry = ResumePoint {
            slice: 2,
            global_seq: 50,
            volume: 2,
            content_bytes: 1_000_000,
            archive_digest: [0x44u8; 32],
        };
        raw.extend_from_slice(&encode_resume_point(&p1));
        raw.extend_from_slice(&encode_resume_point(&p2));
        raw.extend_from_slice(&encode_resume_point(&p2_retry));
        let valid_len = raw.len() as u64;
        // Simulate a crash mid-record at tail.
        raw.extend_from_slice(b"/slice/3/100/");

        let parsed = parse_resume_bytes(&raw).unwrap();
        assert_eq!(parsed.header, header);
        assert_eq!(parsed.points, vec![p1, p2_retry]);
        assert_eq!(parsed.archive_end, None);
        assert_eq!(parsed.valid_size, valid_len);

        // Slice 0 and missing version header must be rejected.
        let mut bad_zero = encode_resume_header(&header).unwrap();
        bad_zero.extend_from_slice(
            b"/slice/0/1/1/0/0000000000000000000000000000000000000000000000000000000000000000\0\n",
        );
        assert!(parse_resume_bytes(&bad_zero).is_err());
        assert!(parse_resume_bytes(b"/header/archive_uid/11\0\n").is_err());
    }
}
