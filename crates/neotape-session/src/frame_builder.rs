//! Stateful 1-based NeoTape v1 frame builder for `ch_catalog`, `ch_content`, and `archive_end`.

use neotape_core::format::{
    ArchiveEndSideband, ArchiveUid, ChannelType, FIXED_HEADER_SIZE, FLAG_END, FLAG_SIDEBAND,
    FLAG_SIGNED, FormatError, Hash, PayloadKind, build_record, chain_archive_digest_step,
    default_header_template, validate_archive_uid, validate_block_size_kib,
};

/// One finalized logical frame ready to be volume-bound and transmitted.
#[derive(Debug, Clone)]
pub struct BuiltFrame {
    pub record: Vec<u8>,
    pub logical_frame_hash: Hash,
    pub global_frame_seq_num: u64,
    pub slice_seq_num: u64,
    pub channel_type: ChannelType,
    pub channel_frame_seq_num: u64,
    pub payload_size: u32,
    pub content_bytes_before: u64,
    pub content_bytes_after: u64,
    pub archive_digest_before: Hash,
    pub archive_digest_after: Hash,
    /// Declared total slices on `ArchiveEnd` (0 on other channel types).
    pub total_slices: u64,
}

/// Configuration for creating a [`FrameBuilder`].
#[derive(Debug, Clone)]
pub struct FrameBuilderConfig {
    pub payload_kind: PayloadKind,
    pub volume_block_size_kib: u16,
    pub archive_name: String,
    pub archive_uid: ArchiveUid,
    pub base_archive_uid: ArchiveUid,
    pub created_utc: i64,
    pub signed: bool,
    /// First `global_frame_seq_num` to emit (`1` for a fresh archive; `>= 1` on resume).
    pub first_global_seq: u64,
    /// Cumulative `ch_content` payload bytes before `first_global_seq` (`0` for fresh archive).
    pub initial_content_bytes: u64,
    /// Rolling `archive_digest` chain before `first_global_seq` (`0x00^32` for fresh archive).
    pub initial_archive_digest: Hash,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveStream {
    Idle,
    Catalog { next_ch_seq: u64 },
    Content { slice: u64, next_ch_seq: u64 },
}

/// Accumulates stream bytes into full-capacity NeoTape records and builds `archive_end`.
#[derive(Debug)]
pub struct FrameBuilder {
    payload_kind: PayloadKind,
    block_size_kib: u16,
    max_payload_size: usize,
    archive_name: String,
    archive_uid: ArchiveUid,
    base_archive_uid: ArchiveUid,
    created_utc: i64,
    signed: bool,

    next_global_seq: u64,
    last_content_slice: u64,
    total_content_bytes: u64,
    archive_digest: Hash,

    stream: ActiveStream,
    buf: Vec<u8>,
}

impl FrameBuilder {
    /// Create a validated [`FrameBuilder`].
    pub fn new(cfg: FrameBuilderConfig) -> Result<Self, FormatError> {
        let rec_size = validate_block_size_kib(cfg.volume_block_size_kib)?;
        validate_archive_uid(&cfg.archive_uid, &cfg.base_archive_uid)?;
        if cfg.first_global_seq == 0 {
            return Err(FormatError::ZeroGlobalFrameSeqNum);
        }
        let max_payload_size = rec_size - FIXED_HEADER_SIZE;
        Ok(Self {
            payload_kind: cfg.payload_kind,
            block_size_kib: cfg.volume_block_size_kib,
            max_payload_size,
            archive_name: cfg.archive_name,
            archive_uid: cfg.archive_uid,
            base_archive_uid: cfg.base_archive_uid,
            created_utc: cfg.created_utc,
            signed: cfg.signed,
            next_global_seq: cfg.first_global_seq,
            last_content_slice: 0,
            total_content_bytes: cfg.initial_content_bytes,
            archive_digest: cfg.initial_archive_digest,
            stream: ActiveStream::Idle,
            buf: Vec::with_capacity(max_payload_size),
        })
    }

    #[must_use]
    pub fn next_global_seq(&self) -> u64 {
        self.next_global_seq
    }

    #[must_use]
    pub fn total_content_bytes(&self) -> u64 {
        self.total_content_bytes
    }

    #[must_use]
    pub fn archive_digest(&self) -> Hash {
        self.archive_digest
    }

