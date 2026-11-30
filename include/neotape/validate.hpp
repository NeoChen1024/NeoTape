#pragma once

#include "neotape/format.hpp"

#include <array>
#include <cstddef>
#include <deque>
#include <optional>
#include <string>

namespace neotape {

enum class RestoreFrameValidationStatus { ok, warning, fatal };

struct RestoreFrameValidation {
    RestoreFrameValidationStatus status = RestoreFrameValidationStatus::ok;
    std::string message;
};

// Archive-level frame sequence validator.
//
// Feed frames in archival order via validate(). The validator tracks
// continuity invariants across the entire archive:
//
//   - global_frame_seq_num   monotonically increasing by 1
//   - volume_block_size      constant across all frames
//   - archive identity       uuid/label/created_utc/payload_kind constant
//   - slice_seq_num          starts at 0, increments by at most 1
//   - channel_frame_seq_num  contiguous per (slice, channel) group
//   - archive_end            final frame, carries CLEAN_END and valid summary
//
// Thread-compatible: single-threaded use only.
struct FrameValidator {
    bool last_was_replay = false;
    void begin_connection();

    // --- public state (read-only after feeding) ---
    bool has_identity = false;
    std::string archive_uuid;
    std::string archive_label;
    int64_t created_utc = created_utc_unspecified;
    PayloadKind payload_kind = PayloadKind::RAW;
    uint64_t expected_global_frame_seq = 0;
    uint64_t current_slice_seq_num = 0;
    uint32_t volume_block_size = 0; // decoded bytes
    uint64_t observed_total_slices = 0;
    uint64_t observed_content_bytes = 0;
    Hash observed_archive_digest{};
    std::optional<ArchiveEndSummary> archive_end_summary;
    bool had_advisory_metadata_hash_failure = false;
    bool saw_any_frame = false;
    bool saw_archive_end = false;

    // Each slice channel keeps an independent sequence stream and END state.
    std::array<uint64_t, 2> next_channel_seq{};
    std::array<bool, 2> channel_seen{};
    std::array<bool, 2> channel_ended{};
    // After seeding mid-archive, a channel's first frame in the seeded slice
    // may arrive at any channel_frame_seq_num.
    std::array<bool, 2> channel_seq_unknown{};
    bool stream_start_seeded = false;

    // Seed connection-local validation when reading begins at a volume
    // boundary rather than archive-global frame zero. The supplied header is
    // still validated normally by the next validate() call.
    void seed_for_stream_start(const FrameHeader &header);

    // Validate one frame's place in the archive. Returns an error
    // description or std::nullopt.
    //
    // `frame` comes from check_frame(data, size); `data` is hashed into
    // `logical_frame_hash` for replay comparison and `archive_digest`.
    // `allow_bad_hash` admits a metadata frame whose hash failed for state
    // tracking only (restore-mode advisory metadata).
    std::optional<std::string> validate(const CheckedFrame &frame,
                                        const uint8_t *data,
                                        bool allow_bad_hash = false);

    // Restore-mode policy: a metadata-only frame_hash mismatch (and any
    // resulting archive_digest mismatch at archive_end) is downgraded to a
    // warning. Callers enforce signature policy before relying on it.
    RestoreFrameValidation validate_restore_frame(const CheckedFrame &frame,
                                                  const uint8_t *data);

    // Salvage mode keeps frame integrity and unambiguous record framing
    // mandatory, but deliberately does not enforce archive identity,
    // sequencing, channel ordering, or clean-completion consistency.
    RestoreFrameValidation validate_salvage_frame(const CheckedFrame &frame,
                                                  const uint8_t *data);

    // Reset to initial state (for inspecting a new archive).
    void reset();

  private:
    struct ReplayIdentity {
        uint64_t global_seq;
        Hash logical_hash;
    };
    std::deque<ReplayIdentity> replay_history_;
    std::optional<uint64_t> replay_next_;
    bool archive_digest_warned_ = false;
    std::optional<std::string> validate_impl(const CheckedFrame &frame,
                                             const uint8_t *data,
                                             bool allow_bad_hash,
                                             bool allow_advisory_digest_warn);
    std::optional<std::string> check_replay(const CheckedFrame &frame,
                                            const uint8_t *data);
    void remember_record(uint64_t global_seq, const Hash &logical_hash);
};

} // namespace neotape
