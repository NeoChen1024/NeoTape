//! NeoTape `header_version = 1` 512-byte Frame Header codec, `archive_uid` derivation,
//! and single-pass BLAKE3 frame hashing.

use thiserror::Error;

use crate::common::CREATED_UTC_UNSPECIFIED;

/// Fixed 8-byte frame magic (`NeoTape\0`).
pub const MAGIC: [u8; 8] = *b"NeoTape\0";
/// Active fixed header layout version (`2` is reserved for future PQC signatures).
pub const HEADER_VERSION: u8 = 1;
/// Exact size of the fixed Frame Header in bytes.
pub const FIXED_HEADER_SIZE: usize = 512;
/// Exact size of the archive-constant header prefix (`0..160`).
pub const ARCHIVE_PREFIX_SIZE: usize = 160;
/// Minimum allowed `volume_block_size_kib` (4 KiB).
pub const MIN_BLOCK_SIZE_KIB: u16 = 4;
/// Maximum allowed `volume_block_size_kib` (8 MiB).
pub const MAX_BLOCK_SIZE_KIB: u16 = 8192;
/// Minimum allowed NeoTape record size in bytes (4 KiB).
pub const MIN_BLOCK_SIZE: usize = (MIN_BLOCK_SIZE_KIB as usize) * 1024;
/// Maximum allowed NeoTape record size in bytes (8 MiB).
pub const MAX_BLOCK_SIZE: usize = (MAX_BLOCK_SIZE_KIB as usize) * 1024;

pub const ARCHIVE_NAME_SIZE: usize = 64;
pub const ARCHIVE_UID_SIZE: usize = 32;
pub const SIDEBAND_SIZE: usize = 128;
pub const SIGNATURE_SIZE: usize = 72;
pub const KEY_ID_SIZE: usize = 8;
pub const ED25519_SIG_SIZE: usize = 64;
pub const HASH_SIZE: usize = 32;

/// Domain separation strings (each includes its trailing NUL byte).
pub const DOMAIN_UID: &[u8; 12] = b"NeoTape-uid\0";
pub const DOMAIN_VOL: &[u8; 12] = b"NeoTape-vol\0";
pub const DOMAIN_CHAIN: &[u8; 14] = b"NeoTape-chain\0";
pub const DOMAIN_FRAME: &[u8; 14] = b"NeoTape-frame\0";
pub const DOMAIN_AUTH: &[u8; 13] = b"NeoTape-auth\0";

/// Frame flag bits (`flags` at offset `184..192`).
pub const FLAG_END: u64 = 1 << 0;
pub const FLAG_SIGNED: u64 = 1 << 1;
pub const FLAG_SIDEBAND: u64 = 1 << 2;
pub const KNOWN_FLAGS_MASK: u64 = FLAG_END | FLAG_SIGNED | FLAG_SIDEBAND;

// Exact field byte offsets per docs/spec/02-frame-header.md.
const OFF_MAGIC: usize = 0;
const OFF_HEADER_VERSION: usize = 8;
const OFF_PAYLOAD_KIND: usize = 9;
const OFF_BLOCK_SIZE_KIB: usize = 10;
const OFF_ARCHIVE_RESERVED0: usize = 12;
const OFF_ARCHIVE_NAME: usize = 16;
const OFF_ARCHIVE_UID: usize = 80;
const OFF_BASE_ARCHIVE_UID: usize = 112;
const OFF_CREATED_UTC: usize = 144;
const OFF_ARCHIVE_RESERVED1: usize = 152;
const OFF_VOLUME_SEQ_NUM: usize = 160;
const OFF_SLICE_SEQ_NUM: usize = 168;
const OFF_CHANNEL_TYPE: usize = 176;
const OFF_FRAME_RESERVED0: usize = 177;
const OFF_FRAME_PAYLOAD_SIZE: usize = 180;
const OFF_FLAGS: usize = 184;
const OFF_GLOBAL_FRAME_SEQ_NUM: usize = 192;
const OFF_CHANNEL_FRAME_SEQ_NUM: usize = 200;
const OFF_RESERVED: usize = 208;
const OFF_SIDEBAND: usize = 280;
const OFF_SIGNATURE: usize = 408;
const OFF_FRAME_HASH: usize = 480;

pub type Hash = [u8; HASH_SIZE];
pub type ArchiveUid = [u8; ARCHIVE_UID_SIZE];
pub type KeyId = [u8; KEY_ID_SIZE];
pub type SignatureBytes = [u8; SIGNATURE_SIZE];
pub type SidebandBytes = [u8; SIDEBAND_SIZE];
pub type HeaderBytes = [u8; FIXED_HEADER_SIZE];
pub type ArchivePrefix = [u8; ARCHIVE_PREFIX_SIZE];

