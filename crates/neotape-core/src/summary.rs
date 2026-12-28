//! Off-media archive summary report (`neotape-summary/1`) tracking and JSON rendering.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::common::{
    CREATED_UTC_UNSPECIFIED, format_utc_iso8601, hex_encode, json_quote_str,
};
use crate::format::{ArchiveUid, ChannelType, Hash, PayloadKind};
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
#[derive(Debug, Clone, PartialEq, Eq)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    pub source: &'static str,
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
    source: &'static str,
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
    pub fn new(source: &'static str, identity: ArchiveSummaryIdentity) -> Self {
        Self {
            source,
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

fn opt_u64(v: Option<u64>) -> String {
    v.map_or_else(|| "null".to_owned(), |n| n.to_string())
}

fn payload_kind_str(kind: PayloadKind) -> &'static str {
    match kind {
        PayloadKind::Raw => "payload_raw",
        PayloadKind::Pax => "payload_pax",
    }
}

fn write_stream_placement_json(out: &mut String, indent: &str, sp: &StreamPlacement, include_slice: bool) {
    let _ = writeln!(out, "{indent}{{");
    if include_slice {
        let _ = writeln!(out, "{indent}  \"slice_seq\": {},", sp.slice_seq);
    }
    let _ = writeln!(out, "{indent}  \"start_volume_seq\": {},", sp.start_volume_seq);
    let _ = writeln!(out, "{indent}  \"end_volume_seq\": {},", opt_u64(sp.end_volume_seq));
    let _ = writeln!(
        out,
        "{indent}  \"start_archive_file_offset\": {},",
        opt_u64(sp.start_archive_file_offset)
    );
    let _ = writeln!(
        out,
        "{indent}  \"start_media_file_num\": {},",
        opt_u64(sp.start_media_file_num)
    );
    let _ = writeln!(out, "{indent}  \"start_global_seq\": {},", sp.start_global_seq);
    let _ = writeln!(out, "{indent}  \"end_global_seq\": {},", sp.end_global_seq);
    let _ = writeln!(out, "{indent}  \"frames\": {},", sp.frames);
    let _ = writeln!(out, "{indent}  \"payload_bytes\": {}", opt_u64(sp.payload_bytes));
    let _ = write!(out, "{indent}}}");
}

impl ArchiveSummary {
    /// Render the canonical `neotape-summary/1` JSON document.
    #[must_use]
    pub fn to_json(&self) -> String {
        let id = &self.identity;
        let base_json = if id.base_archive_uid == [0u8; 32] {
            "null".to_owned()
        } else {
            json_quote_str(&hex_encode(&id.base_archive_uid))
        };
        let (created_iso, created_epoch) = if id.created_utc == CREATED_UTC_UNSPECIFIED {
            ("null".to_owned(), "null".to_owned())
        } else {
            (
                json_quote_str(&format_utc_iso8601(id.created_utc)),
                id.created_utc.to_string(),
            )
        };
        let sign_key_json = id
            .sign_key_id
            .map_or_else(|| "null".to_owned(), |k| json_quote_str(&hex_encode(&k)));
        let plan_b3_json = id
            .plan_blake3
            .map_or_else(|| "null".to_owned(), |h| json_quote_str(&hex_encode(&h)));

        let mut out = String::with_capacity(1024 + self.slices.len() * 256);
        let _ = writeln!(out, "{{");
        let _ = writeln!(out, "  \"format\": {},", json_quote_str(SUMMARY_FORMAT_VERSION));
        let _ = writeln!(out, "  \"source\": {},", json_quote_str(self.source));
        let _ = writeln!(out, "  \"partial_history\": {},", self.partial_history);
        let _ = writeln!(out, "  \"archive\": {{");
        let _ = writeln!(
            out,
            "    \"archive_uid\": {},",
            json_quote_str(&hex_encode(&id.archive_uid))
        );
        let _ = writeln!(out, "    \"base_archive_uid\": {base_json},");
        let _ = writeln!(out, "    \"archive_name\": {},", json_quote_str(&id.archive_name));
        let _ = writeln!(out, "    \"created_utc\": {created_iso},");
        let _ = writeln!(out, "    \"created_utc_epoch\": {created_epoch},");
        let _ = writeln!(
            out,
            "    \"payload_kind\": {},",
            json_quote_str(payload_kind_str(id.payload_kind))
        );
        let _ = writeln!(
            out,
            "    \"volume_block_bytes\": {},",
            u64::from(id.volume_block_size_kib) * 1024
        );
        let _ = writeln!(out, "    \"sign_key_id\": {sign_key_json},");
        let _ = writeln!(out, "    \"plan_blake3\": {plan_b3_json},");
        let _ = writeln!(out, "    \"has_catalog\": {},", self.has_catalog);
        let _ = writeln!(out, "    \"total_slices\": {},", self.total_slices);
        let _ = writeln!(out, "    \"total_content_bytes\": {},", self.total_content_bytes);
        let _ = writeln!(out, "    \"total_frames\": {},", self.total_frames);
        let _ = writeln!(
            out,
            "    \"archive_digest\": {}",
            json_quote_str(&hex_encode(&self.archive_digest))
        );
        let _ = writeln!(out, "  }},");

        self.write_volumes_json(&mut out);

        if let Some(ref cat) = self.catalog {
            let _ = write!(out, "  \"catalog\": ");
            write_stream_placement_json(&mut out, "  ", cat, false);
            let _ = writeln!(out, ",");
        } else {
            let _ = writeln!(out, "  \"catalog\": null,");
        }

        if self.slices.is_empty() {
            let _ = writeln!(out, "  \"slices\": [],");
        } else {
            let _ = writeln!(out, "  \"slices\": [");
            for (idx, sp) in self.slices.iter().enumerate() {
                write_stream_placement_json(&mut out, "    ", sp, true);
                if idx + 1 < self.slices.len() {
                    let _ = writeln!(out, ",");
                } else {
                    let _ = writeln!(out);
                }
            }
            let _ = writeln!(out, "  ],");
        }

        let end = &self.archive_end;
        let _ = writeln!(out, "  \"archive_end\": {{");
        let _ = writeln!(out, "    \"volume_seq\": {},", end.volume_seq);
        let _ = writeln!(
            out,
            "    \"archive_file_offset\": {},",
            opt_u64(end.archive_file_offset)
        );
        let _ = writeln!(out, "    \"media_file_num\": {},", opt_u64(end.media_file_num));
        let _ = writeln!(out, "    \"global_seq\": {}", end.global_seq);
        let _ = writeln!(out, "  }}");
        let _ = writeln!(out, "}}");
        out
    }

    fn write_volumes_json(&self, out: &mut String) {
        if self.volumes.is_empty() {
            let _ = writeln!(out, "  \"volumes\": [],");
            return;
        }
        let _ = writeln!(out, "  \"volumes\": [");
        for (idx, v) in self.volumes.iter().enumerate() {
            let slices_str = v
                .slices
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let comma = if idx + 1 < self.volumes.len() { "," } else { "" };
            let _ = writeln!(out, "    {{");
            let _ = writeln!(out, "      \"volume_seq\": {},", v.volume_seq);
            let _ = writeln!(out, "      \"frames\": {},", v.frames);
            let _ = writeln!(out, "      \"record_bytes\": {},", v.record_bytes);
            let _ = writeln!(out, "      \"start_global_seq\": {},", v.start_global_seq);
            let _ = writeln!(out, "      \"end_global_seq\": {},", v.end_global_seq);
            let _ = writeln!(out, "      \"has_catalog\": {},", v.has_catalog);
            let _ = writeln!(out, "      \"has_archive_end\": {},", v.has_archive_end);
            let _ = writeln!(out, "      \"slices\": [{slices_str}]");
            let _ = writeln!(out, "    }}{comma}");
        }
        let _ = writeln!(out, "  ],");
    }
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
        assert!(json.contains("\"total_frames\": 5"));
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
    }
}
