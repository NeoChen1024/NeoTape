#include "neotape/frame_builder.hpp"

#include <algorithm>
#include <cassert>
#include <cstring>
#include <span>
#include <stdexcept>
#include <vector>

namespace neotape {

// ── Frame record helpers ──────────────────────────────────────────────

namespace {

void copy_header_to_record(const HeaderBytes &header,
                           std::vector<std::byte> &record) {
    for (std::size_t i = 0; i < header.size(); ++i) {
        record[i] = static_cast<std::byte>(header[i]);
    }
}

} // namespace

void finalize_record(FrameHeader &header, std::vector<std::byte> &record,
                     const SignifySecretKey *signer) {
    if (signer != nullptr) {
        header.flags |= frame_flag_signed;
    } else {
        header.flags &= ~frame_flag_signed;
    }
    header.signature.fill(0);

    HeaderBytes header_bytes = serialize_frame_header(header);
    copy_header_to_record(header_bytes, record);
    header.frame_hash = compute_frame_hash(
        reinterpret_cast<const uint8_t *>(record.data()), record.size());
    if (signer != nullptr) {
        header.signature = sign_frame_hash(*signer, header.frame_hash);
    }
    header_bytes = serialize_frame_header(header);
    copy_header_to_record(header_bytes, record);
}

void patch_volume_seq_num(std::vector<std::byte> &record,
                          uint64_t new_volume_seq_num,
                          const SignifySecretKey *signer) {
    FrameHeader hdr = parse_fixed_header(
        reinterpret_cast<const uint8_t *>(record.data()), record.size());
    bool const wants_signed = signer != nullptr;
    bool const has_hash = std::ranges::any_of(
        hdr.frame_hash, [](uint8_t byte) { return byte != 0; });
    if (hdr.volume_seq_num == new_volume_seq_num &&
        has_frame_flag_signed(hdr.flags) == wants_signed && has_hash) {
        return;
    }
    hdr.volume_seq_num = new_volume_seq_num;
    finalize_record(hdr, record, signer);
}

std::vector<std::byte> build_archive_end_record(
    uint32_t block_size, uint64_t volume_seq_num,
    const std::string &archive_uuid, const std::string &archive_name,
    int64_t created_utc, PayloadKind payload_kind, uint64_t global_seq_num,
    const ArchiveEndSummary &summary, const SignifySecretKey *signer) {
    FrameHeader h;
    h.channel_type = ChannelType::ARCHIVE_END;
    h.volume_block_size_kib = static_cast<uint16_t>(block_size / 1024U);
    h.archive_uuid = archive_uuid;
    h.archive_label = archive_name;
    h.created_utc = created_utc;
    h.payload_kind = payload_kind;
    h.volume_seq_num = volume_seq_num;
    h.global_frame_seq_num = global_seq_num;
    h.slice_seq_num = 0;
    h.channel_frame_seq_num = 0;
    h.frame_payload_size = 0;
    h.flags = frame_flag_end | frame_flag_sideband | frame_flag_clean_end;
    h.sideband_data = encode_archive_end_sideband(summary);

    std::vector<std::byte> record(block_size, std::byte{0});
    finalize_record(h, record, signer);
    return record;
}

FrameBuilder::FrameBuilder(uint32_t block_size, std::string archive_uuid,
                           std::string archive_name, int64_t created_utc,
                           PayloadKind payload_kind, uint64_t first_global_seq,
                           uint64_t initial_content_bytes,
                           Hash initial_archive_digest, bool signed_frames)
    : block_size_(block_size), archive_uuid_(std::move(archive_uuid)),
      archive_name_(std::move(archive_name)), created_utc_(created_utc),
      payload_kind_(payload_kind), global_frame_seq_num_(first_global_seq),
      total_content_bytes_(initial_content_bytes),
      archive_digest_(initial_archive_digest), signed_frames_(signed_frames) {}

uint32_t FrameBuilder::payload_capacity() const {
    return block_size_ - fixed_header_size;
}

void FrameBuilder::begin_channel(uint64_t slice_num, ChannelType channel) {
    assert(pending_.empty());
    assert(channel != ChannelType::ARCHIVE_END);
    current_slice_ = slice_num;
    channel_ = channel;
    channel_frame_seq_num_ = 0;
}

std::vector<BuiltFrame> FrameBuilder::feed(std::span<const std::byte> bytes) {
    pending_.insert(pending_.end(), bytes.begin(), bytes.end());

    std::vector<BuiltFrame> out;
    const uint32_t cap = payload_capacity();
    while (pending_.size() > cap) {
        BuiltFrame frame = build_frame(
            std::span<const std::byte>(pending_.data(), cap), false);
        pending_.erase(pending_.begin(), pending_.begin() + cap);
        out.push_back(std::move(frame));
    }
    return out;
}

std::vector<BuiltFrame> FrameBuilder::flush() {
    std::vector<BuiltFrame> out;
    if (pending_.empty()) {
        return out;
    }
    out.push_back(build_frame(
        std::span<const std::byte>(pending_.data(), pending_.size()), true));
    pending_.clear();
    return out;
}

BuiltFrame FrameBuilder::build_archive_end() const {
    if (!pending_.empty()) {
        throw std::logic_error(
            "archive_end requested while payload bytes are not flushed");
    }
    return BuiltFrame{
        build_archive_end_record(block_size_, 0, archive_uuid_, archive_name_,
                                 created_utc_, payload_kind_,
                                 global_frame_seq_num_, end_summary()),
        global_frame_seq_num_};
}

BuiltFrame FrameBuilder::build_frame(std::span<const std::byte> payload,
                                     bool is_final) {
    assert(payload.size() <= payload_capacity());

    uint64_t const flags = (is_final ? frame_flag_end : 0ULL) |
                           (signed_frames_ ? frame_flag_signed : 0ULL);

    FrameHeader fh;
    fh.channel_type = channel_;
    fh.volume_block_size_kib = static_cast<uint16_t>(block_size_ / 1024U);
    fh.archive_uuid = archive_uuid_;
    fh.archive_label = archive_name_;
    fh.created_utc = created_utc_;
    fh.payload_kind = payload_kind_;
    fh.volume_seq_num = 0;
    fh.global_frame_seq_num = global_frame_seq_num_++;
    fh.slice_seq_num = current_slice_;
    fh.channel_frame_seq_num = channel_frame_seq_num_++;
    fh.frame_payload_size = static_cast<uint32_t>(payload.size());
    fh.flags = flags;

    std::vector<std::byte> record(block_size_, std::byte{0});
    HeaderBytes const header = serialize_frame_header(fh);
    copy_header_to_record(header, record);
    std::copy(payload.begin(), payload.end(),
              record.begin() + static_cast<std::ptrdiff_t>(fixed_header_size));

    total_slices_ = std::max(total_slices_, current_slice_ + 1);
    if (channel_ == ChannelType::CH_CONTENT) {
        total_content_bytes_ += fh.frame_payload_size;
    }
    Hash const logical_hash = compute_logical_frame_hash(
        reinterpret_cast<const uint8_t *>(record.data()), record.size());
    archive_digest_ = advance_archive_digest(archive_digest_, logical_hash);

    return BuiltFrame{std::move(record), fh.global_frame_seq_num};
}

// ── Frame retention buffer ───────────────────────────────────────────

FrameRetentionBuffer::FrameRetentionBuffer(size_t max_frames)
    : max_frames_(max_frames) {}

void FrameRetentionBuffer::add(uint64_t global_seq_num,
                               std::vector<std::byte> record) {
    if (frames_.size() == max_frames_) {
        frames_.pop_front();
    }
    frames_.push_back(RetainedFrame{global_seq_num, std::move(record), false});
}

void FrameRetentionBuffer::ack(uint64_t global_seq_num) {
    for (auto it = frames_.begin(); it != frames_.end(); ++it) {
        if (it->global_seq_num == global_seq_num) {
            frames_.erase(it);
            return;
        }
    }
}

void FrameRetentionBuffer::mark_trailing_tape_eof(uint64_t global_seq_num) {
    for (auto &f : frames_) {
        if (f.global_seq_num == global_seq_num) {
            f.trailing_tape_eof = true;
            return;
        }
    }
}

const RetainedFrame *FrameRetentionBuffer::find(uint64_t global_seq_num) const {
    for (const auto &f : frames_) {
        if (f.global_seq_num == global_seq_num) {
            return &f;
        }
    }
    return nullptr;
}

} // namespace neotape