    /// Begin the optional leading `ch_catalog` stream (`slice_seq_num = 0`).
    pub fn begin_catalog(&mut self) -> Result<(), FormatError> {
        if self.stream != ActiveStream::Idle {
            return Err(FormatError::InvalidSequenceForChannel(
                "previous stream must be finished before begin_catalog",
            ));
        }
        if self.last_content_slice > 0 {
            return Err(FormatError::InvalidSequenceForChannel(
                "ch_catalog must precede all ch_content slices",
            ));
        }
        self.stream = ActiveStream::Catalog { next_ch_seq: 1 };
        self.buf.clear();
        Ok(())
    }

    /// Begin a 1-based `ch_content` slice (`slice >= 1`).
    pub fn begin_content_slice(&mut self, slice: u64) -> Result<(), FormatError> {
        if self.stream != ActiveStream::Idle {
            return Err(FormatError::InvalidSequenceForChannel(
                "previous stream must be finished before begin_content_slice",
            ));
        }
        if slice == 0 {
            return Err(FormatError::InvalidSequenceForChannel(
                "ch_content slice_seq_num must be >= 1",
            ));
        }
        self.stream = ActiveStream::Content {
            slice,
            next_ch_seq: 1,
        };
        self.last_content_slice = slice;
        self.buf.clear();
        Ok(())
    }

    /// Feed bytes into the currently active `ch_catalog` or `ch_content` stream.
    ///
    /// Emits full-capacity non-`END` frames whenever buffered bytes strictly exceed one frame
    /// (retaining up to `max_payload_size` bytes so [`finish_stream`] always has a valid `END` frame).
    pub fn feed(&mut self, mut input: &[u8]) -> Result<Vec<BuiltFrame>, FormatError> {
        if self.stream == ActiveStream::Idle {
            return Err(FormatError::InvalidSequenceForChannel(
                "no active stream for feed",
            ));
        }
        let mut out = Vec::new();
        while !input.is_empty() {
            if self.buf.len() == self.max_payload_size {
                let frame = self.emit_active_frame(false)?;
                out.push(frame);
            }
            let room = self.max_payload_size - self.buf.len();
            let take = room.min(input.len());
            self.buf.extend_from_slice(&input[..take]);
            input = &input[take..];
        }
        Ok(out)
    }

    /// Emit the final `END = 1` frame for the active `ch_catalog` or `ch_content` stream
    /// (even if zero bytes were fed, producing a single-frame 0-byte `END` stream).
    pub fn finish_stream(&mut self) -> Result<BuiltFrame, FormatError> {
        if self.stream == ActiveStream::Idle {
            return Err(FormatError::InvalidSequenceForChannel(
                "no active stream to finish",
            ));
        }
        let frame = self.emit_active_frame(true)?;
        self.stream = ActiveStream::Idle;
        Ok(frame)
    }

    /// Build the final `archive_end` frame carrying `total_slices`, `total_content_bytes`,
    /// and the rolling `archive_digest`.
    pub fn build_archive_end(&mut self) -> Result<BuiltFrame, FormatError> {
        if self.stream != ActiveStream::Idle {
            return Err(FormatError::InvalidSequenceForChannel(
                "active stream must be finished before archive_end",
            ));
        }
        let content_bytes_before = self.total_content_bytes;
        let archive_digest_before = self.archive_digest;
        let gseq = self.next_global_seq;

        let mut hdr = default_header_template(
            self.payload_kind,
            self.block_size_kib,
            self.archive_name.clone(),
            self.archive_uid,
            self.base_archive_uid,
            self.created_utc,
        );
        hdr.channel_type = ChannelType::ArchiveEnd;
        hdr.slice_seq_num = 0;
        hdr.global_frame_seq_num = gseq;
        hdr.channel_frame_seq_num = 0;
        hdr.flags = FLAG_END | FLAG_SIDEBAND | if self.signed { FLAG_SIGNED } else { 0 };
        hdr.sideband_data = ArchiveEndSideband {
            total_slices: self.last_content_slice,
            total_content_bytes: self.total_content_bytes,
            archive_digest: self.archive_digest,
        }
        .encode();

        let (record, logical_hash, _) = if self.signed {
            // Placeholder signature; VolumeServer signs with actual volume_seq_num before transmit.
            build_record(&hdr, &[], Some(|_: &[u8; 32]| [0xFFu8; 72]))?
        } else {
            build_record::<fn(&[u8; 32]) -> [u8; 72]>(&hdr, &[], None)?
        };
        self.next_global_seq += 1;

        Ok(BuiltFrame {
            record,
            logical_frame_hash: logical_hash,
            global_frame_seq_num: gseq,
            slice_seq_num: 0,
            channel_type: ChannelType::ArchiveEnd,
            channel_frame_seq_num: 0,
            payload_size: 0,
            content_bytes_before,
            content_bytes_after: content_bytes_before,
            archive_digest_before,
            archive_digest_after: archive_digest_before,
            total_slices: self.last_content_slice,
        })
    }