/// Content stream format stored in `ch_content` (`payload_kind` at offset `9`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PayloadKind {
    Raw = 1,
    Pax = 2,
}

impl TryFrom<u8> for PayloadKind {
    type Error = FormatError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Raw),
            2 => Ok(Self::Pax),
            other => Err(FormatError::InvalidPayloadKind(other)),
        }
    }
}

/// Frame role (`channel_type` at offset `176`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ChannelType {
    Content = 1,
    Catalog = 2,
    ArchiveEnd = 255,
}

impl TryFrom<u8> for ChannelType {
    type Error = FormatError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Content),
            2 => Ok(Self::Catalog),
            255 => Ok(Self::ArchiveEnd),
            other => Err(FormatError::InvalidChannelType(other)),
        }
    }
}

/// Archive-level summary stored in `archive_end`'s 128-byte `sideband_data`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveEndSideband {
    pub total_slices: u64,
    pub total_content_bytes: u64,
    pub archive_digest: Hash,
}

impl ArchiveEndSideband {
    #[must_use]
    pub fn encode(&self) -> SidebandBytes {
        let mut out = [0u8; SIDEBAND_SIZE];
        out[0..8].copy_from_slice(&self.total_slices.to_le_bytes());
        out[8..16].copy_from_slice(&self.total_content_bytes.to_le_bytes());
        out[16..48].copy_from_slice(&self.archive_digest);
        out
    }

    pub fn decode(bytes: &SidebandBytes) -> Result<Self, FormatError> {
        if bytes[48..128].iter().any(|&b| b != 0) {
            return Err(FormatError::NonZeroSidebandReserved);
        }
        let total_slices = u64::from_le_bytes(bytes[0..8].try_into().expect("8 bytes"));
        let total_content_bytes = u64::from_le_bytes(bytes[8..16].try_into().expect("8 bytes"));
        let archive_digest: Hash = bytes[16..48].try_into().expect("32 bytes");
        Ok(Self {
            total_slices,
            total_content_bytes,
            archive_digest,
        })
    }
}

/// Parsed 512-byte NeoTape Frame Header (`header_version = 1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameHeader {
    pub payload_kind: PayloadKind,
    pub volume_block_size_kib: u16,
    pub archive_name: String,
    pub archive_uid: ArchiveUid,
    pub base_archive_uid: ArchiveUid,
    pub created_utc: i64,
    pub volume_seq_num: u64,
    pub slice_seq_num: u64,
    pub channel_type: ChannelType,
    pub frame_payload_size: u32,
    pub flags: u64,
    pub global_frame_seq_num: u64,
    pub channel_frame_seq_num: u64,
    pub sideband_data: SidebandBytes,
    pub signature: SignatureBytes,
    pub frame_hash: Hash,
}

impl FrameHeader {
    /// Decoded NeoTape record size in bytes (`volume_block_size_kib * 1024`).
    #[must_use]
    pub fn record_size(&self) -> usize {
        usize::from(self.volume_block_size_kib) * 1024
    }

    /// Maximum payload capacity per record (`record_size() - 512`).
    #[must_use]
    pub fn max_payload_size(&self) -> usize {
        self.record_size() - FIXED_HEADER_SIZE
    }

    #[must_use]
    pub fn is_end(&self) -> bool {
        (self.flags & FLAG_END) != 0
    }

    #[must_use]
    pub fn is_signed(&self) -> bool {
        (self.flags & FLAG_SIGNED) != 0
    }

    #[must_use]
    pub fn has_sideband(&self) -> bool {
        (self.flags & FLAG_SIDEBAND) != 0
    }

    #[must_use]
    pub fn has_base_archive(&self) -> bool {
        self.base_archive_uid != [0u8; ARCHIVE_UID_SIZE]
    }
}

