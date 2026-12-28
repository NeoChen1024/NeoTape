//! Off-media archive summary report (`neotape-summary/1`) tracking and JSON serialization.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::common::{
    CREATED_UTC_UNSPECIFIED, format_utc_iso8601, hex_decode_fixed, hex_encode,
};
use crate::format::{
    ArchiveUid, ChannelType, Hash, MAX_BLOCK_SIZE_KIB, MIN_BLOCK_SIZE_KIB, PayloadKind,
};
use crate::resume::ResumePoint;

/// Schema version tag emitted in `"format"`.
pub const SUMMARY_FORMAT_VERSION: &str = "neotape-summary/1";

/// Archive-constant metadata recorded in an off-media summary report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveSummaryIdentity {
    pub archive_uid: ArchiveUid,
    pub base_archive_uid: ArchiveUid,
    pub archive_name: String,
    pub created_utc: i64,
    pub payload_kind: PayloadKind,
    pub volume_block_size_kib: u16,
    pub sign_key_id: Option<[u8; 8]>,
    pub plan_blake3: Option<Hash>,
}

/// Physical/logical statistics for one backend volume (`volume_seq >= 1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeSummaryEntry {
    pub volume_seq: u64,
    pub frames: u64,
    pub record_bytes: u64,
    pub start_global_seq: u64,
    pub end_global_seq: u64,
    pub has_catalog: bool,
    pub has_archive_end: bool,
    pub slices: Vec<u64>,
}

/// Placement and logical counters for either `ch_catalog` (`slice_seq = 0`) or one content slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamPlacement {
    pub slice_seq: u64,
    pub start_volume_seq: u64,
    pub end_volume_seq: Option<u64>,
    pub start_archive_file_offset: Option<u64>,
    pub start_media_file_num: Option<u64>,
    pub start_global_seq: u64,
    pub end_global_seq: u64,
    pub frames: u64,
    pub payload_bytes: Option<u64>,
}

/// Placement of the final `archive_end` control frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveEndPlacement {
    pub volume_seq: u64,
    pub archive_file_offset: Option<u64>,
    pub media_file_num: Option<u64>,
    pub global_seq: u64,
}

/// One validated/acknowledged frame fed into [`SummaryTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObservedFrame {
    pub volume_seq: u64,
    pub media_file_num: Option<u64>,
    pub global_seq: u64,
    pub slice_seq: u64,
    pub channel_type: ChannelType,
    pub payload_bytes: u64,
    pub record_bytes: u64,
    pub is_replay: bool,
}

/// Complete off-media summary report (`neotape-summary/1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveSummary {
    pub source: String,
    pub partial_history: bool,
    pub identity: ArchiveSummaryIdentity,
    pub has_catalog: bool,
    pub total_slices: u64,
    pub total_content_bytes: u64,
    pub total_frames: u64,
    pub archive_digest: Hash,
    pub volumes: Vec<VolumeSummaryEntry>,
    pub catalog: Option<StreamPlacement>,
    pub slices: Vec<StreamPlacement>,
    pub archive_end: ArchiveEndPlacement,
}

#[derive(Debug)]
struct VolumeAcc {
    entry: VolumeSummaryEntry,
    last_stream: Option<(ChannelType, u64)>,
    next_archive_file_offset: u64,
}

/// Incremental tracker assembling an [`ArchiveSummary`] from acknowledged or scanned frames.
#[derive(Debug)]
pub struct SummaryTracker {
    source: String,
    identity: ArchiveSummaryIdentity,
    partial_history: bool,
    resumed_volume: Option<u64>,
    volumes: BTreeMap<u64, VolumeAcc>,
    catalog: Option<StreamPlacement>,
    slices: BTreeMap<u64, StreamPlacement>,
    archive_end: Option<ArchiveEndPlacement>,
}

impl SummaryTracker {
    #[must_use]
    pub fn new(source: impl Into<String>, identity: ArchiveSummaryIdentity) -> Self {
        Self {
            source: source.into(),
            identity,
            partial_history: false,
            resumed_volume: None,
            volumes: BTreeMap::new(),
            catalog: None,
            slices: BTreeMap::new(),
            archive_end: None,
        }
    }

