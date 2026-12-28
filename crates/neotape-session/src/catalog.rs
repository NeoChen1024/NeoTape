//! Streaming reader for the leading `ch_catalog` tape file across one or more volumes.

use std::fmt;
use std::io::{self, Read};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use neotape_core::format::{ChannelType, FIXED_HEADER_SIZE, decode_header, has_frame_magic};
use neotape_core::validate::{
    FrameDecision, FrameValidator, SignaturePolicy, SignatureStatus, ValidationError,
    ValidationMode,
};
use neotape_media::tape::{MediaError, MediaSource, RecordEvent, RecordReader};
use thiserror::Error;

use crate::progress::TransferCounters;

/// Errors returned while locating, validating, or streaming an archive's leading catalog.
#[derive(Debug, Error)]
pub enum CatalogError {
    #[error("{0}")]
    Media(#[from] MediaError),
    #[error("{0}")]
    Validation(#[from] ValidationError),
    #[error("{0}")]
    Stream(String),
}

type VolumeOpener = Box<dyn FnMut(usize) -> Result<RecordReader, MediaError> + Send>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CatalogState {
    BeforeFirstFrame,
    Reading,
    Ended,
}

/// Streaming `Read` adapter over the leading `ch_catalog` frames of an archive.
pub struct CatalogReader {
    volume_count: usize,
    volume_index: usize,
    open_volume: VolumeOpener,
    reader: RecordReader,
    validator: FrameValidator,
    record: Vec<u8>,
    payload_pos: usize,
    payload_end: usize,
    state: CatalogState,
    saw_frame_on_volume: bool,
    warned_unverified: bool,
    warnings: Vec<String>,
    progress_counters: Option<Arc<TransferCounters>>,
}

impl fmt::Debug for CatalogReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CatalogReader")
            .field("volume_count", &self.volume_count)
            .field("volume_index", &self.volume_index)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl CatalogReader {
    /// Open a streaming catalog reader across one or more ordered `MediaSource` volumes.
    pub fn from_sources(
        sources: Vec<MediaSource>,
        sig_policy: SignaturePolicy,
    ) -> Result<Self, CatalogError> {
        let count = sources.len();
        Self::new(
            count,
            Box::new(move |idx| RecordReader::open(&sources[idx])),
            sig_policy,
        )
    }

    /// Open a streaming catalog reader using a custom volume opener (useful with mock devices).
    pub fn new(
        volume_count: usize,
        mut open_volume: VolumeOpener,
        sig_policy: SignaturePolicy,
    ) -> Result<Self, CatalogError> {
        if volume_count == 0 {
            return Err(CatalogError::Stream(
                "at least one volume source is required".to_owned(),
            ));
        }
        let validator = FrameValidator::new(ValidationMode::Normal, sig_policy)?;
        let reader = open_volume(0)?;
        Ok(Self {
            volume_count,
            volume_index: 0,
            open_volume,
            reader,
            validator,
            record: Vec::new(),
            payload_pos: 0,
            payload_end: 0,
            state: CatalogState::BeforeFirstFrame,
            saw_frame_on_volume: false,
            warned_unverified: false,
            warnings: Vec::new(),
            progress_counters: None,
        })
    }

    /// Attach optional progress counters updated on every validated catalog frame.
    #[must_use]
    pub fn with_progress_counters(mut self, counters: Arc<TransferCounters>) -> Self {
        self.progress_counters = Some(counters);
        self
    }

    /// Drain non-fatal warnings (such as `base_archive_uid` notices or unverified signatures).
    pub fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    fn record_frame_progress(&self, record_len: usize, payload_len: usize, vol: u64, gseq: u64) {
        if let Some(ref counters) = self.progress_counters {
            counters.input_bytes.fetch_add(
                u64::try_from(record_len).expect("usize fits in u64"),
                Ordering::Relaxed,
            );
            counters.output_bytes.fetch_add(
                u64::try_from(payload_len).expect("usize fits in u64"),
                Ordering::Relaxed,
            );
            counters.items.fetch_add(1, Ordering::Relaxed);
            counters.volume.store(vol, Ordering::Relaxed);
            counters.frame.store(gseq, Ordering::Relaxed);
        }
    }

    fn advance_to_next_volume(&mut self) -> Result<(), CatalogError> {
        if self.state == CatalogState::BeforeFirstFrame {
            return Err(CatalogError::Stream("no NeoTape frame found".to_owned()));
        }
        if self.volume_index + 1 >= self.volume_count {
            return Err(CatalogError::Stream(
                "catalog ends before its END frame; pass subsequent volumes in order".to_owned(),
            ));
        }
        self.volume_index += 1;
        self.reader = (self.open_volume)(self.volume_index)?;
        self.validator.begin_backend_volume();
        self.saw_frame_on_volume = false;
        Ok(())
    }

    fn load_next_frame(&mut self) -> Result<(), CatalogError> {
        let mut saw_filemark_after_frame = false;
        loop {
            match self.reader.next_record()? {
                RecordEvent::Filemark { .. } => {
                    if self.saw_frame_on_volume {
                        saw_filemark_after_frame = true;
                    }
                }
                RecordEvent::End => {
                    self.advance_to_next_volume()?;
                    saw_filemark_after_frame = false;
                }
                RecordEvent::Record { data, .. } => {
                    if saw_filemark_after_frame {
                        return Err(CatalogError::Stream(
                            "catalog ends at filemark before its END frame".to_owned(),
                        ));
                    }
                    if !self.saw_frame_on_volume && !has_frame_magic(&data) {
                        // Skip non-NeoTape BOT prefix files (such as a recovery bundle) on any volume.
                        self.reader.skip_file()?;
                        continue;
                    }
                    self.saw_frame_on_volume = true;

                    // Give clear operator diagnostics before full validation on the first frame.
                    if self.state == CatalogState::BeforeFirstFrame {
                        let hdr = decode_header(&data).map_err(ValidationError::Format)?;
                        if hdr.global_frame_seq_num != 1 {
                            return Err(CatalogError::Stream(format!(
                                "this is not the start of an archive (global frame {}); the catalog is at the start of the first volume",
                                hdr.global_frame_seq_num
                            )));
                        }
                        if hdr.channel_type != ChannelType::Catalog {
                            return Err(CatalogError::Stream(
                                "archive has no catalog".to_owned(),
                            ));
                        }
                    }

                    let decision = self.validator.validate_record(&data)?;
                    let FrameDecision::Accepted {
                        header,
                        is_replay,
                        signature_status,
                        warnings,
                        ..
                    } = decision
                    else {
                        return Err(CatalogError::Stream(
                            "unexpected non-accepted decision in normal catalog mode".to_owned(),
                        ));
                    };

                    self.warnings.extend(warnings);
                    if signature_status == SignatureStatus::SignedUnverified
                        && !self.warned_unverified
                    {
                        self.warnings.push(
                            "signed frames are not authenticated because no public key is configured"
                                .to_owned(),
                        );
                        self.warned_unverified = true;
                    }
                    if self.state == CatalogState::BeforeFirstFrame {
                        self.state = CatalogState::Reading;
                    }

                    if is_replay {
                        continue;
                    }
                    if header.channel_type != ChannelType::Catalog {
                        return Err(CatalogError::Stream(
                            "catalog ends before its END frame".to_owned(),
                        ));
                    }

                    if header.is_end() {
                        self.state = CatalogState::Ended;
                    }
                    let payload_len = usize::try_from(header.frame_payload_size)
                        .expect("frame_payload_size fits in usize");
                    self.record_frame_progress(
                        data.len(),
                        payload_len,
                        header.volume_seq_num,
                        header.global_frame_seq_num,
                    );
                    self.record = data;
                    self.payload_pos = FIXED_HEADER_SIZE;
                    self.payload_end = FIXED_HEADER_SIZE + payload_len;
                    return Ok(());
                }
            }
        }
    }
}

impl Read for CatalogReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.payload_pos >= self.payload_end {
            if self.state == CatalogState::Ended {
                return Ok(0);
            }
            self.load_next_frame().map_err(io::Error::other)?;
        }
        let avail = self.payload_end - self.payload_pos;
        let to_copy = avail.min(buf.len());
        buf[..to_copy].copy_from_slice(&self.record[self.payload_pos..self.payload_pos + to_copy]);
        self.payload_pos += to_copy;
        Ok(to_copy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    use neotape_core::format::{
        FLAG_END, FLAG_SIGNED, PayloadKind, build_record, default_header_template,
        rebind_record_volume,
    };
    use neotape_core::signature::{
        TrustedKeyRing, load_signify_public_key, load_signify_secret_key, sign_frame_hash,
    };
    use neotape_media::spool::SpoolWriter;
    use neotape_media::tape::MediaDevice;
    use tempfile::TempDir;

    fn keys_dir() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("tests/vectors/keys")
    }

    #[test]
    fn reads_multi_volume_catalog_with_bot_prefix_replay_and_base_uid_warning() {
        let v1_dir = TempDir::new().unwrap();
        let v2_dir = TempDir::new().unwrap();

        let uid = [0xAAu8; 32];
        let base_uid = [0xBBu8; 32];
        let max_payload = 4096 - FIXED_HEADER_SIZE;
        let part1 = vec![b'A'; max_payload];
        let part2 = b"tail-of-catalog\0\n".to_vec();

        let mut h1 = default_header_template(
            PayloadKind::Pax,
            4,
            "multi-cat".to_owned(),
            uid,
            base_uid,
            1_718_400_000,
        );
        h1.channel_type = ChannelType::Catalog;
        h1.slice_seq_num = 0;
        h1.global_frame_seq_num = 1;
        h1.channel_frame_seq_num = 1;
        h1.volume_seq_num = 1;
        h1.flags = 0;
        let (f1_v1, lh1, _) =
            build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h1, &part1, None).unwrap();

        let mut f1_v2 = f1_v1.clone();
        rebind_record_volume::<fn(&[u8; 32]) -> [u8; 72]>(&mut f1_v2, 2, &lh1, None).unwrap();

        let mut h2 = h1;
        h2.volume_seq_num = 2;
        h2.global_frame_seq_num = 2;
        h2.channel_frame_seq_num = 2;
        h2.flags = FLAG_END;
        let (f2_v2, _, _) = build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h2, &part2, None).unwrap();