/// Errors produced during Frame Header encoding, decoding, or integrity checks.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum FormatError {
    #[error("buffer too short for 512-byte frame header ({0} bytes)")]
    HeaderTooShort(usize),
    #[error("invalid NeoTape magic")]
    InvalidMagic,
    #[error("unsupported header_version {0}")]
    UnsupportedHeaderVersion(u8),
    #[error("invalid payload_kind {0}")]
    InvalidPayloadKind(u8),
    #[error("volume_block_size_kib {0} out of range (4..=8192)")]
    InvalidBlockSizeKib(u16),
    #[error("non-zero reserved bytes in {0}")]
    NonZeroReserved(&'static str),
    #[error("archive_name exceeds 63 UTF-8 bytes ({0} bytes)")]
    ArchiveNameTooLong(usize),
    #[error("archive_name contains an interior NUL byte")]
    ArchiveNameInteriorNul,
    #[error("archive_name missing trailing NUL terminator")]
    ArchiveNameMissingNul,
    #[error("non-zero bytes after NUL terminator in archive_name")]
    ArchiveNameNonZeroPadding,
    #[error("archive_name is not valid UTF-8")]
    ArchiveNameInvalidUtf8,
    #[error("archive_uid must not be all zero")]
    ZeroArchiveUid,
    #[error("base_archive_uid must not equal archive_uid")]
    BaseEqualsArchiveUid,
    #[error("invalid channel_type {0}")]
    InvalidChannelType(u8),
    #[error("global_frame_seq_num must be >= 1")]
    ZeroGlobalFrameSeqNum,
    #[error("invalid sequence field for channel: {0}")]
    InvalidSequenceForChannel(&'static str),
    #[error("frame_payload_size {actual} exceeds record capacity {max}")]
    PayloadSizeOverflow { actual: usize, max: usize },
    #[error("non-END slice frame has short payload ({actual} < {expected})")]
    ShortNonEndFrame { actual: usize, expected: usize },
    #[error("reserved flag bits set: 0x{0:016x}")]
    ReservedFlagsSet(u64),
    #[error("invalid SIDEBAND flag or non-zero sideband_data for channel {0:?}")]
    InvalidSidebandForChannel(ChannelType),
    #[error("non-zero bytes in archive_end _sideband_reserved")]
    NonZeroSidebandReserved,
    #[error("invalid archive_end control field: {0}")]
    InvalidArchiveEnd(&'static str),
    #[error("non-zero signature bytes without SIGNED flag")]
    SignatureWithoutFlag,
    #[error("SIGNED flag set with all-zero signature bytes")]
    SignedFlagWithZeroSignature,
    #[error("record size {actual} does not match decoded block size {expected}")]
    RecordSizeMismatch { actual: usize, expected: usize },
    #[error("non-zero payload padding bytes after frame_payload_size")]
    NonZeroPayloadPadding,
    #[error("frame_hash mismatch")]
    FrameHashMismatch,
    #[error("CSPRNG failure: {0}")]
    RandomFailed(String),
}

/// Encode `archive_name` into the fixed 64-byte NUL-terminated `nt_name` field.
pub fn encode_archive_name(name: &str) -> Result<[u8; ARCHIVE_NAME_SIZE], FormatError> {
    let bytes = name.as_bytes();
    if bytes.len() >= ARCHIVE_NAME_SIZE {
        return Err(FormatError::ArchiveNameTooLong(bytes.len()));
    }
    if bytes.contains(&0) {
        return Err(FormatError::ArchiveNameInteriorNul);
    }
    let mut out = [0u8; ARCHIVE_NAME_SIZE];
    out[..bytes.len()].copy_from_slice(bytes);
    Ok(out)
}

fn decode_archive_name(raw: &[u8; ARCHIVE_NAME_SIZE]) -> Result<String, FormatError> {
    if raw[ARCHIVE_NAME_SIZE - 1] != 0 {
        return Err(FormatError::ArchiveNameMissingNul);
    }
    let nul_pos = raw
        .iter()
        .position(|&b| b == 0)
        .expect("last byte is already verified NUL");
    if raw[nul_pos + 1..].iter().any(|&b| b != 0) {
        return Err(FormatError::ArchiveNameNonZeroPadding);
    }
    let text = std::str::from_utf8(&raw[..nul_pos]).map_err(|_| FormatError::ArchiveNameInvalidUtf8)?;
    Ok(text.to_owned())
}

/// Validate block size KiB bounds (`4..=8192`).
pub fn validate_block_size_kib(kib: u16) -> Result<usize, FormatError> {
    if !(MIN_BLOCK_SIZE_KIB..=MAX_BLOCK_SIZE_KIB).contains(&kib) {
        return Err(FormatError::InvalidBlockSizeKib(kib));
    }
    Ok(usize::from(kib) * 1024)
}

/// Derive a 32-byte `archive_uid` using the standard BLAKE3 fixed-width preimage.
pub fn derive_archive_uid(
    payload_kind: PayloadKind,
    volume_block_size_kib: u16,
    archive_name: &str,
    base_archive_uid: &ArchiveUid,
    created_utc: i64,
    salt: &[u8],
) -> Result<ArchiveUid, FormatError> {
    let _ = validate_block_size_kib(volume_block_size_kib)?;
    let name_bytes = encode_archive_name(archive_name)?;

    let mut hasher = blake3::Hasher::new();
    hasher.update(DOMAIN_UID);
    hasher.update(&[payload_kind as u8]);
    hasher.update(&volume_block_size_kib.to_le_bytes());
    hasher.update(&name_bytes);
    hasher.update(base_archive_uid);
    hasher.update(&created_utc.to_le_bytes());
    let salt_len = u64::try_from(salt.len()).expect("usize fits in u64");
    hasher.update(&salt_len.to_le_bytes());
    hasher.update(salt);
    let uid: ArchiveUid = *hasher.finalize().as_bytes();
    validate_archive_uid(&uid, base_archive_uid)?;
    Ok(uid)
}

/// Derive a random 32-byte `archive_uid` using 32 bytes from the OS CSPRNG as salt.
pub fn derive_random_archive_uid(
    payload_kind: PayloadKind,
    volume_block_size_kib: u16,
    archive_name: &str,
    base_archive_uid: &ArchiveUid,
    created_utc: i64,
) -> Result<ArchiveUid, FormatError> {
    let mut salt = [0u8; 32];
    getrandom::fill(&mut salt).map_err(|e| FormatError::RandomFailed(e.to_string()))?;
    derive_archive_uid(
        payload_kind,
        volume_block_size_kib,
        archive_name,
        base_archive_uid,
        created_utc,
        &salt,
    )
}

/// Validate that `archive_uid` is non-zero and distinct from `base_archive_uid`.
pub fn validate_archive_uid(
    archive_uid: &ArchiveUid,
    base_archive_uid: &ArchiveUid,
) -> Result<(), FormatError> {
    if *archive_uid == [0u8; ARCHIVE_UID_SIZE] {
        return Err(FormatError::ZeroArchiveUid);
    }
    if archive_uid == base_archive_uid {
        return Err(FormatError::BaseEqualsArchiveUid);
    }
    Ok(())
}

fn validate_header_semantics(header: &FrameHeader) -> Result<(), FormatError> {
    let rec_size = validate_block_size_kib(header.volume_block_size_kib)?;
    validate_archive_uid(&header.archive_uid, &header.base_archive_uid)?;
    let _ = encode_archive_name(&header.archive_name)?;

    if (header.flags & !KNOWN_FLAGS_MASK) != 0 {
        return Err(FormatError::ReservedFlagsSet(
            header.flags & !KNOWN_FLAGS_MASK,
        ));
    }

    if header.global_frame_seq_num == 0 {
        return Err(FormatError::ZeroGlobalFrameSeqNum);
    }

    let payload_len = usize::try_from(header.frame_payload_size).expect("u32 fits in usize");
    let max_payload = rec_size - FIXED_HEADER_SIZE;
    if payload_len > max_payload {
        return Err(FormatError::PayloadSizeOverflow {
            actual: payload_len,
            max: max_payload,
        });
    }

    match header.channel_type {
        ChannelType::Content => {
            if header.slice_seq_num == 0 {
                return Err(FormatError::InvalidSequenceForChannel(
                    "ch_content slice_seq_num must be >= 1",
                ));
            }
            if header.channel_frame_seq_num == 0 {
                return Err(FormatError::InvalidSequenceForChannel(
                    "ch_content channel_frame_seq_num must be >= 1",
                ));
            }
            if !header.is_end() && payload_len != max_payload {
                return Err(FormatError::ShortNonEndFrame {
                    actual: payload_len,
                    expected: max_payload,
                });
            }
            if header.has_sideband() || header.sideband_data.iter().any(|&b| b != 0) {
                return Err(FormatError::InvalidSidebandForChannel(ChannelType::Content));
            }
        }
        ChannelType::Catalog => {
            if header.slice_seq_num != 0 {
                return Err(FormatError::InvalidSequenceForChannel(
                    "ch_catalog slice_seq_num must be 0",
                ));
            }
            if header.channel_frame_seq_num == 0 {
                return Err(FormatError::InvalidSequenceForChannel(
                    "ch_catalog channel_frame_seq_num must be >= 1",
                ));
            }
            if !header.is_end() && payload_len != max_payload {
                return Err(FormatError::ShortNonEndFrame {
                    actual: payload_len,
                    expected: max_payload,
                });
            }
            if header.has_sideband() || header.sideband_data.iter().any(|&b| b != 0) {
                return Err(FormatError::InvalidSidebandForChannel(ChannelType::Catalog));
            }
        }
        ChannelType::ArchiveEnd => {
            if !header.is_end() {
                return Err(FormatError::InvalidArchiveEnd("END flag must be 1"));
            }
            if !header.has_sideband() {
                return Err(FormatError::InvalidSidebandForChannel(
                    ChannelType::ArchiveEnd,
                ));
            }
            if header.slice_seq_num != 0 {
                return Err(FormatError::InvalidArchiveEnd("slice_seq_num must be 0"));
            }
            if header.channel_frame_seq_num != 0 {
                return Err(FormatError::InvalidArchiveEnd(
                    "channel_frame_seq_num must be 0",
                ));
            }
            if header.frame_payload_size != 0 {
                return Err(FormatError::InvalidArchiveEnd(
                    "frame_payload_size must be 0",
                ));
            }
            let _ = ArchiveEndSideband::decode(&header.sideband_data)?;
        }
    }

    let sig_nonzero = header.signature.iter().any(|&b| b != 0);
    if !header.is_signed() && sig_nonzero {
        return Err(FormatError::SignatureWithoutFlag);
    }
    if header.is_signed() && !sig_nonzero {
        return Err(FormatError::SignedFlagWithZeroSignature);
    }

    Ok(())
}

/// Encode a `FrameHeader` into its exact 512-byte on-wire representation.
///
/// Note: when preparing an unsigned-then-signed record via [`finalize_record`], pass
/// `allow_zero_sig = true` via [`encode_header_for_signing`] or fill `signature` first.
pub fn encode_header(header: &FrameHeader) -> Result<HeaderBytes, FormatError> {
    validate_header_semantics(header)?;
    encode_header_raw(header)
}

fn encode_header_raw(header: &FrameHeader) -> Result<HeaderBytes, FormatError> {
    let name_bytes = encode_archive_name(&header.archive_name)?;
    let mut out = [0u8; FIXED_HEADER_SIZE];
    out[OFF_MAGIC..OFF_MAGIC + 8].copy_from_slice(&MAGIC);
    out[OFF_HEADER_VERSION] = HEADER_VERSION;
    out[OFF_PAYLOAD_KIND] = header.payload_kind as u8;
    out[OFF_BLOCK_SIZE_KIB..OFF_BLOCK_SIZE_KIB + 2]
        .copy_from_slice(&header.volume_block_size_kib.to_le_bytes());
    out[OFF_ARCHIVE_NAME..OFF_ARCHIVE_NAME + ARCHIVE_NAME_SIZE].copy_from_slice(&name_bytes);
    out[OFF_ARCHIVE_UID..OFF_ARCHIVE_UID + ARCHIVE_UID_SIZE].copy_from_slice(&header.archive_uid);
    out[OFF_BASE_ARCHIVE_UID..OFF_BASE_ARCHIVE_UID + ARCHIVE_UID_SIZE]
        .copy_from_slice(&header.base_archive_uid);
    out[OFF_CREATED_UTC..OFF_CREATED_UTC + 8].copy_from_slice(&header.created_utc.to_le_bytes());
    out[OFF_VOLUME_SEQ_NUM..OFF_VOLUME_SEQ_NUM + 8]
        .copy_from_slice(&header.volume_seq_num.to_le_bytes());
    out[OFF_SLICE_SEQ_NUM..OFF_SLICE_SEQ_NUM + 8]
        .copy_from_slice(&header.slice_seq_num.to_le_bytes());
    out[OFF_CHANNEL_TYPE] = header.channel_type as u8;
    out[OFF_FRAME_PAYLOAD_SIZE..OFF_FRAME_PAYLOAD_SIZE + 4]
        .copy_from_slice(&header.frame_payload_size.to_le_bytes());
    out[OFF_FLAGS..OFF_FLAGS + 8].copy_from_slice(&header.flags.to_le_bytes());
    out[OFF_GLOBAL_FRAME_SEQ_NUM..OFF_GLOBAL_FRAME_SEQ_NUM + 8]
        .copy_from_slice(&header.global_frame_seq_num.to_le_bytes());
    out[OFF_CHANNEL_FRAME_SEQ_NUM..OFF_CHANNEL_FRAME_SEQ_NUM + 8]
        .copy_from_slice(&header.channel_frame_seq_num.to_le_bytes());
    out[OFF_SIDEBAND..OFF_SIDEBAND + SIDEBAND_SIZE].copy_from_slice(&header.sideband_data);
    out[OFF_SIGNATURE..OFF_SIGNATURE + SIGNATURE_SIZE].copy_from_slice(&header.signature);
    out[OFF_FRAME_HASH..OFF_FRAME_HASH + HASH_SIZE].copy_from_slice(&header.frame_hash);
    Ok(out)
}

/// Return `true` if `bytes` begins with the 8-byte NeoTape frame magic (`NeoTape\0`).
#[must_use]
pub fn has_frame_magic(bytes: &[u8]) -> bool {
    bytes.len() >= MAGIC.len() && bytes[..MAGIC.len()] == MAGIC
}

/// Extract the unverified 32-byte `archive_uid` bytes at header offset `80..112` when `bytes`
/// starts with the NeoTape magic and is long enough.
#[must_use]
pub fn raw_header_archive_uid(bytes: &[u8]) -> Option<&[u8; ARCHIVE_UID_SIZE]> {
    if !has_frame_magic(bytes) || bytes.len() < OFF_ARCHIVE_UID + ARCHIVE_UID_SIZE {
        return None;
    }
    bytes[OFF_ARCHIVE_UID..OFF_ARCHIVE_UID + ARCHIVE_UID_SIZE]
        .try_into()
        .ok()
}

/// Extract the unverified `channel_frame_seq_num` (`uint64` LE at header offset `200..208`)
/// when `bytes` starts with the NeoTape magic and is long enough.
#[must_use]
pub fn raw_header_channel_frame_seq(bytes: &[u8]) -> Option<u64> {
    if !has_frame_magic(bytes) || bytes.len() < OFF_CHANNEL_FRAME_SEQ_NUM + 8 {
        return None;
    }
    let slice: [u8; 8] = bytes[OFF_CHANNEL_FRAME_SEQ_NUM..OFF_CHANNEL_FRAME_SEQ_NUM + 8]
        .try_into()
        .ok()?;
    Some(u64::from_le_bytes(slice))
}

/// Inspect the 12-byte common prefix (`magic`, `header_version`, `payload_kind`,
/// `volume_block_size_kib`) to quickly identify a NeoTape record and its byte length.
pub fn parse_common_prefix(bytes: &[u8]) -> Result<(PayloadKind, u16), FormatError> {
    if bytes.len() < 12 {
        return Err(FormatError::HeaderTooShort(bytes.len()));
    }
    if bytes[OFF_MAGIC..OFF_MAGIC + 8] != MAGIC {
        return Err(FormatError::InvalidMagic);
    }
    let version = bytes[OFF_HEADER_VERSION];
    if version != HEADER_VERSION {
        return Err(FormatError::UnsupportedHeaderVersion(version));
    }
    let payload_kind = PayloadKind::try_from(bytes[OFF_PAYLOAD_KIND])?;
    let block_size_kib = u16::from_le_bytes(
        bytes[OFF_BLOCK_SIZE_KIB..OFF_BLOCK_SIZE_KIB + 2]
            .try_into()
            .expect("2 bytes"),
    );
    let _ = validate_block_size_kib(block_size_kib)?;
    Ok((payload_kind, block_size_kib))
}

/// Decode and structurally validate a 512-byte Frame Header (does not verify `frame_hash`).
pub fn decode_header(bytes: &[u8]) -> Result<FrameHeader, FormatError> {
    if bytes.len() < FIXED_HEADER_SIZE {
        return Err(FormatError::HeaderTooShort(bytes.len()));
    }
    let (payload_kind, volume_block_size_kib) = parse_common_prefix(bytes)?;

    if bytes[OFF_ARCHIVE_RESERVED0..OFF_ARCHIVE_NAME]
        .iter()
        .any(|&b| b != 0)
    {
        return Err(FormatError::NonZeroReserved("_archive_reserved0"));
    }
    let raw_name: &[u8; ARCHIVE_NAME_SIZE] = bytes
        [OFF_ARCHIVE_NAME..OFF_ARCHIVE_NAME + ARCHIVE_NAME_SIZE]
        .try_into()
        .expect("64 bytes");
    let archive_name = decode_archive_name(raw_name)?;
    let archive_uid: ArchiveUid = bytes[OFF_ARCHIVE_UID..OFF_ARCHIVE_UID + ARCHIVE_UID_SIZE]
        .try_into()
        .expect("32 bytes");
    let base_archive_uid: ArchiveUid = bytes
        [OFF_BASE_ARCHIVE_UID..OFF_BASE_ARCHIVE_UID + ARCHIVE_UID_SIZE]
        .try_into()
        .expect("32 bytes");
    let created_utc = i64::from_le_bytes(
        bytes[OFF_CREATED_UTC..OFF_CREATED_UTC + 8]
            .try_into()
            .expect("8 bytes"),
    );
    if bytes[OFF_ARCHIVE_RESERVED1..OFF_VOLUME_SEQ_NUM]
        .iter()
        .any(|&b| b != 0)
    {
        return Err(FormatError::NonZeroReserved("_archive_reserved1"));
    }
    let volume_seq_num = u64::from_le_bytes(
        bytes[OFF_VOLUME_SEQ_NUM..OFF_VOLUME_SEQ_NUM + 8]
            .try_into()
            .expect("8 bytes"),
    );
    let slice_seq_num = u64::from_le_bytes(
        bytes[OFF_SLICE_SEQ_NUM..OFF_SLICE_SEQ_NUM + 8]
            .try_into()
            .expect("8 bytes"),
    );
    let channel_type = ChannelType::try_from(bytes[OFF_CHANNEL_TYPE])?;
    if bytes[OFF_FRAME_RESERVED0..OFF_FRAME_PAYLOAD_SIZE]
        .iter()
        .any(|&b| b != 0)
    {
        return Err(FormatError::NonZeroReserved("_frame_reserved0"));
    }
    let frame_payload_size = u32::from_le_bytes(
        bytes[OFF_FRAME_PAYLOAD_SIZE..OFF_FRAME_PAYLOAD_SIZE + 4]
            .try_into()
            .expect("4 bytes"),
    );
    let flags = u64::from_le_bytes(bytes[OFF_FLAGS..OFF_FLAGS + 8].try_into().expect("8 bytes"));
    let global_frame_seq_num = u64::from_le_bytes(
        bytes[OFF_GLOBAL_FRAME_SEQ_NUM..OFF_GLOBAL_FRAME_SEQ_NUM + 8]
            .try_into()
            .expect("8 bytes"),
    );
    let channel_frame_seq_num = u64::from_le_bytes(
        bytes[OFF_CHANNEL_FRAME_SEQ_NUM..OFF_CHANNEL_FRAME_SEQ_NUM + 8]
            .try_into()
            .expect("8 bytes"),
    );
    if bytes[OFF_RESERVED..OFF_SIDEBAND].iter().any(|&b| b != 0) {
        return Err(FormatError::NonZeroReserved("_reserved"));
    }
    let sideband_data: SidebandBytes = bytes[OFF_SIDEBAND..OFF_SIDEBAND + SIDEBAND_SIZE]
        .try_into()
        .expect("128 bytes");
    let signature: SignatureBytes = bytes[OFF_SIGNATURE..OFF_SIGNATURE + SIGNATURE_SIZE]
        .try_into()
        .expect("72 bytes");
    let frame_hash: Hash = bytes[OFF_FRAME_HASH..OFF_FRAME_HASH + HASH_SIZE]
        .try_into()
        .expect("32 bytes");

    let header = FrameHeader {
        payload_kind,
        volume_block_size_kib,
        archive_name,
        archive_uid,
        base_archive_uid,
        created_utc,
        volume_seq_num,
        slice_seq_num,
        channel_type,
        frame_payload_size,
        flags,
        global_frame_seq_num,
        channel_frame_seq_num,
        sideband_data,
        signature,
        frame_hash,
    };
    validate_header_semantics(&header)?;
    Ok(header)
}

/// Extract the exact 160-byte archive-constant prefix (`0..160`) from a valid record.
pub fn extract_archive_prefix(record: &[u8]) -> Result<ArchivePrefix, FormatError> {
    if record.len() < ARCHIVE_PREFIX_SIZE {
        return Err(FormatError::HeaderTooShort(record.len()));
    }
    Ok(record[..ARCHIVE_PREFIX_SIZE]
        .try_into()
        .expect("160 bytes"))
}

/// Compute `logical_frame_hash` in a single zero-copy BLAKE3 pass over `record`,
/// treating `volume_seq_num` (`160..168`), `signature` (`408..480`), and `frame_hash`
/// (`480..512`) as zeroes.
pub fn compute_logical_frame_hash(record: &[u8]) -> Result<Hash, FormatError> {
    const ZERO_8: [u8; 8] = [0u8; 8];
    const ZERO_104: [u8; 104] = [0u8; 104];

    if record.len() < FIXED_HEADER_SIZE {
        return Err(FormatError::HeaderTooShort(record.len()));
    }

    let mut hasher = blake3::Hasher::new();
    hasher.update(&record[0..OFF_VOLUME_SEQ_NUM]);
    hasher.update(&ZERO_8);
    hasher.update(&record[OFF_SLICE_SEQ_NUM..OFF_SIGNATURE]);
    hasher.update(&ZERO_104);
    hasher.update(&record[FIXED_HEADER_SIZE..]);
    Ok(*hasher.finalize().as_bytes())
}

/// Derive `frame_hash` from `volume_seq_num` and `logical_frame_hash` (52-byte input).
#[must_use]
pub fn derive_frame_hash(volume_seq_num: u64, logical_frame_hash: &Hash) -> Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(DOMAIN_VOL);
    hasher.update(&volume_seq_num.to_le_bytes());
    hasher.update(logical_frame_hash);
    *hasher.finalize().as_bytes()
}

/// Advance the `archive_digest` rolling chain by one unique logical frame (78-byte input).
#[must_use]
pub fn chain_archive_digest_step(prev_chain: &Hash, logical_frame_hash: &Hash) -> Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(DOMAIN_CHAIN);
    hasher.update(prev_chain);
    hasher.update(logical_frame_hash);
    *hasher.finalize().as_bytes()
}