    /// Seed pre-resume catalog and slice metadata from `.resume` checkpoints when continuing
    /// an archive at `resume_from_slice` (`first_resumed_global_seq > 1`).
    pub fn seed_from_resume(
        &mut self,
        prior_points: &[ResumePoint],
        resume_from_slice: u64,
        first_resumed_global_seq: u64,
        first_resumed_content_bytes: u64,
    ) {
        if first_resumed_global_seq <= 1 {
            return;
        }
        self.partial_history = true;

        // If slice 1 started after global frame 1, frames 1..(slice1_gseq) were the leading catalog.
        let catalog_end_gseq = prior_points
            .first()
            .map_or(first_resumed_global_seq - 1, |p| p.global_seq.saturating_sub(1));
        if catalog_end_gseq >= 1 {
            let first_slice_vol = prior_points.first().map(|p| p.volume);
            self.catalog = Some(StreamPlacement {
                slice_seq: 0,
                start_volume_seq: 1,
                end_volume_seq: if first_slice_vol == Some(1) {
                    Some(1)
                } else {
                    None
                },
                start_archive_file_offset: Some(0),
                start_media_file_num: None,
                start_global_seq: 1,
                end_global_seq: catalog_end_gseq,
                frames: catalog_end_gseq,
                payload_bytes: None,
            });
        }

        // Reconstruct prior completed slices `< resume_from_slice`.
        let completed: Vec<&ResumePoint> = prior_points
            .iter()
            .filter(|p| p.slice < resume_from_slice)
            .collect();
        for (idx, pt) in completed.iter().enumerate() {
            let (next_gseq, next_bytes, next_vol) = if let Some(next) = completed.get(idx + 1) {
                (next.global_seq, next.content_bytes, Some(next.volume))
            } else {
                (
                    first_resumed_global_seq,
                    first_resumed_content_bytes,
                    prior_points
                        .iter()
                        .find(|p| p.slice == resume_from_slice)
                        .map(|p| p.volume),
                )
            };
            if next_gseq <= pt.global_seq {
                continue;
            }
            let end_gseq = next_gseq - 1;
            let end_vol = if next_vol == Some(pt.volume) {
                Some(pt.volume)
            } else {
                None
            };
            self.slices.insert(
                pt.slice,
                StreamPlacement {
                    slice_seq: pt.slice,
                    start_volume_seq: pt.volume,
                    end_volume_seq: end_vol,
                    start_archive_file_offset: None,
                    start_media_file_num: None,
                    start_global_seq: pt.global_seq,
                    end_global_seq: end_gseq,
                    frames: end_gseq - pt.global_seq + 1,
                    payload_bytes: Some(next_bytes.saturating_sub(pt.content_bytes)),
                },
            );
        }
    }

    /// Record one committed (writer ACK) or validated (scanner) frame.
    pub fn observe_frame(&mut self, obs: ObservedFrame) {
        if self.partial_history && self.resumed_volume.is_none() {
            // The first volume observed after a resume may already hold pre-resume tape files,
            // so per-volume archive file offsets on that volume are unknown (null).
            self.resumed_volume = Some(obs.volume_seq);
        }
        let stream_key = (obs.channel_type, obs.slice_seq);
        let vol_acc = self
            .volumes
            .entry(obs.volume_seq)
            .or_insert_with(|| VolumeAcc {
                entry: VolumeSummaryEntry {
                    volume_seq: obs.volume_seq,
                    frames: 0,
                    record_bytes: 0,
                    start_global_seq: obs.global_seq,
                    end_global_seq: obs.global_seq,
                    has_catalog: false,
                    has_archive_end: false,
                    slices: Vec::new(),
                },
                last_stream: None,
                next_archive_file_offset: 0,
            });

        let cur_offset = match vol_acc.last_stream {
            None => {
                vol_acc.last_stream = Some(stream_key);
                vol_acc.next_archive_file_offset = 1;
                0
            }
            Some(prev) if prev == stream_key => vol_acc.next_archive_file_offset - 1,
            Some(_) => {
                let off = vol_acc.next_archive_file_offset;
                vol_acc.last_stream = Some(stream_key);
                vol_acc.next_archive_file_offset += 1;
                off
            }
        };
        let reported_offset = if self.resumed_volume == Some(obs.volume_seq) {
            None
        } else {
            Some(cur_offset)
        };

        vol_acc.entry.frames += 1;
        vol_acc.entry.record_bytes = vol_acc.entry.record_bytes.saturating_add(obs.record_bytes);
        vol_acc.entry.start_global_seq = vol_acc.entry.start_global_seq.min(obs.global_seq);
        vol_acc.entry.end_global_seq = vol_acc.entry.end_global_seq.max(obs.global_seq);

        match obs.channel_type {
            ChannelType::Catalog => {
                vol_acc.entry.has_catalog = true;
                update_stream_placement(&mut self.catalog, obs, reported_offset);
            }
            ChannelType::Content => {
                if vol_acc.entry.slices.last().copied() != Some(obs.slice_seq)
                    && !vol_acc.entry.slices.contains(&obs.slice_seq)
                {
                    vol_acc.entry.slices.push(obs.slice_seq);
                }
                let slot = self.slices.get_mut(&obs.slice_seq);
                if let Some(existing) = slot {
                    existing.end_volume_seq = Some(obs.volume_seq);
                    existing.end_global_seq = existing.end_global_seq.max(obs.global_seq);
                    if !obs.is_replay {
                        existing.frames += 1;
                        if let Some(ref mut pb) = existing.payload_bytes {
                            *pb = pb.saturating_add(obs.payload_bytes);
                        }
                    }
                } else {
                    self.slices.insert(
                        obs.slice_seq,
                        StreamPlacement {
                            slice_seq: obs.slice_seq,
                            start_volume_seq: obs.volume_seq,
                            end_volume_seq: Some(obs.volume_seq),
                            start_archive_file_offset: reported_offset,
                            start_media_file_num: obs.media_file_num,
                            start_global_seq: obs.global_seq,
                            end_global_seq: obs.global_seq,
                            frames: u64::from(!obs.is_replay),
                            payload_bytes: Some(if obs.is_replay { 0 } else { obs.payload_bytes }),
                        },
                    );
                }
            }
            ChannelType::ArchiveEnd => {
                vol_acc.entry.has_archive_end = true;
                self.archive_end = Some(ArchiveEndPlacement {
                    volume_seq: obs.volume_seq,
                    archive_file_offset: reported_offset,
                    media_file_num: obs.media_file_num,
                    global_seq: obs.global_seq,
                });
            }
        }
    }

