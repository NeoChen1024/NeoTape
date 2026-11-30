#include "neotape/validate.hpp"

#include <algorithm>
#include <format>
#include <string>
#include <utility>

namespace neotape {

using std::format;
using std::string;

namespace {

std::size_t channel_index(ChannelType type) {
    switch (type) {
    case ChannelType::CH_CONTENT:
        return 0;
    case ChannelType::CH_METADATA:
        return 1;
    case ChannelType::ARCHIVE_END:
        break;
    }
    throw std::runtime_error("archive_end has no slice channel index");
}

bool all_seen_channels_ended(const FrameValidator &validator) {
    for (std::size_t i = 0; i < validator.channel_seen.size(); ++i) {
        if (validator.channel_seen[i] && !validator.channel_ended[i]) {
            return false;
        }
    }
    return true;
}

} // namespace

// -----------------------------------------------------------------------
// FrameValidator — archive-level state machine
// -----------------------------------------------------------------------

void FrameValidator::seed_for_stream_start(const FrameHeader &header) {
    reset();
    expected_global_frame_seq = header.global_frame_seq_num;
    current_slice_seq_num = header.slice_seq_num;
    // Seeding at global frame 0 observes the full logical stream, so
    // whole-archive summary checks remain active.
    stream_start_seeded = header.global_frame_seq_num != 0;
    if (stream_start_seeded) {
        channel_seq_unknown.fill(true);
    }
}

void FrameValidator::remember_record(uint64_t global_seq,
                                     const Hash &logical_hash) {
    replay_history_.push_back({global_seq, logical_hash});
    if (replay_history_.size() > max_replay_window)
        replay_history_.pop_front();
}

void FrameValidator::begin_connection() { replay_next_.reset(); }

std::optional<string> FrameValidator::check_replay(const CheckedFrame &frame,
                                                   const uint8_t *data) {
    FrameHeader const &header = frame.header;
    if (header.global_frame_seq_num < expected_global_frame_seq) {
        if (!frame.hash_ok || !frame.size_ok)
            return "replay failed frame integrity";
        auto const found =
            std::ranges::find_if(replay_history_, [&](const auto &entry) {
                return entry.global_seq == header.global_frame_seq_num;
            });
        if (found == replay_history_.end())
            return "cannot verify replay: prior comparison state unavailable";
        if (compute_logical_frame_hash(data, decoded_block_size(header)) !=
            found->logical_hash)
            return "conflicting replay record";
        if (replay_next_ && *replay_next_ != header.global_frame_seq_num)
            return "non-contiguous replay suffix";
        replay_next_ = header.global_frame_seq_num + 1;
        if (*replay_next_ == expected_global_frame_seq)
            replay_next_.reset();
        last_was_replay = true;
        return std::nullopt;
    }
    if (replay_next_)
        return "new frame before replay suffix completed";
    return std::nullopt;
}

std::optional<string> FrameValidator::validate(const CheckedFrame &frame,
                                               const uint8_t *data,
                                               bool allow_bad_hash) {
    archive_digest_warned_ = false;
    return validate_impl(frame, data, allow_bad_hash, false);
}

std::optional<string>
FrameValidator::validate_impl(const CheckedFrame &frame, const uint8_t *data,
                              bool allow_bad_hash,
                              bool allow_advisory_digest_warn) {
    FrameHeader const &header = frame.header;
    last_was_replay = false;
    if (auto error = check_replay(frame, data))
        return error;
    if (last_was_replay)
        return std::nullopt;
    if (saw_archive_end) {
        return format("frame after archive_end at global_seq={}",
                      header.global_frame_seq_num);
    }

    bool const had_previous_frame = saw_any_frame;

    const uint32_t block_size = decoded_block_size(header);
    if (!frame.size_ok)
        return format("record size does not match decoded block size {}",
                      block_size);
    if (!frame.hash_ok && !allow_bad_hash)
        return format("frame hash mismatch at global_seq={}",
                      header.global_frame_seq_num);
    if (!frame.padding_ok)
        return format("non-zero payload padding at global_seq={}",
                      header.global_frame_seq_num);

    // --- archive-wide identity consistency ---
    if (!has_identity) {
        has_identity = true;
        volume_block_size = block_size;
        archive_uuid = header.archive_uuid;
        archive_label = header.archive_label;
        created_utc = header.created_utc;
        payload_kind = header.payload_kind;
    } else {
        if (block_size != volume_block_size) {
            return format("volume block size changed from {} to {}",
                          volume_block_size, block_size);
        }
        if (header.archive_uuid != archive_uuid) {
            return "archive_uuid mismatch";
        }
        if (header.archive_label != archive_label) {
            return "archive_label mismatch";
        }
        if (header.created_utc != created_utc) {
            return "created_utc mismatch";
        }
        if (header.payload_kind != payload_kind) {
            return "payload_kind mismatch";
        }
    }

    // --- global_frame_seq_num ---
    if (header.global_frame_seq_num != expected_global_frame_seq) {
        return format("global_frame_seq_num {} != expected {}",
                      header.global_frame_seq_num, expected_global_frame_seq);
    }

    // --- archive_end ---
    if (header.channel_type == ChannelType::ARCHIVE_END) {
        if (had_previous_frame && !all_seen_channels_ended(*this)) {
            return format("archive_end before all slice channels reached END "
                          "at global_seq={}",
                          header.global_frame_seq_num);
        }
        ArchiveEndSummary const summary =
            decode_archive_end_sideband(header.sideband_data);
        if (!stream_start_seeded) {
            if (summary.total_slices != observed_total_slices) {
                return format("archive_end total_slices {} != expected {}",
                              summary.total_slices, observed_total_slices);
            }
            if (summary.total_content_bytes != observed_content_bytes) {
                return format(
                    "archive_end total_content_bytes {} != expected {}",
                    summary.total_content_bytes, observed_content_bytes);
            }
            if (summary.archive_digest != observed_archive_digest) {
                if (allow_advisory_digest_warn &&
                    had_advisory_metadata_hash_failure) {
                    archive_digest_warned_ = true;
                } else {
                    return "archive_end archive_digest mismatch";
                }
            }
        }
        expected_global_frame_seq = header.global_frame_seq_num + 1;
        archive_end_summary = summary;
        saw_archive_end = true;
        if (frame.hash_ok) {
            remember_record(header.global_frame_seq_num,
                            compute_logical_frame_hash(data, block_size));
        }
        return std::nullopt;
    }

    // --- slice_seq_num ---
    if (!saw_any_frame) {
        if (!stream_start_seeded && header.slice_seq_num != 0) {
            return format("first frame slice_seq_num {} != 0",
                          header.slice_seq_num);
        }
        current_slice_seq_num = header.slice_seq_num;
        saw_any_frame = true;
    }

    if (header.slice_seq_num != current_slice_seq_num) {
        if (header.slice_seq_num != current_slice_seq_num + 1) {
            return format("slice_seq_num {} jumped from {}",
                          header.slice_seq_num, current_slice_seq_num);
        }
        if (had_previous_frame && !all_seen_channels_ended(*this)) {
            return format("slice transition before all channels reached END "
                          "at global_seq={}",
                          header.global_frame_seq_num);
        }
        current_slice_seq_num = header.slice_seq_num;
        next_channel_seq.fill(0);
        channel_seen.fill(false);
        channel_ended.fill(false);
        channel_seq_unknown.fill(false);
    }

    std::size_t const index = channel_index(header.channel_type);
    if (channel_ended[index]) {
        return format("{} frame after channel END in slice {}",
                      channel_type_name(header.channel_type),
                      header.slice_seq_num);
    }
    if (std::exchange(channel_seq_unknown[index], false))
        next_channel_seq[index] = header.channel_frame_seq_num;
    if (header.channel_frame_seq_num != next_channel_seq[index]) {
        return format("channel_frame_seq_num {} != expected {} for {}",
                      header.channel_frame_seq_num, next_channel_seq[index],
                      channel_type_name(header.channel_type));
    }

    expected_global_frame_seq = header.global_frame_seq_num + 1;
    channel_seen[index] = true;
    next_channel_seq[index] = header.channel_frame_seq_num + 1;
    channel_ended[index] = has_frame_flag_end(header.flags);
    observed_total_slices = header.slice_seq_num + 1;
    if (header.channel_type == ChannelType::CH_CONTENT) {
        observed_content_bytes += header.frame_payload_size;
    }

    if (frame.hash_ok) {
        Hash const logical_hash = compute_logical_frame_hash(data, block_size);
        if (!stream_start_seeded) {
            observed_archive_digest =
                advance_archive_digest(observed_archive_digest, logical_hash);
        }
        remember_record(header.global_frame_seq_num, logical_hash);
    } else {
        had_advisory_metadata_hash_failure = true;
    }
    return std::nullopt;
}

RestoreFrameValidation
FrameValidator::validate_restore_frame(const CheckedFrame &frame,
                                       const uint8_t *data) {
    bool const advisory = frame.header.channel_type == ChannelType::CH_METADATA;
    archive_digest_warned_ = false;
    if (auto err = validate_impl(frame, data, advisory, true))
        return {RestoreFrameValidationStatus::fatal, std::move(*err)};
    if (!frame.hash_ok)
        return {RestoreFrameValidationStatus::warning,
                format("metadata frame hash mismatch at global_seq={}",
                       frame.header.global_frame_seq_num)};
    if (archive_digest_warned_)
        return {RestoreFrameValidationStatus::warning,
                "archive_end archive_digest mismatch after metadata hash "
                "failure"};
    return {RestoreFrameValidationStatus::ok, {}};
}

RestoreFrameValidation
FrameValidator::validate_salvage_frame(const CheckedFrame &frame,
                                       const uint8_t *data) {
    FrameHeader const &header = frame.header;
    last_was_replay = false;
    if (!frame.size_ok || !frame.hash_ok || !frame.padding_ok)
        return {RestoreFrameValidationStatus::fatal,
                format("frame {} at global_seq={}",
                       !frame.size_ok   ? "size mismatch"
                       : !frame.hash_ok ? "hash mismatch"
                                        : "has non-zero payload padding",
                       header.global_frame_seq_num)};
    if (archive_uuid != header.archive_uuid) {
        replay_history_.clear();
        replay_next_.reset();
        expected_global_frame_seq = 0;
        archive_uuid = header.archive_uuid;
    }
    if (auto error = check_replay(frame, data))
        return {RestoreFrameValidationStatus::fatal, std::move(*error)};
    if (!last_was_replay) {
        remember_record(
            header.global_frame_seq_num,
            compute_logical_frame_hash(data, decoded_block_size(header)));
        expected_global_frame_seq = header.global_frame_seq_num + 1;
    }
    return {RestoreFrameValidationStatus::ok, {}};
}

void FrameValidator::reset() {
    last_was_replay = false;
    replay_history_.clear();
    replay_next_.reset();
    archive_digest_warned_ = false;
    has_identity = false;
    archive_uuid.clear();
    archive_label.clear();
    created_utc = created_utc_unspecified;
    payload_kind = PayloadKind::RAW;
    expected_global_frame_seq = 0;
    current_slice_seq_num = 0;
    volume_block_size = 0;
    observed_total_slices = 0;
    observed_content_bytes = 0;
    observed_archive_digest.fill(0);
    archive_end_summary.reset();
    had_advisory_metadata_hash_failure = false;
    saw_any_frame = false;
    saw_archive_end = false;
    next_channel_seq.fill(0);
    channel_seen.fill(false);
    channel_ended.fill(false);
    channel_seq_unknown.fill(false);
    stream_start_seeded = false;
}

} // namespace neotape