/// Verify structural header rules, record length, zero payload padding, and single-pass
/// `frame_hash` integrity. Returns `(header, logical_frame_hash)` on success.
pub fn verify_record_integrity(record: &[u8]) -> Result<(FrameHeader, Hash), FormatError> {
    let header = decode_header(record)?;
    let expected_size = header.record_size();
    if record.len() != expected_size {
        return Err(FormatError::RecordSizeMismatch {
            actual: record.len(),
            expected: expected_size,
        });
    }
    let payload_end =
        FIXED_HEADER_SIZE + usize::try_from(header.frame_payload_size).expect("u32 fits in usize");
    if record[payload_end..].iter().any(|&b| b != 0) {
        return Err(FormatError::NonZeroPayloadPadding);
    }
    let logical_hash = compute_logical_frame_hash(record)?;
    let expected_hash = derive_frame_hash(header.volume_seq_num, &logical_hash);
    if expected_hash != header.frame_hash {
        return Err(FormatError::FrameHashMismatch);
    }
    Ok((header, logical_hash))
}

/// Build a complete, integrity-finalized NeoTape record buffer (optionally signed).
///
/// If `sign_fn` is `Some`, `FLAG_SIGNED` is set and `sign_fn(&frame_hash)` provides
/// the 72-byte `key_id || ed25519_sig`. Returns `(record, logical_frame_hash, frame_hash)`.
pub fn build_record<F>(
    header: &FrameHeader,
    payload: &[u8],
    sign_fn: Option<F>,
) -> Result<(Vec<u8>, Hash, Hash), FormatError>
where
    F: FnOnce(&Hash) -> SignatureBytes,
{
    let rec_size = validate_block_size_kib(header.volume_block_size_kib)?;
    let max_payload = rec_size - FIXED_HEADER_SIZE;
    if payload.len() > max_payload {
        return Err(FormatError::PayloadSizeOverflow {
            actual: payload.len(),
            max: max_payload,
        });
    }
    let mut h = header.clone();
    h.frame_payload_size = u32::try_from(payload.len()).expect("payload <= 8 MiB fits in u32");
    if sign_fn.is_some() {
        h.flags |= FLAG_SIGNED;
    } else {
        h.flags &= !FLAG_SIGNED;
    }
    h.signature = [0u8; SIGNATURE_SIZE];
    h.frame_hash = [0u8; HASH_SIZE];

    let mut record = vec![0u8; rec_size];
    let hdr_bytes = encode_header_raw(&h)?;
    record[..FIXED_HEADER_SIZE].copy_from_slice(&hdr_bytes);
    record[FIXED_HEADER_SIZE..FIXED_HEADER_SIZE + payload.len()].copy_from_slice(payload);

    let logical_hash = compute_logical_frame_hash(&record)?;
    let frame_hash = derive_frame_hash(h.volume_seq_num, &logical_hash);
    if let Some(signer) = sign_fn {
        let sig = signer(&frame_hash);
        h.signature = sig;
        record[OFF_SIGNATURE..OFF_SIGNATURE + SIGNATURE_SIZE].copy_from_slice(&sig);
    }
    h.frame_hash = frame_hash;
    record[OFF_FRAME_HASH..OFF_FRAME_HASH + HASH_SIZE].copy_from_slice(&frame_hash);

    validate_header_semantics(&h)?;
    Ok((record, logical_hash, frame_hash))
}