    /// Finalize the summary once `archive_end` has been observed.
    pub fn finish(
        self,
        total_slices: u64,
        total_content_bytes: u64,
        archive_digest: Hash,
    ) -> Result<ArchiveSummary, String> {
        let Some(archive_end) = self.archive_end else {
            return Err("cannot finalize archive summary before archive_end".to_owned());
        };
        let volumes = self.volumes.into_values().map(|v| v.entry).collect();
        let slices = self.slices.into_values().collect();
        Ok(ArchiveSummary {
            source: self.source,
            partial_history: self.partial_history,
            identity: self.identity,
            has_catalog: self.catalog.is_some(),
            total_slices,
            total_content_bytes,
            total_frames: archive_end.global_seq,
            archive_digest,
            volumes,
            catalog: self.catalog,
            slices,
            archive_end,
        })
    }
}

fn update_stream_placement(
    slot: &mut Option<StreamPlacement>,
    obs: ObservedFrame,
    archive_file_offset: Option<u64>,
) {
    if let Some(existing) = slot.as_mut() {
        existing.end_volume_seq = Some(obs.volume_seq);
        existing.end_global_seq = existing.end_global_seq.max(obs.global_seq);
        if !obs.is_replay {
            existing.frames += 1;
            if let Some(ref mut pb) = existing.payload_bytes {
                *pb = pb.saturating_add(obs.payload_bytes);
            }
        }
    } else {
        *slot = Some(StreamPlacement {
            slice_seq: obs.slice_seq,
            start_volume_seq: obs.volume_seq,
            end_volume_seq: Some(obs.volume_seq),
            start_archive_file_offset: archive_file_offset,
            start_media_file_num: obs.media_file_num,
            start_global_seq: obs.global_seq,
            end_global_seq: obs.global_seq,
            frames: u64::from(!obs.is_replay),
            payload_bytes: Some(if obs.is_replay { 0 } else { obs.payload_bytes }),
        });
    }
}

fn payload_kind_str(kind: PayloadKind) -> &'static str {
    match kind {
        PayloadKind::Raw => "payload_raw",
        PayloadKind::Pax => "payload_pax",
    }
}

fn parse_payload_kind_str(s: &str) -> Result<PayloadKind, String> {
    match s {
        "payload_raw" => Ok(PayloadKind::Raw),
        "payload_pax" => Ok(PayloadKind::Pax),
        other => Err(format!("invalid payload_kind {other:?}")),
    }
}

#[derive(Serialize, Deserialize)]
struct ArchiveSummarySectionWire {
    archive_uid: String,
    base_archive_uid: Option<String>,
    archive_name: String,
    created_utc: Option<String>,
    created_utc_epoch: Option<i64>,
    payload_kind: String,
    volume_block_bytes: u64,
    sign_key_id: Option<String>,
    plan_blake3: Option<String>,
    has_catalog: bool,
    total_slices: u64,
    total_content_bytes: u64,
    total_frames: u64,
    archive_digest: String,
}