    fn emit_active_frame(&mut self, is_end: bool) -> Result<BuiltFrame, FormatError> {
        let (channel_type, slice_seq_num, ch_seq) = match self.stream {
            ActiveStream::Catalog { next_ch_seq } => (ChannelType::Catalog, 0, next_ch_seq),
            ActiveStream::Content { slice, next_ch_seq } => {
                (ChannelType::Content, slice, next_ch_seq)
            }
            ActiveStream::Idle => unreachable!("checked above"),
        };

        let content_bytes_before = self.total_content_bytes;
        let archive_digest_before = self.archive_digest;
        let gseq = self.next_global_seq;

        let mut hdr = default_header_template(
            self.payload_kind,
            self.block_size_kib,
            self.archive_name.clone(),
            self.archive_uid,
            self.base_archive_uid,
            self.created_utc,
        );
        hdr.channel_type = channel_type;
        hdr.slice_seq_num = slice_seq_num;
        hdr.global_frame_seq_num = gseq;
        hdr.channel_frame_seq_num = ch_seq;
        hdr.flags = (if is_end { FLAG_END } else { 0 }) | (if self.signed { FLAG_SIGNED } else { 0 });

        let payload_len = self.buf.len();
        let (record, logical_hash, _) = if self.signed {
            build_record(&hdr, &self.buf, Some(|_: &[u8; 32]| [0xFFu8; 72]))?
        } else {
            build_record::<fn(&[u8; 32]) -> [u8; 72]>(&hdr, &self.buf, None)?
        };
        self.buf.clear();

        self.next_global_seq += 1;
        if channel_type == ChannelType::Content {
            self.total_content_bytes += u64::try_from(payload_len).expect("usize fits in u64");
        }
        self.archive_digest = chain_archive_digest_step(&self.archive_digest, &logical_hash);

        match &mut self.stream {
            ActiveStream::Catalog { next_ch_seq } | ActiveStream::Content { next_ch_seq, .. } => {
                *next_ch_seq += 1;
            }
            ActiveStream::Idle => {}
        }

        Ok(BuiltFrame {
            record,
            logical_frame_hash: logical_hash,
            global_frame_seq_num: gseq,
            slice_seq_num,
            channel_type,
            channel_frame_seq_num: ch_seq,
            payload_size: u32::try_from(payload_len).expect("payload fits in u32"),
            content_bytes_before,
            content_bytes_after: self.total_content_bytes,
            archive_digest_before,
            archive_digest_after: self.archive_digest,
            total_slices: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neotape_core::validate::{FrameDecision, FrameValidator, SignaturePolicy, ValidationMode};

    #[test]
    fn builds_valid_catalog_multi_frame_content_and_archive_end() {
        let mut fb = FrameBuilder::new(FrameBuilderConfig {
            payload_kind: PayloadKind::Pax,
            volume_block_size_kib: 4,
            archive_name: "builder-test".to_owned(),
            archive_uid: [0x11; 32],
            base_archive_uid: [0; 32],
            created_utc: 1_718_400_000,
            signed: false,
            first_global_seq: 1,
            initial_content_bytes: 0,
            initial_archive_digest: [0; 32],
        })
        .unwrap();

        let mut records = Vec::new();
        fb.begin_catalog().unwrap();
        records.extend(fb.feed(b"/neotape-plan/1\0\n").unwrap());
        records.push(fb.finish_stream().unwrap());

        fb.begin_content_slice(1).unwrap();
        let big = vec![0x5Au8; 9000];
        records.extend(fb.feed(&big).unwrap());
        records.push(fb.finish_stream().unwrap());

        records.push(fb.build_archive_end().unwrap());
        assert_eq!(records.len(), 5); // 1 catalog + 3 content + 1 archive_end

        let mut v =
            FrameValidator::new(ValidationMode::Normal, SignaturePolicy::IntegrityOnly).unwrap();
        for f in &records {
            assert!(matches!(
                v.validate_record(&f.record).unwrap(),
                FrameDecision::Accepted {
                    is_replay: false,
                    ..
                }
            ));
        }
        assert!(v.archive_closed());
        assert_eq!(v.total_content_bytes(), 9000);
    }
}