        // Volume 1: dumped BOT non-NeoTape prefix in NT000000.NTS + catalog frame 1 in NT000001.NTS.
        fs::write(v1_dir.path().join("NT000000.NTS"), b"BOT RECOVERY TAR").unwrap();
        {
            let mut w1 = SpoolWriter::open(v1_dir.path()).unwrap();
            w1.write_record(&f1_v1).unwrap();
        }
        // Volume 2: replayed frame 1 + final catalog frame 2.
        {
            let mut w2 = SpoolWriter::open(v2_dir.path()).unwrap();
            w2.write_record(&f1_v2).unwrap();
            w2.write_record(&f2_v2).unwrap();
            w2.write_filemark(1).unwrap();
        }

        // Passing only volume 1 must fail cleanly with a continuation error.
        let mut incomplete = CatalogReader::from_sources(
            vec![MediaSource::Spool(v1_dir.path().to_path_buf())],
            SignaturePolicy::IntegrityOnly,
        )
        .unwrap();
        let mut sink = Vec::new();
        let err = incomplete.read_to_end(&mut sink).unwrap_err();
        assert!(
            err.to_string().contains("pass subsequent volumes"),
            "unexpected error: {err}"
        );

        // Passing both volumes in order reads the exact concatenated catalog once.
        let mut cat = CatalogReader::from_sources(
            vec![
                MediaSource::Spool(v1_dir.path().to_path_buf()),
                MediaSource::Spool(v2_dir.path().to_path_buf()),
            ],
            SignaturePolicy::IntegrityOnly,
        )
        .unwrap();
        let mut out = Vec::new();
        cat.read_to_end(&mut out).unwrap();
        let expected = [part1, part2].concat();
        assert_eq!(out, expected);