#[derive(Serialize, Deserialize)]
struct CatalogPlacementWire {
    start_volume_seq: u64,
    end_volume_seq: Option<u64>,
    start_archive_file_offset: Option<u64>,
    start_media_file_num: Option<u64>,
    start_global_seq: u64,
    end_global_seq: u64,
    frames: u64,
    payload_bytes: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct SlicePlacementWire {
    slice_seq: u64,
    #[serde(flatten)]
    placement: CatalogPlacementWire,
}

impl From<&StreamPlacement> for CatalogPlacementWire {
    fn from(sp: &StreamPlacement) -> Self {
        Self {
            start_volume_seq: sp.start_volume_seq,
            end_volume_seq: sp.end_volume_seq,
            start_archive_file_offset: sp.start_archive_file_offset,
            start_media_file_num: sp.start_media_file_num,
            start_global_seq: sp.start_global_seq,
            end_global_seq: sp.end_global_seq,
            frames: sp.frames,
            payload_bytes: sp.payload_bytes,
        }
    }
}

impl From<CatalogPlacementWire> for StreamPlacement {
    fn from(w: CatalogPlacementWire) -> Self {
        Self {
            slice_seq: 0,
            start_volume_seq: w.start_volume_seq,
            end_volume_seq: w.end_volume_seq,
            start_archive_file_offset: w.start_archive_file_offset,
            start_media_file_num: w.start_media_file_num,
            start_global_seq: w.start_global_seq,
            end_global_seq: w.end_global_seq,
            frames: w.frames,
            payload_bytes: w.payload_bytes,
        }
    }
}

impl From<&StreamPlacement> for SlicePlacementWire {
    fn from(sp: &StreamPlacement) -> Self {
        Self {
            slice_seq: sp.slice_seq,
            placement: CatalogPlacementWire::from(sp),
        }
    }
}

impl From<SlicePlacementWire> for StreamPlacement {
    fn from(w: SlicePlacementWire) -> Self {
        let mut sp = StreamPlacement::from(w.placement);
        sp.slice_seq = w.slice_seq;
        sp
    }
}

#[derive(Serialize, Deserialize)]
struct SummaryReportWire {
    format: String,
    source: String,
    partial_history: bool,
    archive: ArchiveSummarySectionWire,
    volumes: Vec<VolumeSummaryEntry>,
    catalog: Option<CatalogPlacementWire>,
    slices: Vec<SlicePlacementWire>,
    archive_end: ArchiveEndPlacement,
}

impl ArchiveSummary {
    /// Render the canonical `neotape-summary/1` JSON document with trailing newline.
    #[must_use]
    pub fn to_json(&self) -> String {
        let id = &self.identity;
        let (created_utc, created_utc_epoch) = if id.created_utc == CREATED_UTC_UNSPECIFIED {
            (None, None)
        } else {
            (Some(format_utc_iso8601(id.created_utc)), Some(id.created_utc))
        };
        let wire = SummaryReportWire {
            format: SUMMARY_FORMAT_VERSION.to_owned(),
            source: self.source.clone(),
            partial_history: self.partial_history,
            archive: ArchiveSummarySectionWire {
                archive_uid: hex_encode(&id.archive_uid),
                base_archive_uid: (id.base_archive_uid != [0u8; 32])
                    .then(|| hex_encode(&id.base_archive_uid)),
                archive_name: id.archive_name.clone(),
                created_utc,
                created_utc_epoch,
                payload_kind: payload_kind_str(id.payload_kind).to_owned(),
                volume_block_bytes: u64::from(id.volume_block_size_kib) * 1024,
                sign_key_id: id.sign_key_id.map(|k| hex_encode(&k)),
                plan_blake3: id.plan_blake3.map(|h| hex_encode(&h)),
                has_catalog: self.has_catalog,
                total_slices: self.total_slices,
                total_content_bytes: self.total_content_bytes,
                total_frames: self.total_frames,
                archive_digest: hex_encode(&self.archive_digest),
            },
            volumes: self.volumes.clone(),
            catalog: self.catalog.as_ref().map(CatalogPlacementWire::from),
            slices: self.slices.iter().map(SlicePlacementWire::from).collect(),
            archive_end: self.archive_end,
        };
        let mut json = serde_json::to_string_pretty(&wire)
            .expect("ArchiveSummary JSON serialization is infallible");
        json.push('\n');
        json
    }

