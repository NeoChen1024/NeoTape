//! Shared frame, sequence, replay, signature, and `archive_end` conformance validator
//! (`docs/spec/04-validation.md`).

use std::collections::VecDeque;

use thiserror::Error;

use crate::common::hex_encode;
use crate::format::{
    ArchiveEndSideband, ArchivePrefix, ArchiveUid, ChannelType, FIXED_HEADER_SIZE, FormatError,
    FrameHeader, Hash, chain_archive_digest_step, compute_logical_frame_hash, decode_header,
    derive_frame_hash, extract_archive_prefix,
};
use crate::protocol::{MAX_REPLAY_WINDOW, SliceSelection};
use crate::signature::{TrustedKeyRing, signature_key_id, verify_frame_hash_signature};

/// Validation operating mode (`04-validation.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidationMode {
    /// Strict conformance validation (such as `neotape-inspect` and the writing pipeline).
    Normal,
    /// Normal restore mode permitting the Advisory Catalog Exception for damaged
    /// `ch_catalog` frames when no trusted-key check fails.
    Restore,
    /// Best-effort recovery mode: keeps frame-level integrity and signature policy,
    /// relaxes archive identity and sequence continuity.
    Salvage,
}

/// Signature enforcement mode (`04-validation.md#signature-validation-modes`).
#[derive(Debug, Clone)]
pub enum SignaturePolicy {
    /// No trusted keys configured; accept structurally valid signed frames as unverified.
    IntegrityOnly,
    /// Verify every signed frame against `TrustedKeyRing`; unsigned frames allowed.
    Verify(TrustedKeyRing),
    /// Require every frame (including `ch_catalog` and `archive_end`) to be signed and valid.
    RequireSigned(TrustedKeyRing),
}

impl SignaturePolicy {
    #[must_use]
    pub fn keyring(&self) -> Option<&TrustedKeyRing> {
        match self {
            Self::IntegrityOnly => None,
            Self::Verify(ring) | Self::RequireSigned(ring) => Some(ring),
        }
    }

    #[must_use]
    pub fn requires_signed(&self) -> bool {
        matches!(self, Self::RequireSigned(_))
    }
}

/// Cryptographic signature verification status for an accepted frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignatureStatus {
    Unsigned,
    SignedUnverified,
    Verified,
}

/// Result of validating one raw NeoTape record.
#[derive(Debug, Clone)]
pub enum FrameDecision {
    /// Frame passed validation and is either a new logical frame or a verified replay.
    Accepted {
        header: FrameHeader,
        logical_hash: Hash,
        is_replay: bool,
        signature_status: SignatureStatus,
        warnings: Vec<String>,
    },
    /// Restore-mode Advisory Catalog Exception downgraded a `ch_catalog` integrity failure.
    AdvisoryCatalogDropped {
        header: FrameHeader,
        warning: String,
    },
    /// Salvage mode skipped a corrupted or unparseable record.
    SalvageSkipped { warning: String },
    /// Partial-restore mode validated and skipped a frame outside the selected slice set.
    PartialSkipped {
        header: FrameHeader,
        warnings: Vec<String>,
    },
}