/// Rebind an already-built record to a new `volume_seq_num` without re-hashing payload bytes.
pub fn rebind_record_volume<F>(
    record: &mut [u8],
    new_volume_seq_num: u64,
    logical_frame_hash: &Hash,
    sign_fn: Option<F>,
) -> Result<Hash, FormatError>
where
    F: FnOnce(&Hash) -> SignatureBytes,
{
    if record.len() < FIXED_HEADER_SIZE {
        return Err(FormatError::HeaderTooShort(record.len()));
    }
    record[OFF_VOLUME_SEQ_NUM..OFF_VOLUME_SEQ_NUM + 8]
        .copy_from_slice(&new_volume_seq_num.to_le_bytes());
    let frame_hash = derive_frame_hash(new_volume_seq_num, logical_frame_hash);
    if let Some(signer) = sign_fn {
        let sig = signer(&frame_hash);
        record[OFF_SIGNATURE..OFF_SIGNATURE + SIGNATURE_SIZE].copy_from_slice(&sig);
    }
    record[OFF_FRAME_HASH..OFF_FRAME_HASH + HASH_SIZE].copy_from_slice(&frame_hash);
    Ok(frame_hash)
}

/// Convenience helper returning an `FrameHeader` with sensible defaults for constructing records.
#[must_use]
pub fn default_header_template(
    payload_kind: PayloadKind,
    volume_block_size_kib: u16,
    archive_name: String,
    archive_uid: ArchiveUid,
    base_archive_uid: ArchiveUid,
    created_utc: i64,
) -> FrameHeader {
    FrameHeader {
        payload_kind,
        volume_block_size_kib,
        archive_name,
        archive_uid,
        base_archive_uid,
        created_utc,
        volume_seq_num: 1,
        slice_seq_num: 1,
        channel_type: ChannelType::Content,
        frame_payload_size: 0,
        flags: 0,
        global_frame_seq_num: 1,
        channel_frame_seq_num: 1,
        sideband_data: [0u8; SIDEBAND_SIZE],
        signature: [0u8; SIGNATURE_SIZE],
        frame_hash: [0u8; HASH_SIZE],
    }
}

/// Convenience sentinel re-export for callers importing from `format`.
pub const UNSPECIFIED_CREATED_UTC: i64 = CREATED_UTC_UNSPECIFIED;