    /// Parse and validate a `neotape-summary/1` JSON document.
    pub fn from_json(json: &str) -> Result<Self, String> {
        let wire: SummaryReportWire =
            serde_json::from_str(json).map_err(|e| format!("invalid summary JSON: {e}"))?;
        if wire.format != SUMMARY_FORMAT_VERSION {
            return Err(format!(
                "unsupported summary format {:?}, expected {:?}",
                wire.format, SUMMARY_FORMAT_VERSION
            ));
        }
        let a = wire.archive;
        let archive_uid =
            hex_decode_fixed::<32>(&a.archive_uid, "archive_uid").map_err(|e| e.to_string())?;
        let base_archive_uid = match a.base_archive_uid {
            Some(hex) => hex_decode_fixed::<32>(&hex, "base_archive_uid")
                .map_err(|e| e.to_string())?,
            None => [0u8; 32],
        };
        let sign_key_id = match a.sign_key_id {
            Some(hex) => Some(
                hex_decode_fixed::<8>(&hex, "sign_key_id").map_err(|e| e.to_string())?,
            ),
            None => None,
        };
        let plan_blake3 = match a.plan_blake3 {
            Some(hex) => Some(
                hex_decode_fixed::<32>(&hex, "plan_blake3").map_err(|e| e.to_string())?,
            ),
            None => None,
        };
        let archive_digest = hex_decode_fixed::<32>(&a.archive_digest, "archive_digest")
            .map_err(|e| e.to_string())?;
        if a.volume_block_bytes % 1024 != 0 {
            return Err(format!(
                "volume_block_bytes {} is not a multiple of 1024",
                a.volume_block_bytes
            ));
        }
        let kib = u16::try_from(a.volume_block_bytes / 1024).map_err(|_| {
            format!("volume_block_bytes {} out of range", a.volume_block_bytes)
        })?;
        if !(MIN_BLOCK_SIZE_KIB..=MAX_BLOCK_SIZE_KIB).contains(&kib) {
            return Err(format!(
                "volume_block_bytes {} out of range ({}..={} KiB)",
                a.volume_block_bytes, MIN_BLOCK_SIZE_KIB, MAX_BLOCK_SIZE_KIB
            ));
        }
        let created_utc = match (a.created_utc, a.created_utc_epoch) {
            (None, None) => CREATED_UTC_UNSPECIFIED,
            (Some(iso), Some(epoch)) => {
                if epoch == CREATED_UTC_UNSPECIFIED {
                    return Err("created_utc_epoch cannot be i64::MIN".to_owned());
                }
                let expected = format_utc_iso8601(epoch);
                if iso != expected {
                    return Err(format!(
                        "created_utc {iso:?} does not match created_utc_epoch {epoch} ({expected:?})"
                    ));
                }
                epoch
            }
            _ => {
                return Err(
                    "created_utc and created_utc_epoch must both be null or both be set".to_owned(),
                );
            }
        };
        let summary = Self {
            source: wire.source,
            partial_history: wire.partial_history,
            identity: ArchiveSummaryIdentity {
                archive_uid,
                base_archive_uid,
                archive_name: a.archive_name,
                created_utc,
                payload_kind: parse_payload_kind_str(&a.payload_kind)?,
                volume_block_size_kib: kib,
                sign_key_id,
                plan_blake3,
            },
            has_catalog: a.has_catalog,
            total_slices: a.total_slices,
            total_content_bytes: a.total_content_bytes,
            total_frames: a.total_frames,
            archive_digest,
            volumes: wire.volumes,
            catalog: wire.catalog.map(StreamPlacement::from),
            slices: wire.slices.into_iter().map(StreamPlacement::from).collect(),
            archive_end: wire.archive_end,
        };
        summary.validate()?;
        Ok(summary)
    }

    /// Enforce internal cross-field consistency invariants on a decoded or constructed summary.
    pub fn validate(&self) -> Result<(), String> {
        if self.source.is_empty() {
            return Err("summary source must not be empty".to_owned());
        }
        if self.identity.archive_uid == [0u8; 32] {
            return Err("archive_uid must not be all zero".to_owned());
        }
        if self.has_catalog != self.catalog.is_some() {
            return Err("has_catalog disagrees with catalog presence".to_owned());
        }
        if self.archive_end.global_seq == 0 {
            return Err("archive_end global_seq must be >= 1".to_owned());
        }
        if self.total_frames != self.archive_end.global_seq {
            return Err(format!(
                "total_frames ({}) must equal archive_end.global_seq ({})",
                self.total_frames, self.archive_end.global_seq
            ));
        }
        if u64::try_from(self.slices.len()).unwrap_or(u64::MAX) != self.total_slices {
            return Err(format!(
                "slices length ({}) does not match total_slices ({})",
                self.slices.len(),
                self.total_slices
            ));
        }
        let mut prev_end_gseq = 0u64;
        if let Some(ref cat) = self.catalog {
            validate_stream_placement(cat, 0, self.archive_end.global_seq, "catalog")?;
            if cat.start_global_seq != 1 {
                return Err(format!(
                    "catalog must start at global_seq 1, got {}",
                    cat.start_global_seq
                ));
            }
            prev_end_gseq = cat.end_global_seq;
        }
        let mut all_payloads_known = true;
        let mut payload_sum = 0u64;
        for (idx, sp) in self.slices.iter().enumerate() {
            let expected_slice = u64::try_from(idx + 1).expect("usize fits in u64");
            validate_stream_placement(sp, expected_slice, self.archive_end.global_seq, "slice")?;
            if sp.start_global_seq <= prev_end_gseq {
                return Err(format!(
                    "slice {expected_slice} start_global_seq ({}) overlaps previous end ({prev_end_gseq})",
                    sp.start_global_seq
                ));
            }
            prev_end_gseq = sp.end_global_seq;
            match sp.payload_bytes {
                Some(b) => payload_sum = payload_sum.saturating_add(b),
                None => all_payloads_known = false,
            }
        }
        if all_payloads_known && payload_sum != self.total_content_bytes {
            return Err(format!(
                "sum of slice payload_bytes ({payload_sum}) does not match total_content_bytes ({})",
                self.total_content_bytes
            ));
        }
        self.validate_volumes()
    }