/// Fatal validation failure returned outside salvage/advisory exceptions.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ValidationError {
    #[error("frame format error: {0}")]
    Format(#[from] FormatError),
    #[error("signature validation failed: {0}")]
    Signature(String),
    #[error("archive identity mismatch: {0}")]
    IdentityMismatch(String),
    #[error("sequence continuity error: {0}")]
    Sequence(String),
    #[error("replay verification failed: {0}")]
    Replay(String),
    #[error("stream/channel ordering error: {0}")]
    ChannelOrdering(String),
    #[error("archive_end validation failed: {0}")]
    ArchiveEnd(String),
    #[error("invalid validator configuration: {0}")]
    Configuration(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayRecord {
    Hash(Hash),
    AdvisoryDroppedCatalog,
}

#[derive(Debug, Clone)]
struct ActiveReplay {
    next_expected_global_seq: u64,
}

#[derive(Debug, Clone)]
struct ArchiveIdentity {
    prefix: ArchivePrefix,
    uid: [u8; 32],
}

/// Non-interleaved archive stream phase: optional leading `ch_catalog`, then `ch_content`
/// slices `1..=K`, then `archive_end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchivePhase {
    Start,
    InCatalog { next_ch_seq: u64 },
    AfterCatalog,
    InContent { slice: u64, next_ch_seq: u64 },
    AfterContent { last_slice: u64 },
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamOrigin {
    FromStart,
    MidArchive,
}

#[derive(Debug, Clone)]
struct PartialState {
    remaining: SliceSelection,
    active_slice: Option<(u64, u64)>,
    last_global_seq: u64,
}

/// Stateful NeoTape stream validator enforcing `docs/spec/04-validation.md`.
#[derive(Debug)]
pub struct FrameValidator {
    mode: ValidationMode,
    sig_policy: SignaturePolicy,
    origin: StreamOrigin,

    pinned_uid: Option<[u8; 32]>,
    identity: Option<ArchiveIdentity>,

    next_global_seq: u64,
    phase: ArchivePhase,

    total_content_bytes: u64,
    digest_chain: Hash,
    had_advisory_catalog_failure: bool,

    replay_window: VecDeque<(u64, ReplayRecord)>,
    active_replay: Option<ActiveReplay>,
    current_backend_volume_seq: Option<u64>,
    partial: Option<PartialState>,
    salvage_archive_uid: Option<[u8; 32]>,
    salvage_max_global_seq: u64,
}

impl FrameValidator {
    /// Create a validator starting from frame 1 of an archive stream.
    pub fn new(
        mode: ValidationMode,
        sig_policy: SignaturePolicy,
    ) -> Result<Self, ValidationError> {
        if let SignaturePolicy::RequireSigned(ref ring) = sig_policy
            && ring.is_empty()
        {
            return Err(ValidationError::Configuration(
                "require-signed mode requires at least one trusted public key".to_owned(),
            ));
        }
        Ok(Self {
            mode,
            sig_policy,
            origin: StreamOrigin::FromStart,
            pinned_uid: None,
            identity: None,
            next_global_seq: 1,
            phase: ArchivePhase::Start,
            total_content_bytes: 0,
            digest_chain: [0u8; 32],
            had_advisory_catalog_failure: false,
            replay_window: VecDeque::with_capacity(
                usize::try_from(MAX_REPLAY_WINDOW).expect("1024 fits in usize"),
            ),
            active_replay: None,
            current_backend_volume_seq: None,
            partial: None,
            salvage_archive_uid: None,
            salvage_max_global_seq: 0,
        })
    }

    /// Create a partial-restore validator enforcing per-frame integrity, signatures, identity,
    /// and strict intra-slice sequence continuity for the selected 1-based content slices.
    pub fn new_partial(
        mode: ValidationMode,
        sig_policy: SignaturePolicy,
        selection: SliceSelection,
    ) -> Result<Self, ValidationError> {
        if selection.is_empty() {
            return Err(ValidationError::Configuration(
                "partial restore requires at least one selected slice".to_owned(),
            ));
        }
        let mut v = Self::new(mode, sig_policy)?;
        v.origin = StreamOrigin::MidArchive;
        v.partial = Some(PartialState {
            remaining: selection,
            active_slice: None,
            last_global_seq: 0,
        });
        Ok(v)
    }

    /// Create a mid-archive validator (for continuation-volume writers that do not see
    /// `global_frame_seq_num = 1`). Frame-local `archive_end` rules are still enforced
    /// without claiming whole-archive summary verification.
    pub fn new_mid_archive(
        mode: ValidationMode,
        sig_policy: SignaturePolicy,
    ) -> Result<Self, ValidationError> {
        let mut v = Self::new(mode, sig_policy)?;
        v.origin = StreamOrigin::MidArchive;
        Ok(v)
    }

    #[must_use]
    pub fn archive_closed(&self) -> bool {
        self.phase == ArchivePhase::Closed
    }

    #[must_use]
    pub fn has_identity(&self) -> bool {
        self.identity.is_some()
    }

    /// Return the locked or pinned `archive_uid`, if known.
    #[must_use]
    pub fn archive_uid(&self) -> Option<ArchiveUid> {
        self.identity
            .as_ref()
            .map(|id| id.uid)
            .or(self.salvage_archive_uid)
            .or(self.pinned_uid)
    }

    /// Return the remaining unselected/incomplete slices in partial-restore mode.
    #[must_use]
    pub fn remaining_slices(&self) -> Option<&SliceSelection> {
        self.partial.as_ref().map(|p| &p.remaining)
    }

    /// Returns `true` when partial-restore mode has received every selected slice through `END`.
    #[must_use]
    pub fn partial_complete(&self) -> bool {
        self.partial
            .as_ref()
            .is_some_and(|p| p.remaining.is_empty() && p.active_slice.is_none())
    }

    #[must_use]
    pub fn next_global_seq(&self) -> u64 {
        self.next_global_seq
    }

    #[must_use]
    pub fn current_slice(&self) -> Option<u64> {
        match self.phase {
            ArchivePhase::InContent { slice, .. }
            | ArchivePhase::AfterContent { last_slice: slice } => Some(slice),
            ArchivePhase::Start
            | ArchivePhase::InCatalog { .. }
            | ArchivePhase::AfterCatalog
            | ArchivePhase::Closed => None,
        }
    }

    #[must_use]
    pub fn total_content_bytes(&self) -> u64 {
        self.total_content_bytes
    }

    #[must_use]
    pub fn archive_digest(&self) -> Hash {
        self.digest_chain
    }

    /// Pin an expected `archive_uid` (for example after 104-byte `auth_response`
    /// verification) so any frame belonging to another archive is rejected immediately.
    pub fn pin_archive_uid(&mut self, uid: [u8; 32]) {
        self.pinned_uid = Some(uid);
    }

    /// Clear any in-progress replay suffix state when a reader connection is rejected or
    /// disconnected mid-replay so a subsequent connection starts cleanly.
    pub fn abort_pending_replay(&mut self) {
        self.active_replay = None;
    }

    /// Mark the start of a new physical or spool backend volume.
    ///
    /// Within one backend volume, all frames of an archive SHOULD share one
    /// `volume_seq_num` (`docs/spec/05-volume-layout.md`). Multi-volume readers call this
    /// at each volume boundary so expected cross-volume `volume_seq_num` increments do not
    /// trigger intra-volume warnings.
    pub fn begin_backend_volume(&mut self) {
        self.current_backend_volume_seq = None;
    }

    fn check_backend_volume_seq(&mut self, header: &FrameHeader, warnings: &mut Vec<String>) {
        if let Some(prev) = self.current_backend_volume_seq {
            if prev != header.volume_seq_num {
                warnings.push(format!(
                    "volume_seq_num changed within backend volume from {prev} to {} at global_seq={}",
                    header.volume_seq_num, header.global_frame_seq_num
                ));
                self.current_backend_volume_seq = Some(header.volume_seq_num);
            }
        } else {
            self.current_backend_volume_seq = Some(header.volume_seq_num);
        }
    }

    /// Confirm that any active `ch_catalog` stream or `ch_content` slice reached `END = 1`.
    pub fn check_current_stream_complete(&self) -> Result<(), ValidationError> {
        match self.phase {
            ArchivePhase::InCatalog { .. } => Err(ValidationError::ChannelOrdering(
                "ch_catalog stream did not reach END".to_owned(),
            )),
            ArchivePhase::InContent { slice, .. } => Err(ValidationError::ChannelOrdering(
                format!("slice {slice} ch_content did not reach END"),
            )),
            ArchivePhase::Start
            | ArchivePhase::AfterCatalog
            | ArchivePhase::AfterContent { .. }
            | ArchivePhase::Closed => Ok(()),
        }
    }

    fn reset_for_new_archive(&mut self) {
        self.identity = None;
        self.next_global_seq = 1;
        self.phase = ArchivePhase::Start;
        self.total_content_bytes = 0;
        self.digest_chain = [0u8; 32];
        self.had_advisory_catalog_failure = false;
        self.replay_window.clear();
        self.active_replay = None;
        self.current_backend_volume_seq = None;
        self.origin = StreamOrigin::FromStart;
    }

    fn check_signature(&self, header: &FrameHeader) -> Result<SignatureStatus, ValidationError> {
        if !header.is_signed() {
            if self.sig_policy.requires_signed() {
                return Err(ValidationError::Signature(format!(
                    "unsigned frame rejected in require-signed mode at global_seq={}",
                    header.global_frame_seq_num
                )));
            }
            return Ok(SignatureStatus::Unsigned);
        }

        let key_id = signature_key_id(&header.signature);
        let Some(keyring) = self.sig_policy.keyring() else {
            return Ok(SignatureStatus::SignedUnverified);
        };
        let key = keyring.get(&key_id).ok_or_else(|| {
            ValidationError::Signature(format!(
                "no trusted public key for key_id={} at global_seq={}",
                hex_encode(&key_id),
                header.global_frame_seq_num
            ))
        })?;
        if !verify_frame_hash_signature(&header.signature, &header.frame_hash, key) {
            return Err(ValidationError::Signature(format!(
                "Ed25519 verification failed for key_id={} at global_seq={}",
                hex_encode(&key_id),
                header.global_frame_seq_num
            )));
        }
        Ok(SignatureStatus::Verified)
    }

    fn record_replay_hash(&mut self, global_seq: u64, entry: ReplayRecord) {
        let cap = usize::try_from(MAX_REPLAY_WINDOW).expect("1024 fits in usize");
        if self.replay_window.len() == cap {
            self.replay_window.pop_front();
        }
        self.replay_window.push_back((global_seq, entry));
    }

    fn lookup_replay_hash(&self, global_seq: u64) -> Option<ReplayRecord> {
        self.replay_window
            .iter()
            .find(|(seq, _)| *seq == global_seq)
            .map(|(_, h)| *h)
    }

    /// Validate a single complete NeoTape record.
    pub fn validate_record(&mut self, record: &[u8]) -> Result<FrameDecision, ValidationError> {
        if self.mode == ValidationMode::Salvage {
            return Ok(self.validate_salvage(record));
        }

        // Step 1: Parse header and verify framing/padding/hash.
        let header = decode_header(record)?;
        let expected_size = header.record_size();
        if record.len() != expected_size {
            return Err(ValidationError::Format(FormatError::RecordSizeMismatch {
                actual: record.len(),
                expected: expected_size,
            }));
        }
        let payload_end = FIXED_HEADER_SIZE
            + usize::try_from(header.frame_payload_size).expect("u32 fits in usize");
        let padding_ok = !record[payload_end..].iter().any(|&b| b != 0);
        let logical_hash = compute_logical_frame_hash(record)?;
        let computed_frame_hash = derive_frame_hash(header.volume_seq_num, &logical_hash);
        let hash_ok = computed_frame_hash == header.frame_hash;

        if !padding_ok || !hash_ok {
            let reason = if padding_ok {
                FormatError::FrameHashMismatch
            } else {
                FormatError::NonZeroPayloadPadding
            };
            // Advisory Catalog Exception applies ONLY in Restore mode for unambiguously
            // identified ch_catalog frames when no trusted-key check is bypassed.
            if self.mode == ValidationMode::Restore
                && header.channel_type == ChannelType::Catalog
                && !(header.is_signed() && self.sig_policy.keyring().is_some())
                && !self.sig_policy.requires_signed()
                && self.can_accept_advisory_catalog_drop(&header, record)?
            {
                let prefix = extract_archive_prefix(record)?;
                self.advance_logical_state_for_dropped_catalog(&header, prefix, logical_hash)?;
                return Ok(FrameDecision::AdvisoryCatalogDropped {
                    header,
                    warning: format!(
                        "downgraded advisory ch_catalog integrity failure ({reason}) and dropped payload"
                    ),
                });
            }
            return Err(ValidationError::Format(reason));
        }

        // Step 2: Signature policy check (always after frame_hash passes).
        let signature_status = self.check_signature(&header)?;

        if self.partial.is_some() {
            let prefix = extract_archive_prefix(record)?;
            return self.validate_partial_record(header, prefix, logical_hash, signature_status);
        }

        // Step 3: Archive identity & multi-archive boundary check.
        let prefix = extract_archive_prefix(record)?;
        let mut warnings = Vec::new();
        self.check_or_init_identity(&header, prefix, &mut warnings)?;

        // Step 4: Replay detection and suppression.
        if let Some(mut decision) =
            self.check_replay(&header, logical_hash, signature_status, &mut warnings)?
        {
            if let FrameDecision::Accepted {
                header: ref accepted_hdr,
                warnings: ref mut accepted_warnings,
                ..
            } = decision
            {
                self.check_backend_volume_seq(accepted_hdr, accepted_warnings);
            }
            return Ok(decision);
        }

        // Step 5: Logical sequence, stream ordering, and archive_end checks.
        self.advance_logical_frame(&header, logical_hash, &mut warnings)?;
        self.check_backend_volume_seq(&header, &mut warnings);

        Ok(FrameDecision::Accepted {
            header,
            logical_hash,
            is_replay: false,
            signature_status,
            warnings,
        })
    }

    fn validate_salvage(&mut self, record: &[u8]) -> FrameDecision {
        let header = match decode_header(record) {
            Ok(h) => h,
            Err(e) => {
                return FrameDecision::SalvageSkipped {
                    warning: format!("salvage skipped invalid header: {e}"),
                };
            }
        };
        let expected_size = header.record_size();
        if record.len() != expected_size {
            return FrameDecision::SalvageSkipped {
                warning: format!(
                    "salvage skipped record size mismatch ({} != {expected_size})",
                    record.len()
                ),
            };
        }
        let payload_end = FIXED_HEADER_SIZE
            + usize::try_from(header.frame_payload_size).expect("u32 fits in usize");
        if record[payload_end..].iter().any(|&b| b != 0) {
            return FrameDecision::SalvageSkipped {
                warning: "salvage skipped record with non-zero payload padding".to_owned(),
            };
        }
        let logical_hash = match compute_logical_frame_hash(record) {
            Ok(h) => h,
            Err(e) => {
                return FrameDecision::SalvageSkipped {
                    warning: format!("salvage hash error: {e}"),
                };
            }
        };
        let expected_hash = derive_frame_hash(header.volume_seq_num, &logical_hash);
        if expected_hash != header.frame_hash {
            return FrameDecision::SalvageSkipped {
                warning: format!(
                    "salvage skipped frame_hash mismatch at global_seq={}",
                    header.global_frame_seq_num
                ),
            };
        }
        let signature_status = match self.check_signature(&header) {
            Ok(s) => s,
            Err(e) => {
                return FrameDecision::SalvageSkipped {
                    warning: format!("salvage skipped record failing signature policy: {e}"),
                };
            }
        };
        // Lock salvage output onto one archive_uid (preferring pinned_uid if configured)
        // so unrelated archives on the same volume are never concatenated.
        let target_uid = if let Some(pinned) = self.pinned_uid {
            pinned
        } else if let Some(selected) = self.salvage_archive_uid {
            selected
        } else {
            self.salvage_archive_uid = Some(header.archive_uid);
            header.archive_uid
        };
        if header.archive_uid != target_uid {
            return FrameDecision::SalvageSkipped {
                warning: format!(
                    "salvage skipped frame from different archive_uid={}",
                    hex_encode(&header.archive_uid)
                ),
            };
        }

        let mut warnings = Vec::new();
        if header.has_base_archive() {
            warnings.push(format!(
                "archive depends on parent base_archive_uid={}; salvage extracts only this archive's ch_content",
                hex_encode(&header.base_archive_uid)
            ));
        }

        // Suppress already-emitted frames (replays across volume boundaries) so salvage
        // never duplicates payload bytes (`04-validation.md#replayed-records`).
        self.check_backend_volume_seq(&header, &mut warnings);
        if self.partial.is_some() {
            return self.finalize_salvage_partial(header, logical_hash, signature_status, warnings);
        }
        if header.global_frame_seq_num <= self.salvage_max_global_seq {
            return FrameDecision::Accepted {
                header,
                logical_hash,
                is_replay: true,
                signature_status,
                warnings,
            };
        }
        self.salvage_max_global_seq = header.global_frame_seq_num;
        if header.channel_type == ChannelType::ArchiveEnd {
            self.phase = ArchivePhase::Closed;
        }
        FrameDecision::Accepted {
            header,
            logical_hash,
            is_replay: false,
            signature_status,
            warnings,
        }
    }

    fn finalize_salvage_partial(
        &mut self,
        header: FrameHeader,
        logical_hash: Hash,
        signature_status: SignatureStatus,
        warnings: Vec<String>,
    ) -> FrameDecision {
        match header.channel_type {
            ChannelType::Catalog => FrameDecision::PartialSkipped { header, warnings },
            ChannelType::ArchiveEnd => {
                self.phase = ArchivePhase::Closed;
                FrameDecision::Accepted {
                    header,
                    logical_hash,
                    is_replay: false,
                    signature_status,
                    warnings,
                }
            }
            ChannelType::Content => {
                let selected = self
                    .partial
                    .as_ref()
                    .is_some_and(|p| p.remaining.contains(header.slice_seq_num));
                if !selected {
                    return FrameDecision::PartialSkipped { header, warnings };
                }
                if header.global_frame_seq_num <= self.salvage_max_global_seq {
                    return FrameDecision::Accepted {
                        header,
                        logical_hash,
                        is_replay: true,
                        signature_status,
                        warnings,
                    };
                }
                self.salvage_max_global_seq = header.global_frame_seq_num;
                if header.is_end()
                    && let Some(ref mut p) = self.partial
                {
                    p.remaining.remove_slice(header.slice_seq_num);
                }
                FrameDecision::Accepted {
                    header,
                    logical_hash,
                    is_replay: false,
                    signature_status,
                    warnings,
                }
            }
        }
    }

    fn can_accept_advisory_catalog_drop(
        &self,
        header: &FrameHeader,
        record: &[u8],
    ) -> Result<bool, ValidationError> {
        if self.phase == ArchivePhase::Closed || self.active_replay.is_some() {
            return Ok(false);
        }
        let prefix = extract_archive_prefix(record)?;
        if let Some(ref ident) = self.identity {
            if prefix != ident.prefix || header.global_frame_seq_num != self.next_global_seq {
                return Ok(false);
            }
            match self.phase {
                ArchivePhase::InCatalog { next_ch_seq }
                    if header.channel_frame_seq_num == next_ch_seq => {}
                _ => return Ok(false),
            }
        } else {
            if let Some(pinned) = self.pinned_uid
                && pinned != header.archive_uid
            {
                return Ok(false);
            }
            if self.origin == StreamOrigin::FromStart
                && (header.global_frame_seq_num != 1 || header.channel_frame_seq_num != 1)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn advance_logical_state_for_dropped_catalog(
        &mut self,
        header: &FrameHeader,
        prefix: ArchivePrefix,
        logical_hash: Hash,
    ) -> Result<(), ValidationError> {
        let mut dummy_warnings = Vec::new();
        self.check_or_init_identity(header, prefix, &mut dummy_warnings)?;
        self.had_advisory_catalog_failure = true;
        if header.global_frame_seq_num != self.next_global_seq {
            return Err(ValidationError::Sequence(format!(
                "global_frame_seq_num gap: expected {}, got {}",
                self.next_global_seq, header.global_frame_seq_num
            )));
        }
        self.validate_catalog_frame(header, logical_hash)?;
        // Store `AdvisoryDroppedCatalog` rather than the corrupted hash so a clean replay
        // on a later volume is suppressed without falsely colliding against the damaged frame.
        self.record_replay_hash(
            header.global_frame_seq_num,
            ReplayRecord::AdvisoryDroppedCatalog,
        );
        self.next_global_seq = self.next_global_seq.checked_add(1).ok_or_else(|| {
            ValidationError::Sequence("global_frame_seq_num overflow".to_owned())
        })?;
        Ok(())
    }

    fn check_or_init_identity(
        &mut self,
        header: &FrameHeader,
        prefix: ArchivePrefix,
        warnings: &mut Vec<String>,
    ) -> Result<(), ValidationError> {
        if self.phase == ArchivePhase::Closed {
            if self
                .identity
                .as_ref()
                .is_some_and(|id| id.uid == header.archive_uid)
            {
                if header.global_frame_seq_num < self.next_global_seq {
                    return Ok(());
                }
                return Err(ValidationError::ArchiveEnd(
                    "new logical frame for already-closed archive_uid".to_owned(),
                ));
            }
            if self.active_replay.is_some() {
                return Err(ValidationError::Replay(
                    "incomplete replay suffix before new archive".to_owned(),
                ));
            }
            let valid_start = header.global_frame_seq_num == 1
                && match header.channel_type {
                    ChannelType::Catalog => header.channel_frame_seq_num == 1,
                    ChannelType::Content => {
                        header.slice_seq_num == 1 && header.channel_frame_seq_num == 1
                    }
                    ChannelType::ArchiveEnd => true,
                };
            if !valid_start {
                return Err(ValidationError::Sequence(
                    "new archive after archive_end must start at global_seq=1 with valid initial stream sequence"
                        .to_owned(),
                ));
            }
            self.reset_for_new_archive();
        }

        if let Some(ref ident) = self.identity {
            if prefix != ident.prefix {
                return Err(ValidationError::IdentityMismatch(
                    "archive-constant header prefix (0..160) changed within archive".to_owned(),
                ));
            }
            return Ok(());
        }

        if let Some(pinned) = self.pinned_uid
            && pinned != header.archive_uid
        {
            return Err(ValidationError::IdentityMismatch(format!(
                "expected pinned archive_uid {}, got {}",
                hex_encode(&pinned),
                hex_encode(&header.archive_uid)
            )));
        }

        if self.origin == StreamOrigin::FromStart {
            if header.global_frame_seq_num != 1 {
                return Err(ValidationError::Sequence(format!(
                    "archive must start at global_frame_seq_num=1, got {}",
                    header.global_frame_seq_num
                )));
            }
        } else {
            self.next_global_seq = header.global_frame_seq_num;
        }

        if header.has_base_archive() {
            warnings.push(format!(
                "archive depends on parent base_archive_uid={}; v1 readers process only this archive's ch_content without applying parent deltas",
                hex_encode(&header.base_archive_uid)
            ));
        }
        self.identity = Some(ArchiveIdentity {
            prefix,
            uid: header.archive_uid,
        });
        Ok(())
    }

    fn check_replay(
        &mut self,
        header: &FrameHeader,
        logical_hash: Hash,
        signature_status: SignatureStatus,
        warnings: &mut Vec<String>,
    ) -> Result<Option<FrameDecision>, ValidationError> {
        let gseq = header.global_frame_seq_num;

        if let Some(expected_gseq) = self.active_replay.as_ref().map(|r| r.next_expected_global_seq)
        {
            if gseq != expected_gseq {
                return Err(ValidationError::Replay(format!(
                    "replayed suffix out of order: expected global_seq={expected_gseq}, got {gseq}",
                )));
            }
            if gseq < self.next_global_seq {
                let Some(prior) = self.lookup_replay_hash(gseq) else {
                    return Err(ValidationError::Replay(format!(
                        "cannot verify replay at global_seq={gseq}: outside retained window"
                    )));
                };
                match prior {
                    ReplayRecord::Hash(expected_hash) if expected_hash != logical_hash => {
                        return Err(ValidationError::Replay(format!(
                            "conflicting replay payload at global_seq={gseq}"
                        )));
                    }
                    ReplayRecord::AdvisoryDroppedCatalog
                        if header.channel_type != ChannelType::Catalog =>
                    {
                        return Err(ValidationError::Replay(format!(
                            "conflicting replay channel for advisory-dropped catalog at global_seq={gseq}"
                        )));
                    }
                    _ => {}
                }
                let next_expected = expected_gseq + 1;
                if next_expected == self.next_global_seq {
                    self.active_replay = None;
                } else {
                    self.active_replay = Some(ActiveReplay {
                        next_expected_global_seq: next_expected,
                    });
                }
                return Ok(Some(FrameDecision::Accepted {
                    header: header.clone(),
                    logical_hash,
                    is_replay: true,
                    signature_status,
                    warnings: std::mem::take(warnings),
                }));
            }
            self.active_replay = None;
            return Ok(None);
        }

        if gseq < self.next_global_seq {
            let Some(prior) = self.lookup_replay_hash(gseq) else {
                return Err(ValidationError::Replay(format!(
                    "cannot verify replay at global_seq={gseq}: outside retained {MAX_REPLAY_WINDOW}-frame window"
                )));
            };
            match prior {
                ReplayRecord::Hash(expected_hash) if expected_hash != logical_hash => {
                    return Err(ValidationError::Replay(format!(
                        "conflicting replay payload at global_seq={gseq}"
                    )));
                }
                ReplayRecord::AdvisoryDroppedCatalog
                    if header.channel_type != ChannelType::Catalog =>
                {
                    return Err(ValidationError::Replay(format!(
                        "conflicting replay channel for advisory-dropped catalog at global_seq={gseq}"
                    )));
                }
                _ => {}
            }
            if gseq + 1 < self.next_global_seq {
                self.active_replay = Some(ActiveReplay {
                    next_expected_global_seq: gseq + 1,
                });
            }
            return Ok(Some(FrameDecision::Accepted {
                header: header.clone(),
                logical_hash,
                is_replay: true,
                signature_status,
                warnings: std::mem::take(warnings),
            }));
        }

        Ok(None)
    }

    fn validate_catalog_frame(
        &mut self,
        header: &FrameHeader,
        logical_hash: Hash,
    ) -> Result<(), ValidationError> {
        let from_start = self.origin == StreamOrigin::FromStart;
        match self.phase {
            ArchivePhase::Start => {
                if from_start && header.channel_frame_seq_num != 1 {
                    return Err(ValidationError::Sequence(format!(
                        "first ch_catalog frame must have channel_frame_seq_num=1, got {}",
                        header.channel_frame_seq_num
                    )));
                }
                self.phase = if header.is_end() {
                    ArchivePhase::AfterCatalog
                } else {
                    let next_ch_seq =
                        header.channel_frame_seq_num.checked_add(1).ok_or_else(|| {
                            ValidationError::Sequence(
                                "ch_catalog channel_frame_seq_num overflow".to_owned(),
                            )
                        })?;
                    ArchivePhase::InCatalog { next_ch_seq }
                };
            }
            ArchivePhase::InCatalog { next_ch_seq } => {
                if header.channel_frame_seq_num != next_ch_seq {
                    return Err(ValidationError::Sequence(format!(
                        "ch_catalog channel_frame_seq_num mismatch: expected {next_ch_seq}, got {}",
                        header.channel_frame_seq_num
                    )));
                }
                self.phase = if header.is_end() {
                    ArchivePhase::AfterCatalog
                } else {
                    let next = next_ch_seq.checked_add(1).ok_or_else(|| {
                        ValidationError::Sequence(
                            "ch_catalog channel_frame_seq_num overflow".to_owned(),
                        )
                    })?;
                    ArchivePhase::InCatalog { next_ch_seq: next }
                };
            }
            ArchivePhase::AfterCatalog => {
                return Err(ValidationError::ChannelOrdering(
                    "ch_catalog frame received after END".to_owned(),
                ));
            }
            ArchivePhase::InContent { .. } | ArchivePhase::AfterContent { .. } => {
                return Err(ValidationError::ChannelOrdering(
                    "ch_catalog is only permitted before content slices".to_owned(),
                ));
            }
            ArchivePhase::Closed => {
                return Err(ValidationError::ArchiveEnd(
                    "ch_catalog received after archive_end".to_owned(),
                ));
            }
        }
        self.digest_chain = chain_archive_digest_step(&self.digest_chain, &logical_hash);
        Ok(())
    }

    fn next_content_phase(
        slice: u64,
        ch_seq: u64,
        is_end: bool,
    ) -> Result<ArchivePhase, ValidationError> {
        if is_end {
            Ok(ArchivePhase::AfterContent { last_slice: slice })
        } else {
            let next_ch_seq = ch_seq.checked_add(1).ok_or_else(|| {
                ValidationError::Sequence(format!(
                    "channel_frame_seq_num overflow in slice {slice}"
                ))
            })?;
            Ok(ArchivePhase::InContent { slice, next_ch_seq })
        }
    }

    fn validate_content_frame(
        &mut self,
        header: &FrameHeader,
        logical_hash: Hash,
    ) -> Result<(), ValidationError> {
        let from_start = self.origin == StreamOrigin::FromStart;
        let (slice, ch_seq, is_end) = (
            header.slice_seq_num,
            header.channel_frame_seq_num,
            header.is_end(),
        );
        match self.phase {
            ArchivePhase::Start => {
                if from_start && (slice != 1 || ch_seq != 1) {
                    return Err(ValidationError::Sequence(format!(
                        "first ch_content frame must be slice=1, channel_frame_seq=1, got slice={slice}, ch_seq={ch_seq}"
                    )));
                }
                self.phase = Self::next_content_phase(slice, ch_seq, is_end)?;
            }
            ArchivePhase::InCatalog { .. } => {
                return Err(ValidationError::ChannelOrdering(
                    "ch_catalog did not reach END before ch_content".to_owned(),
                ));
            }
            ArchivePhase::AfterCatalog => {
                if slice != 1 || ch_seq != 1 {
                    return Err(ValidationError::Sequence(format!(
                        "first ch_content slice after catalog must start at slice=1, channel_frame_seq=1, got slice={slice}, ch_seq={ch_seq}"
                    )));
                }
                self.phase = Self::next_content_phase(1, 1, is_end)?;
            }
            ArchivePhase::InContent {
                slice: cur_slice,
                next_ch_seq,
            } => {
                if slice != cur_slice {
                    return Err(ValidationError::ChannelOrdering(format!(
                        "slice {cur_slice} ch_content did not reach END before slice {slice}"
                    )));
                }
                if ch_seq != next_ch_seq {
                    return Err(ValidationError::Sequence(format!(
                        "channel_frame_seq_num mismatch in slice {cur_slice}: expected {next_ch_seq}, got {ch_seq}"
                    )));
                }
                self.phase = Self::next_content_phase(cur_slice, ch_seq, is_end)?;
            }
            ArchivePhase::AfterContent { last_slice } => {
                if slice == last_slice {
                    return Err(ValidationError::ChannelOrdering(format!(
                        "ch_content frame after END in slice {last_slice}"
                    )));
                }
                let expected_slice = last_slice.checked_add(1).ok_or_else(|| {
                    ValidationError::Sequence("slice_seq_num overflow".to_owned())
                })?;
                if slice != expected_slice {
                    return Err(ValidationError::Sequence(format!(
                        "slice_seq_num jump from {last_slice} to {slice}"
                    )));
                }
                if ch_seq != 1 {
                    return Err(ValidationError::Sequence(format!(
                        "new slice {slice} must start at channel_frame_seq_num=1, got {ch_seq}"
                    )));
                }
                self.phase = Self::next_content_phase(slice, 1, is_end)?;
            }
            ArchivePhase::Closed => {
                return Err(ValidationError::ArchiveEnd(
                    "ch_content received after archive_end".to_owned(),
                ));
            }
        }

        self.total_content_bytes = self
            .total_content_bytes
            .checked_add(u64::from(header.frame_payload_size))
            .ok_or_else(|| {
                ValidationError::ArchiveEnd("total_content_bytes overflow".to_owned())
            })?;
        self.digest_chain = chain_archive_digest_step(&self.digest_chain, &logical_hash);
        Ok(())
    }

    fn validate_archive_end_frame(
        &mut self,
        header: &FrameHeader,
        warnings: &mut Vec<String>,
    ) -> Result<(), ValidationError> {
        self.check_current_stream_complete()?;
        let sb = ArchiveEndSideband::decode(&header.sideband_data)?;
        if self.origin == StreamOrigin::FromStart {
            let expected_slices = match self.phase {
                ArchivePhase::Start | ArchivePhase::AfterCatalog => 0,
                ArchivePhase::AfterContent { last_slice } => last_slice,
                ArchivePhase::InCatalog { .. }
                | ArchivePhase::InContent { .. }
                | ArchivePhase::Closed => unreachable!("checked complete and not closed"),
            };
            if sb.total_slices != expected_slices {
                return Err(ValidationError::ArchiveEnd(format!(
                    "total_slices mismatch: header has {}, observed {expected_slices}",
                    sb.total_slices
                )));
            }
            if sb.total_content_bytes != self.total_content_bytes {
                return Err(ValidationError::ArchiveEnd(format!(
                    "total_content_bytes mismatch: header has {}, observed {}",
                    sb.total_content_bytes, self.total_content_bytes
                )));
            }
            if sb.archive_digest != self.digest_chain {
                if self.had_advisory_catalog_failure && self.mode == ValidationMode::Restore {
                    warnings.push(
                        "archive_digest mismatch downgraded to warning due to earlier advisory ch_catalog failure"
                            .to_owned(),
                    );
                } else {
                    return Err(ValidationError::ArchiveEnd(
                        "archive_digest mismatch".to_owned(),
                    ));
                }
            }
        }
        self.phase = ArchivePhase::Closed;
        Ok(())
    }

    fn check_partial_identity(
        &self,
        header: &FrameHeader,
        prefix: &ArchivePrefix,
    ) -> Result<(), ValidationError> {
        if let Some(ref ident) = self.identity {
            if *prefix != ident.prefix {
                return Err(ValidationError::IdentityMismatch(
                    "archive-constant header prefix (0..160) changed within archive".to_owned(),
                ));
            }
            return Ok(());
        }
        if let Some(pinned) = self.pinned_uid
            && pinned != header.archive_uid
        {
            return Err(ValidationError::IdentityMismatch(format!(
                "expected pinned archive_uid {}, got {}",
                hex_encode(&pinned),
                hex_encode(&header.archive_uid)
            )));
        }
        Ok(())
    }

    fn commit_partial_identity(
        &mut self,
        header: &FrameHeader,
        prefix: ArchivePrefix,
        warnings: &mut Vec<String>,
    ) {
        if self.identity.is_some() {
            return;
        }
        if header.has_base_archive() {
            warnings.push(format!(
                "archive depends on parent base_archive_uid={}; v1 readers process only this archive's ch_content without applying parent deltas",
                hex_encode(&header.base_archive_uid)
            ));
        }
        self.identity = Some(ArchiveIdentity {
            prefix,
            uid: header.archive_uid,
        });
    }

    fn validate_partial_record(
        &mut self,
        header: FrameHeader,
        prefix: ArchivePrefix,
        logical_hash: Hash,
        signature_status: SignatureStatus,
    ) -> Result<FrameDecision, ValidationError> {
        self.check_partial_identity(&header, &prefix)?;
        let mut warnings = Vec::new();

        // Check cross-volume replay against previously accepted selected-slice frames.
        if self.identity.is_some()
            && let Some(mut decision) =
                self.check_replay(&header, logical_hash, signature_status, &mut warnings)?
        {
            if let FrameDecision::Accepted {
                header: ref accepted_hdr,
                warnings: ref mut accepted_warnings,
                ..
            } = decision
            {
                self.check_backend_volume_seq(accepted_hdr, accepted_warnings);
            }
            return Ok(decision);
        }

        let (active_slice, next_needed, last_gseq) = {
            let p = self.partial.as_ref().expect("partial state present");
            (p.active_slice, p.remaining.min_slice(), p.last_global_seq)
        };

        match header.channel_type {
            ChannelType::Catalog => {
                if active_slice.is_some() {
                    return Err(ValidationError::ChannelOrdering(
                        "ch_catalog received while a content slice is in progress".to_owned(),
                    ));
                }
                self.commit_partial_identity(&header, prefix, &mut warnings);
                self.check_backend_volume_seq(&header, &mut warnings);
                Ok(FrameDecision::PartialSkipped { header, warnings })
            }
            ChannelType::ArchiveEnd => {
                let sb = ArchiveEndSideband::decode(&header.sideband_data)?;
                let remaining = &self.partial.as_ref().expect("partial").remaining;
                // Distinguish slices that do not exist in this archive (fatal ArchiveEnd) from
                // slices that do exist on an earlier skipped volume (recoverable Sequence).
                if remaining.max_slice().is_some_and(|m| m > sb.total_slices) {
                    return Err(ValidationError::ArchiveEnd(format!(
                        "archive ended (total_slices={}) before requested slice(s) {remaining} were found",
                        sb.total_slices
                    )));
                }
                if let Some((slice, _)) = active_slice {
                    return Err(ValidationError::Sequence(format!(
                        "slice {slice} ch_content did not reach END before archive_end"
                    )));
                }
                if !remaining.is_empty() {
                    return Err(ValidationError::Sequence(format!(
                        "archive ended (total_slices={}) before requested slice(s) {remaining} were found",
                        sb.total_slices
                    )));
                }
                self.commit_partial_identity(&header, prefix, &mut warnings);
                self.phase = ArchivePhase::Closed;
                self.check_backend_volume_seq(&header, &mut warnings);
                Ok(FrameDecision::Accepted {
                    header,
                    logical_hash,
                    is_replay: false,
                    signature_status,
                    warnings,
                })
            }
            ChannelType::Content => self.validate_partial_content(
                header,
                prefix,
                logical_hash,
                signature_status,
                active_slice,
                next_needed,
                last_gseq,
                warnings,
            ),
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn validate_partial_content(
        &mut self,
        header: FrameHeader,
        prefix: ArchivePrefix,
        logical_hash: Hash,
        signature_status: SignatureStatus,
        active_slice: Option<(u64, u64)>,
        next_needed: Option<u64>,
        last_gseq: u64,
        mut warnings: Vec<String>,
    ) -> Result<FrameDecision, ValidationError> {
        let slice = header.slice_seq_num;
        let ch_seq = header.channel_frame_seq_num;
        let gseq = header.global_frame_seq_num;
        if let Some((cur_slice, next_ch)) = active_slice {
            if slice != cur_slice {
                return Err(ValidationError::Sequence(format!(
                    "slice {cur_slice} ch_content did not reach END before slice {slice}"
                )));
            }
            if ch_seq != next_ch {
                return Err(ValidationError::Sequence(format!(
                    "channel_frame_seq_num mismatch in slice {cur_slice}: expected {next_ch}, got {ch_seq}"
                )));
            }
            let expected_gseq = last_gseq.checked_add(1).ok_or_else(|| {
                ValidationError::Sequence(format!("global_frame_seq_num overflow in slice {cur_slice}"))
            })?;
            if gseq != expected_gseq {
                return Err(ValidationError::Sequence(format!(
                    "global_frame_seq_num gap in slice {cur_slice}: expected {expected_gseq}, got {gseq}"
                )));
            }
        } else {
            let Some(need) = next_needed else {
                return Err(ValidationError::Sequence(format!(
                    "unexpected content frame (slice {slice}) after selected slices completed"
                )));
            };
            if slice < need {
                self.commit_partial_identity(&header, prefix, &mut warnings);
                self.check_backend_volume_seq(&header, &mut warnings);
                return Ok(FrameDecision::PartialSkipped { header, warnings });
            }
            if slice > need {
                return Err(ValidationError::Sequence(format!(
                    "expected slice {need}, got slice {slice}"
                )));
            }
            if ch_seq != 1 {
                return Err(ValidationError::Sequence(format!(
                    "selected slice {need} must start at channel_frame_seq_num=1, got {ch_seq}"
                )));
            }
            if gseq <= last_gseq {
                return Err(ValidationError::Sequence(format!(
                    "global_frame_seq_num did not advance for slice {need}: got {gseq}, previous {last_gseq}"
                )));
            }
        }

        self.commit_partial_identity(&header, prefix, &mut warnings);
        let p = self.partial.as_mut().expect("partial state present");
        if header.is_end() {
            p.active_slice = None;
            p.remaining.remove_slice(slice);
        } else {
            let next_ch = ch_seq.checked_add(1).ok_or_else(|| {
                ValidationError::Sequence(format!(
                    "channel_frame_seq_num overflow in slice {slice}"
                ))
            })?;
            p.active_slice = Some((slice, next_ch));
        }
        p.last_global_seq = gseq;
        self.record_replay_hash(gseq, ReplayRecord::Hash(logical_hash));
        self.next_global_seq = gseq.saturating_add(1);
        self.check_backend_volume_seq(&header, &mut warnings);
        Ok(FrameDecision::Accepted {
            header,
            logical_hash,
            is_replay: false,
            signature_status,
            warnings,
        })
    }

    fn advance_logical_frame(
        &mut self,
        header: &FrameHeader,
        logical_hash: Hash,
        warnings: &mut Vec<String>,
    ) -> Result<(), ValidationError> {
        if header.global_frame_seq_num != self.next_global_seq {
            return Err(ValidationError::Sequence(format!(
                "global_frame_seq_num gap: expected {}, got {}",
                self.next_global_seq, header.global_frame_seq_num
            )));
        }
        match header.channel_type {
            ChannelType::Catalog => self.validate_catalog_frame(header, logical_hash)?,
            ChannelType::Content => self.validate_content_frame(header, logical_hash)?,
            ChannelType::ArchiveEnd => self.validate_archive_end_frame(header, warnings)?,
        }
        self.record_replay_hash(header.global_frame_seq_num, ReplayRecord::Hash(logical_hash));
        self.next_global_seq = self.next_global_seq.saturating_add(1);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{
        FLAG_END, FLAG_SIDEBAND, PayloadKind, build_record, default_header_template,
        rebind_record_volume,
    };

    fn make_archive_records(uid_byte: u8, vol1: u64, vol2: u64) -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
        let uid = [uid_byte; 32];
        let mut h1 = default_header_template(
            PayloadKind::Raw,
            4,
            "vol-warn".to_owned(),
            uid,
            [0u8; 32],
            1_718_400_000,
        );
        h1.slice_seq_num = 1;
        h1.global_frame_seq_num = 1;
        h1.channel_frame_seq_num = 1;
        h1.volume_seq_num = vol1;
        let full_payload = vec![0x41u8; h1.max_payload_size()];
        let (f1, lh1, _) =
            build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h1, &full_payload, None).unwrap();

        let mut h2 = h1.clone();
        h2.global_frame_seq_num = 2;
        h2.channel_frame_seq_num = 2;
        h2.volume_seq_num = vol2;
        h2.flags = FLAG_END;
        let (f2, lh2, _) = build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h2, b"part-two", None).unwrap();

        let mut f1_replay_v2 = f1.clone();
        rebind_record_volume::<fn(&[u8; 32]) -> [u8; 72]>(&mut f1_replay_v2, vol2, &lh1, None)
            .unwrap();

        let c1 = chain_archive_digest_step(&[0u8; 32], &lh1);
        let c2 = chain_archive_digest_step(&c1, &lh2);
        let mut h3 = h2;
        h3.channel_type = ChannelType::ArchiveEnd;
        h3.slice_seq_num = 0;
        h3.global_frame_seq_num = 3;
        h3.channel_frame_seq_num = 0;
        h3.flags = FLAG_END | FLAG_SIDEBAND;
        h3.sideband_data = ArchiveEndSideband {
            total_slices: 1,
            total_content_bytes: u64::try_from(full_payload.len()).unwrap() + 8,
            archive_digest: c2,
        }
        .encode();
        let (f3, _, _) = build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h3, &[], None).unwrap();
        (f1, f1_replay_v2, f2, f3)
    }

    #[test]
    fn intra_volume_seq_change_warns_once_and_resets_across_volumes_and_archives() {
        let (f1, f1_rep_v2, f2_v2, f3_v2) = make_archive_records(0x11, 1, 2);

        // 1. Inside one backend volume: 1 -> 2 warns once; staying at 2 does not repeat.
        let mut v = FrameValidator::new(ValidationMode::Normal, SignaturePolicy::IntegrityOnly).unwrap();
        let FrameDecision::Accepted { warnings: w1, .. } = v.validate_record(&f1).unwrap() else {
            panic!("expected accepted");
        };
        assert_eq!(w1, Vec::<String>::new());
        let FrameDecision::Accepted { warnings: w2, .. } = v.validate_record(&f2_v2).unwrap() else {
            panic!("expected accepted");
        };
        assert_eq!(w2.len(), 1);
        assert!(w2[0].contains("from 1 to 2 at global_seq=2"));
        let FrameDecision::Accepted { warnings: w3, .. } = v.validate_record(&f3_v2).unwrap() else {
            panic!("expected accepted");
        };
        assert!(w3.is_empty(), "staying on vol=2 must not repeat warning: {w3:?}");

        // Second archive on the same volume with a different initial volume_seq_num must not warn.
        let (a2_f1, _, _, _) = make_archive_records(0x22, 5, 5);
        let FrameDecision::Accepted { warnings: wa2, .. } = v.validate_record(&a2_f1).unwrap() else {
            panic!("expected accepted");
        };
        assert!(wa2.is_empty(), "new archive on same volume must reset tracked vol: {wa2:?}");

        // 2. Across separate backend volumes (begin_backend_volume): replay + next frame on vol=2 do not warn.
        let mut mv = FrameValidator::new(ValidationMode::Restore, SignaturePolicy::IntegrityOnly).unwrap();
        mv.validate_record(&f1).unwrap();
        mv.begin_backend_volume();
        let FrameDecision::Accepted { is_replay, warnings: wr, .. } = mv.validate_record(&f1_rep_v2).unwrap() else {
            panic!("expected accepted replay");
        };
        assert!(is_replay);
        assert!(wr.is_empty(), "cross-volume replay must not warn: {wr:?}");
        let FrameDecision::Accepted { warnings: wn, .. } = mv.validate_record(&f2_v2).unwrap() else {
            panic!("expected accepted");
        };
        assert_eq!(wn, Vec::<String>::new());

        // 3. Salvage mode warns on intra-volume jump and resets on begin_backend_volume().
        let mut sv = FrameValidator::new(ValidationMode::Salvage, SignaturePolicy::IntegrityOnly).unwrap();
        let FrameDecision::Accepted { warnings: sw1, .. } = sv.validate_record(&f1).unwrap() else {
            panic!("expected accepted");
        };
        assert_eq!(sw1, Vec::<String>::new());
        let FrameDecision::Accepted { warnings: sw2, .. } = sv.validate_record(&f2_v2).unwrap() else {
            panic!("expected accepted");
        };
        assert_eq!(sw2.len(), 1);
        assert!(sw2[0].contains("from 1 to 2"));
    }

    #[test]
    fn partial_restore_validator_enforces_slice_order_replay_and_missing_at_end() {
        let uid = [0x33u8; 32];
        let mk_rec = |ch: ChannelType, slice: u64, gseq: u64, cseq: u64, vol: u64, flags: u64, body: &[u8]| {
            let mut h = default_header_template(
                PayloadKind::Pax, 4, "partial-test".to_owned(), uid, [0u8; 32], 1_718_400_000,
            );
            h.channel_type = ch;
            h.slice_seq_num = slice;
            h.global_frame_seq_num = gseq;
            h.channel_frame_seq_num = cseq;
            h.volume_seq_num = vol;
            h.flags = flags;
            build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h, body, None).unwrap()
        };
        let full = vec![0x61u8; 3584];
        let (f_cat, _, _) = mk_rec(ChannelType::Catalog, 0, 1, 1, 1, FLAG_END, b"/neotape-plan/1\0\n");
        let (f_s1, _, _) = mk_rec(ChannelType::Content, 1, 2, 1, 1, FLAG_END, b"slice1");
        let (s2_head, lh_s2_head, _) = mk_rec(ChannelType::Content, 2, 3, 1, 1, 0, &full);
        let mut s2_head_v2 = s2_head.clone();
        rebind_record_volume::<fn(&[u8; 32]) -> [u8; 72]>(&mut s2_head_v2, 2, &lh_s2_head, None)
            .unwrap();
        let (s2_tail, _, _) = mk_rec(ChannelType::Content, 2, 4, 2, 2, FLAG_END, b"slice2-tail");
        let (f_s3, _, _) = mk_rec(ChannelType::Content, 3, 5, 1, 2, FLAG_END, b"slice3");
        let mut h_end = default_header_template(
            PayloadKind::Pax, 4, "partial-test".to_owned(), uid, [0u8; 32], 1_718_400_000,
        );
        h_end.channel_type = ChannelType::ArchiveEnd;
        h_end.slice_seq_num = 0;
        h_end.channel_frame_seq_num = 0;
        h_end.global_frame_seq_num = 6;
        h_end.volume_seq_num = 2;
        h_end.flags = FLAG_END | FLAG_SIDEBAND;
        h_end.sideband_data = ArchiveEndSideband {
            total_slices: 3, total_content_bytes: 3611, archive_digest: [0x55; 32],
        }.encode();
        let (f_end, _, _) = build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h_end, &[], None).unwrap();

        // 1. Wrong later slice first (slice 3 when expecting 2) fails WITHOUT locking identity.
        let sel = SliceSelection::parse_spec("2").unwrap();
        let mut v =
            FrameValidator::new_partial(ValidationMode::Restore, SignaturePolicy::IntegrityOnly, sel)
                .unwrap();
        assert!(matches!(v.validate_record(&f_s3), Err(ValidationError::Sequence(_))));
        assert!(!v.has_identity());
        assert!(matches!(v.validate_record(&s2_tail), Err(ValidationError::Sequence(_))));
        assert!(!v.has_identity());

        // 2. Skip catalog and slice 1, accept slice 2 across volume replay, complete on END.
        assert!(matches!(
            v.validate_record(&f_cat).unwrap(),
            FrameDecision::PartialSkipped { .. }
        ));
        assert!(matches!(
            v.validate_record(&f_s1).unwrap(),
            FrameDecision::PartialSkipped { .. }
        ));
        assert!(matches!(
            v.validate_record(&s2_head).unwrap(),
            FrameDecision::Accepted { is_replay: false, .. }
        ));
        v.begin_backend_volume();
        assert!(matches!(
            v.validate_record(&s2_head_v2).unwrap(),
            FrameDecision::Accepted { is_replay: true, .. }
        ));
        assert!(matches!(
            v.validate_record(&s2_tail).unwrap(),
            FrameDecision::Accepted { is_replay: false, .. }
        ));
        assert!(v.partial_complete());

        // 3. archive_end distinguishes non-existent slice (> total_slices => fatal ArchiveEnd)
        //    from missing earlier existing slice (<= total_slices => recoverable Sequence).
        let sel_missing = SliceSelection::parse_spec("4").unwrap();
        let mut vm = FrameValidator::new_partial(
            ValidationMode::Restore,
            SignaturePolicy::IntegrityOnly,
            sel_missing,
        )
        .unwrap();
        assert!(matches!(
            vm.validate_record(&f_end),
            Err(ValidationError::ArchiveEnd(msg)) if msg.contains("requested slice(s) 4")
        ));
        let sel_earlier = SliceSelection::parse_spec("3").unwrap();
        let mut ve = FrameValidator::new_partial(
            ValidationMode::Restore,
            SignaturePolicy::IntegrityOnly,
            sel_earlier,
        )
        .unwrap();
        assert!(matches!(
            ve.validate_record(&f_end),
            Err(ValidationError::Sequence(msg)) if msg.contains("requested slice(s) 3")
        ));
    }

    #[test]
    fn partial_restore_rejects_intra_slice_global_gap_and_u64_max_seq_overflow() {
        let uid = [0x44u8; 32];
        let mk = |slice: u64, gseq: u64, cseq: u64, flags: u64, body: &[u8]| {
            let mut h = default_header_template(
                PayloadKind::Pax, 4, "gap-test".to_owned(), uid, [0u8; 32], 1_718_400_000,
            );
            h.channel_type = ChannelType::Content;
            h.slice_seq_num = slice;
            h.global_frame_seq_num = gseq;
            h.channel_frame_seq_num = cseq;
            h.volume_seq_num = 1;
            h.flags = flags;
            build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h, body, None).unwrap().0
        };
        let full = vec![0x62u8; 3584];
        let f1 = mk(1, 1, 1, 0, &full);
        let f2_gap = mk(1, 3, 2, FLAG_END, b"skipped-gseq-2");
        let sel = SliceSelection::parse_spec("1").unwrap();
        let mut v =
            FrameValidator::new_partial(ValidationMode::Restore, SignaturePolicy::IntegrityOnly, sel)
                .unwrap();
        assert!(matches!(v.validate_record(&f1).unwrap(), FrameDecision::Accepted { .. }));
        assert!(matches!(
            v.validate_record(&f2_gap),
            Err(ValidationError::Sequence(msg)) if msg.contains("global_frame_seq_num gap")
        ));

        // Sequence numbers at u64::MAX must return Sequence errors without arithmetic overflow.
        let max_ch = mk(1, 10, u64::MAX, 0, &full);
        let mut vn = FrameValidator::new(ValidationMode::Normal, SignaturePolicy::IntegrityOnly)
            .unwrap();
        assert!(matches!(vn.validate_record(&max_ch), Err(ValidationError::Sequence(_))));
        let max_gseq_head = mk(1, u64::MAX, 1, 0, &full);
        let max_gseq_next = mk(1, u64::MAX, 2, FLAG_END, b"wrap");
        let mut vp = FrameValidator::new_partial(
            ValidationMode::Restore,
            SignaturePolicy::IntegrityOnly,
            SliceSelection::parse_spec("1").unwrap(),
        )
        .unwrap();
        assert!(matches!(vp.validate_record(&max_gseq_head).unwrap(), FrameDecision::Accepted { .. }));
        assert!(matches!(vp.validate_record(&max_gseq_next), Err(ValidationError::Sequence(_))));
    }
}
