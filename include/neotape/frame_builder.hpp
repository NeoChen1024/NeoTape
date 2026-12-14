#pragma once

#include "neotape/format.hpp"
#include "neotape/signature.hpp"

#include <cstddef>
#include <cstdint>
#include <deque>
#include <optional>
#include <span>
#include <string>
#include <vector>

namespace neotape {

// ── Frame record helpers ──────────────────────────────────────────────

// Serialize the header into the record, compute BLAKE3 frame hash over
// the full record, optionally sign `frame_hash`, and patch the final
// header back into the record in-place.
void finalize_record(FrameHeader &header, std::vector<std::byte> &record,
                     const SignifySecretKey *signer = nullptr);

// Update the volume_seq_num in a frame record and re-finalize hash/signature.
void patch_volume_seq_num(std::vector<std::byte> &record,
                          uint64_t new_volume_seq_num,
                          const SignifySecretKey *signer = nullptr);

// Build a complete archive_end record.
std::vector<std::byte>
build_archive_end_record(uint32_t block_size, uint64_t volume_seq_num,
                         const std::string &archive_uuid,
                         const std::string &archive_name, int64_t created_utc,
                         PayloadKind payload_kind, uint64_t global_seq_num,
                         const ArchiveEndSummary &summary = {},
                         const SignifySecretKey *signer = nullptr);

// ── Frame retention buffer ───────────────────────────────────────────

// Bounded circular buffer that retains recently-sent frames so they can
// be re-sent if the client window allows retransmission (without waiting
// for the producer thread), or acknowledged and evicted.
struct RetainedFrame {
    uint64_t global_seq_num = 0;
    std::vector<std::byte> record;
    bool trailing_tape_eof = false;
};

class FrameRetentionBuffer {
  public:
    explicit FrameRetentionBuffer(size_t max_frames);

    void add(uint64_t global_seq_num, std::vector<std::byte> record);
    void ack(uint64_t global_seq_num);
    void mark_trailing_tape_eof(uint64_t global_seq_num);
    [[nodiscard]] const RetainedFrame *find(uint64_t global_seq_num) const;

  private:
    size_t max_frames_;
    std::deque<RetainedFrame> frames_;
};

// A fully built ch_content or ch_metadata frame.
struct BuiltFrame {
    std::vector<std::byte> record;
    uint64_t global_seq_num = 0;
};

// Frame builder for one slice channel at a time (ch_content by default).
//
// Accumulates payload bytes and produces complete NeoTape records when a
// full frame is available. Correctly tracks:
//   - global_frame_seq_num (monotonic across the archive)
//   - channel_frame_seq_num (per (slice, channel) group)
//   - channel_frame_seq_num == 0 on the first frame of a channel group
//   - END flag on the final frame (signalled by flush())
//   - archive-wide slice count, content byte total, and linear archive_digest
//
// Server-mode records are emitted with header fields and payload
// populated but without a finalized `frame_hash`/signature. The volume
// server finalizes them once when assigning the volume_seq_num.
class FrameBuilder {
  public:
    // `first_global_seq`, `initial_content_bytes`, and
    // `initial_archive_digest` are non-zero when resuming an archive.
    FrameBuilder(uint32_t block_size, std::string archive_uuid,
                 std::string archive_name,
                 int64_t created_utc = created_utc_unspecified,
                 PayloadKind payload_kind = PayloadKind::RAW,
                 uint64_t first_global_seq = 0,
                 uint64_t initial_content_bytes = 0,
                 Hash initial_archive_digest = {}, bool signed_frames = false);

    [[nodiscard]] uint32_t payload_capacity() const;

    // Start a channel run in a slice. Resets the within-channel sequence
    // number but does NOT flush pending bytes (caller should flush first).
    void begin_channel(uint64_t slice_num,
                       ChannelType channel = ChannelType::CH_CONTENT);

    // Append payload bytes. Returns zero or more complete frames.
    std::vector<BuiltFrame> feed(std::span<const std::byte> bytes);

    // Force remaining bytes into the run's final (END) frame.
    std::vector<BuiltFrame> flush();

    [[nodiscard]] uint64_t next_global_seq_num() const {
        return global_frame_seq_num_;
    }

    [[nodiscard]] uint64_t current_slice_seq_num() const {
        return current_slice_;
    }

    [[nodiscard]] uint64_t total_content_bytes() const {
        return total_content_bytes_;
    }

    [[nodiscard]] const Hash &archive_digest() const { return archive_digest_; }

    [[nodiscard]] ArchiveEndSummary end_summary() const {
        return ArchiveEndSummary{
            .total_slices = total_slices_,
            .total_content_bytes = total_content_bytes_,
            .archive_digest = archive_digest_,
        };
    }

    // The archive_end record that follows the frames built so far. It has
    // the identity of those frames and their summary. The volume server
    // assigns its volume_seq_num. Throws if payload bytes wait for flush().
    [[nodiscard]] BuiltFrame build_archive_end() const;

  private:
    BuiltFrame build_frame(std::span<const std::byte> payload, bool is_final);

    uint32_t block_size_;
    std::string archive_uuid_;
    std::string archive_name_;
    int64_t created_utc_;
    PayloadKind payload_kind_;
    uint64_t global_frame_seq_num_ = 0;
    uint64_t channel_frame_seq_num_ = 0;
    uint64_t current_slice_ = 0;
    uint64_t total_slices_ = 0;
    uint64_t total_content_bytes_ = 0;
    Hash archive_digest_{};
    bool signed_frames_ = false;
    ChannelType channel_ = ChannelType::CH_CONTENT;
    std::vector<std::byte> pending_;
};

} // namespace neotape