    fn validate_volumes(&self) -> Result<(), String> {
        if self.volumes.is_empty() {
            return Err("volumes list must not be empty".to_owned());
        }
        let block_bytes = u64::from(self.identity.volume_block_size_kib) * 1024;
        let mut prev_vol: Option<u64> = None;
        let mut saw_matching_end_vol = false;
        for v in &self.volumes {
            if prev_vol.is_some_and(|p| v.volume_seq <= p) {
                return Err(format!(
                    "volumes must have strictly increasing volume_seq (got {})",
                    v.volume_seq
                ));
            }
            prev_vol = Some(v.volume_seq);
            if v.frames == 0 {
                return Err(format!("volume {} must have frames >= 1", v.volume_seq));
            }
            if v.record_bytes != v.frames.saturating_mul(block_bytes) {
                return Err(format!(
                    "volume {} record_bytes ({}) != frames ({}) * block_bytes ({block_bytes})",
                    v.volume_seq, v.record_bytes, v.frames
                ));
            }
            if v.start_global_seq == 0
                || v.start_global_seq > v.end_global_seq
                || v.end_global_seq > self.archive_end.global_seq
            {
                return Err(format!(
                    "volume {} has invalid global_seq range {}..={}",
                    v.volume_seq, v.start_global_seq, v.end_global_seq
                ));
            }
            let mut prev_sl = 0u64;
            for &s in &v.slices {
                if s == 0 || s > self.total_slices || s <= prev_sl {
                    return Err(format!(
                        "volume {} has invalid or non-increasing slice entry {s}",
                        v.volume_seq
                    ));
                }
                prev_sl = s;
            }
            // A lost ACK on `archive_end` can leave a physical copy on two consecutive volumes,
            // so multiple volumes may set `has_archive_end = true` as long as `archive_end.volume_seq`
            // is one of them.
            if v.has_archive_end && v.volume_seq == self.archive_end.volume_seq {
                saw_matching_end_vol = true;
            }
        }
        if !saw_matching_end_vol {
            return Err(format!(
                "no volume with volume_seq={} marks has_archive_end=true",
                self.archive_end.volume_seq
            ));
        }
        Ok(())
    }
}

fn validate_stream_placement(
    sp: &StreamPlacement,
    expected_slice: u64,
    archive_end_gseq: u64,
    label: &str,
) -> Result<(), String> {
    if sp.slice_seq != expected_slice {
        return Err(format!(
            "{label} slice_seq {} does not match expected {expected_slice}",
            sp.slice_seq
        ));
    }
    if sp.end_volume_seq.is_some_and(|e| e < sp.start_volume_seq) {
        return Err(format!(
            "{label} {expected_slice} end_volume_seq precedes start_volume_seq"
        ));
    }
    if sp.start_global_seq == 0
        || sp.start_global_seq > sp.end_global_seq
        || sp.end_global_seq >= archive_end_gseq
    {
        return Err(format!(
            "{label} {expected_slice} has invalid global_seq range {}..={}",
            sp.start_global_seq, sp.end_global_seq
        ));
    }
    let expected_frames = sp.end_global_seq - sp.start_global_seq + 1;
    if sp.frames != expected_frames {
        return Err(format!(
            "{label} {expected_slice} frames ({}) != global_seq span ({expected_frames})",
            sp.frames
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_identity() -> ArchiveSummaryIdentity {
        ArchiveSummaryIdentity {
            archive_uid: [0x11u8; 32],
            base_archive_uid: [0u8; 32],
            archive_name: "demo\"quote".to_owned(),
            created_utc: 1_718_400_000,
            payload_kind: PayloadKind::Pax,
            volume_block_size_kib: 4,
            sign_key_id: Some([0xABu8; 8]),
            plan_blake3: Some([0xCDu8; 32]),
        }
    }

    #[test]
    fn tracks_multi_volume_replays_offsets_and_renders_valid_json() {
        let mut t = SummaryTracker::new("scan", sample_identity());
        // Vol 1: catalog at media file 1 (archive offset 0), slice 1 at media file 2 (offset 1),
        // slice 2 start at media file 3 (offset 2).
        t.observe_frame(ObservedFrame {
            volume_seq: 1,
            media_file_num: Some(1),
            global_seq: 1,
            slice_seq: 0,
            channel_type: ChannelType::Catalog,
            payload_bytes: 500,
            record_bytes: 4096,
            is_replay: false,
        });
        t.observe_frame(ObservedFrame {
            volume_seq: 1,
            media_file_num: Some(2),
            global_seq: 2,
            slice_seq: 1,
            channel_type: ChannelType::Content,
            payload_bytes: 3584,
            record_bytes: 4096,
            is_replay: false,
        });
        t.observe_frame(ObservedFrame {
            volume_seq: 1,
            media_file_num: Some(3),
            global_seq: 3,
            slice_seq: 2,
            channel_type: ChannelType::Content,
            payload_bytes: 3584,
            record_bytes: 4096,
            is_replay: false,
        });
        // Vol 2: replays global_seq=3 (slice 2 at offset 0), finishes slice 2, then archive_end at offset 1.
        t.observe_frame(ObservedFrame {
            volume_seq: 2,
            media_file_num: Some(0),
            global_seq: 3,
            slice_seq: 2,
            channel_type: ChannelType::Content,
            payload_bytes: 3584,
            record_bytes: 4096,
            is_replay: true,
        });
        t.observe_frame(ObservedFrame {
            volume_seq: 2,
            media_file_num: Some(0),
            global_seq: 4,
            slice_seq: 2,
            channel_type: ChannelType::Content,
            payload_bytes: 100,
            record_bytes: 4096,
            is_replay: false,
        });
        t.observe_frame(ObservedFrame {
            volume_seq: 2,
            media_file_num: Some(1),
            global_seq: 5,
            slice_seq: 0,
            channel_type: ChannelType::ArchiveEnd,
            payload_bytes: 0,
            record_bytes: 4096,
            is_replay: false,
        });

        let summary = t.finish(2, 3584 + 3584 + 100, [0x99u8; 32]).unwrap();
        assert!(!summary.partial_history);
        assert_eq!(summary.volumes.len(), 2);
        assert_eq!(summary.volumes[0].frames, 3);
        assert_eq!(summary.volumes[0].slices, vec![1, 2]);
        assert_eq!(summary.volumes[1].frames, 3); // includes physical replay record on vol 2
        assert_eq!(summary.volumes[1].slices, vec![2]);
        assert_eq!(summary.slices.len(), 2);
        assert_eq!(summary.slices[1].frames, 2); // logical count does not double-count replay
        assert_eq!(summary.slices[1].payload_bytes, Some(3684));
        assert_eq!(summary.slices[1].start_volume_seq, 1);
        assert_eq!(summary.slices[1].end_volume_seq, Some(2));
        assert_eq!(summary.slices[1].start_archive_file_offset, Some(2));
        assert_eq!(summary.slices[1].start_media_file_num, Some(3));
        assert_eq!(summary.archive_end.archive_file_offset, Some(1));
        assert_eq!(summary.archive_end.media_file_num, Some(1));

        let json = summary.to_json();
        assert!(json.contains("\"format\": \"neotape-summary/1\""));
        assert!(json.contains("\"archive_name\": \"demo\\\"quote\""));
        assert!(json.contains("\"catalog\": {"));
        assert!(json.contains("\"total_frames\": 5"));
        let parsed = ArchiveSummary::from_json(&json).unwrap();
        assert_eq!(parsed, summary);
        assert!(ArchiveSummary::from_json("{\"format\":\"other/1\"}").is_err());
    }

    #[test]
    fn seed_from_resume_marks_partial_history_and_reconstructs_prior_slices() {
        let mut t = SummaryTracker::new("archiver", sample_identity());
        let points = vec![
            ResumePoint {
                slice: 1,
                global_seq: 3,
                volume: 1,
                content_bytes: 0,
                archive_digest: [0x01; 32],
            },
            ResumePoint {
                slice: 2,
                global_seq: 10,
                volume: 1,
                content_bytes: 12_000,
                archive_digest: [0x02; 32],
            },
            ResumePoint {
                slice: 3,
                global_seq: 18,
                volume: 2,
                content_bytes: 28_000,
                archive_digest: [0x03; 32],
            },
        ];
        t.seed_from_resume(&points, 3, 18, 28_000);
        t.observe_frame(ObservedFrame {
            volume_seq: 2,
            media_file_num: None,
            global_seq: 18,
            slice_seq: 3,
            channel_type: ChannelType::Content,
            payload_bytes: 512,
            record_bytes: 4096,
            is_replay: false,
        });
        t.observe_frame(ObservedFrame {
            volume_seq: 2,
            media_file_num: None,
            global_seq: 19,
            slice_seq: 0,
            channel_type: ChannelType::ArchiveEnd,
            payload_bytes: 0,
            record_bytes: 4096,
            is_replay: false,
        });
        let s = t.finish(3, 28_512, [0x77; 32]).unwrap();
        assert!(s.partial_history);
        let cat = s.catalog.as_ref().unwrap();
        assert_eq!((cat.start_global_seq, cat.end_global_seq, cat.frames, cat.payload_bytes), (1, 2, 2, None));
        assert_eq!(s.slices.len(), 3);
        assert_eq!(s.slices[0].end_volume_seq, Some(1));
        assert_eq!(s.slices[0].payload_bytes, Some(12_000));
        assert_eq!(s.slices[1].end_volume_seq, None);
        assert_eq!(s.slices[1].payload_bytes, Some(16_000));
        assert_eq!(s.slices[2].start_volume_seq, 2);
        assert_eq!(s.slices[2].end_volume_seq, Some(2));
        assert_eq!(s.slices[2].start_archive_file_offset, None);
        assert_eq!(s.slices[2].payload_bytes, Some(512));
        assert_eq!(s.archive_end.archive_file_offset, None);
        assert_eq!(ArchiveSummary::from_json(&s.to_json()).unwrap(), s);
    }

    #[test]
    fn from_json_rejects_inconsistent_summary_fields() {
        let mut t = SummaryTracker::new("scan", sample_identity());
        t.observe_frame(ObservedFrame {
            volume_seq: 1,
            media_file_num: Some(0),
            global_seq: 1,
            slice_seq: 1,
            channel_type: ChannelType::Content,
            payload_bytes: 512,
            record_bytes: 4096,
            is_replay: false,
        });
        t.observe_frame(ObservedFrame {
            volume_seq: 1,
            media_file_num: Some(1),
            global_seq: 2,
            slice_seq: 0,
            channel_type: ChannelType::ArchiveEnd,
            payload_bytes: 0,
            record_bytes: 4096,
            is_replay: false,
        });
        let valid_json = t.finish(1, 512, [0x22; 32]).unwrap().to_json();
        assert!(ArchiveSummary::from_json(&valid_json).is_ok());

        let cases = [
            // All-zero archive_uid
            valid_json.replace(&"11".repeat(32), &"00".repeat(32)),
            // has_catalog=true while catalog is null
            valid_json.replace("\"has_catalog\": false", "\"has_catalog\": true"),
            // total_slices disagrees with slices array length
            valid_json.replace("\"total_slices\": 1", "\"total_slices\": 2"),
            // total_content_bytes disagrees with slice payload_bytes sum
            valid_json.replace("\"total_content_bytes\": 512", "\"total_content_bytes\": 999"),
            // record_bytes disagrees with frames * block_bytes
            valid_json.replace("\"record_bytes\": 8192", "\"record_bytes\": 4096"),
            // created_utc string disagrees with created_utc_epoch
            valid_json.replace("2024-06-14T21:20:00Z", "2024-06-14T21:20:01Z"),
            // Inverted global_seq range
            valid_json.replace("\"start_global_seq\": 1", "\"start_global_seq\": 5"),
        ];
        for (idx, bad) in cases.iter().enumerate() {
            assert!(
                ArchiveSummary::from_json(bad).is_err(),
                "case {idx} must fail summary consistency validation"
            );
        }

        // Spec allows volume_seq_num=0 (unspecified) and total_slices=0 (empty archive).
        let mut tz = SummaryTracker::new("scan", sample_identity());
        tz.observe_frame(ObservedFrame {
            volume_seq: 0,
            media_file_num: Some(0),
            global_seq: 1,
            slice_seq: 0,
            channel_type: ChannelType::ArchiveEnd,
            payload_bytes: 0,
            record_bytes: 4096,
            is_replay: false,
        });
        let empty = tz.finish(0, 0, [0x33; 32]).unwrap();
        assert_eq!(ArchiveSummary::from_json(&empty.to_json()).unwrap(), empty);

        // Replayed archive_end across two volumes sets has_archive_end=true on both volumes.
        let mut tr = SummaryTracker::new("scan", sample_identity());
        tr.observe_frame(ObservedFrame {
            volume_seq: 1,
            media_file_num: Some(0),
            global_seq: 1,
            slice_seq: 1,
            channel_type: ChannelType::Content,
            payload_bytes: 512,
            record_bytes: 4096,
            is_replay: false,
        });
        tr.observe_frame(ObservedFrame {
            volume_seq: 1,
            media_file_num: Some(1),
            global_seq: 2,
            slice_seq: 0,
            channel_type: ChannelType::ArchiveEnd,
            payload_bytes: 0,
            record_bytes: 4096,
            is_replay: false,
        });
        tr.observe_frame(ObservedFrame {
            volume_seq: 2,
            media_file_num: Some(0),
            global_seq: 2,
            slice_seq: 0,
            channel_type: ChannelType::ArchiveEnd,
            payload_bytes: 0,
            record_bytes: 4096,
            is_replay: true,
        });
        let replayed = tr.finish(1, 512, [0x44; 32]).unwrap();
        assert!(replayed.volumes[0].has_archive_end && replayed.volumes[1].has_archive_end);
        assert_eq!(ArchiveSummary::from_json(&replayed.to_json()).unwrap(), replayed);
    }
}