        let warnings = cat.take_warnings();
        assert!(
            warnings.iter().any(|w| w.contains("base_archive_uid")),
            "expected base_archive_uid warning, got {warnings:?}"
        );
    }

    #[test]
    fn enforces_signature_policy_and_rejects_archive_without_catalog() {
        let dir_nocat = TempDir::new().unwrap();
        let uid = [0x55u8; 32];
        let mut hc = default_header_template(
            PayloadKind::Raw,
            4,
            "no-cat".to_owned(),
            uid,
            [0u8; 32],
            1_718_400_000,
        );
        hc.flags = FLAG_END;
        let (content_frame, _, _) =
            build_record::<fn(&[u8; 32]) -> [u8; 72]>(&hc, b"raw-bytes", None).unwrap();
        {
            let mut w = SpoolWriter::open(dir_nocat.path()).unwrap();
            w.write_record(&content_frame).unwrap();
            w.write_filemark(1).unwrap();
        }
        let mut r = CatalogReader::from_sources(
            vec![MediaSource::Spool(dir_nocat.path().to_path_buf())],
            SignaturePolicy::IntegrityOnly,
        )
        .unwrap();
        let mut buf = Vec::new();
        let err = r.read_to_end(&mut buf).unwrap_err();
        assert!(
            err.to_string().contains("archive has no catalog"),
            "unexpected error: {err}"
        );

        // Signed catalog verified with trusted key and warned without key.
        let dir_signed = TempDir::new().unwrap();
        let sec = load_signify_secret_key(&keys_dir().join("test_nopass.sec"), None).unwrap();
        let pubkey = load_signify_public_key(&keys_dir().join("test_nopass.pub")).unwrap();
        let mut hcat = default_header_template(
            PayloadKind::Pax,
            4,
            "signed-cat".to_owned(),
            [0x77u8; 32],
            [0u8; 32],
            1_718_400_000,
        );
        hcat.channel_type = ChannelType::Catalog;
        hcat.slice_seq_num = 0;
        hcat.flags = FLAG_END | FLAG_SIGNED;
        let payload = b"/neotape-plan/1\0\n";
        let (signed_rec, _, _) = build_record(
            &hcat,
            payload,
            Some(|fh: &[u8; 32]| sign_frame_hash(&sec, fh)),
        )
        .unwrap();
        {
            let mut w = SpoolWriter::open(dir_signed.path()).unwrap();
            w.write_record(&signed_rec).unwrap();
            w.write_filemark(1).unwrap();
        }

        // Verified with RequireSigned succeeds cleanly with no unverified warning.
        let mut ring = TrustedKeyRing::new();
        ring.insert(pubkey).unwrap();
        let mut verified = CatalogReader::from_sources(
            vec![MediaSource::Spool(dir_signed.path().to_path_buf())],
            SignaturePolicy::RequireSigned(ring),
        )
        .unwrap();
        let mut out = Vec::new();
        verified.read_to_end(&mut out).unwrap();
        assert_eq!(out, payload);
        assert_eq!(verified.take_warnings(), Vec::<String>::new());

        // Without key: succeeds with unverified warning.
        let mut unverified = CatalogReader::from_sources(
            vec![MediaSource::Spool(dir_signed.path().to_path_buf())],
            SignaturePolicy::IntegrityOnly,
        )
        .unwrap();
        out.clear();
        unverified.read_to_end(&mut out).unwrap();
        assert_eq!(out, payload);
        assert!(
            unverified
                .take_warnings()
                .iter()
                .any(|w| w.contains("not authenticated"))
        );
    }
}
