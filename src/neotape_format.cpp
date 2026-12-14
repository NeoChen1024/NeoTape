#include "neotape/common.hpp"
#include "neotape/format.hpp"

#include <blake3.h>

#include <algorithm>
#include <array>
#include <cstring>
#include <format>
#include <limits>
#include <random>
#include <stdexcept>
#include <string_view>
#include <vector>

namespace neotape {

using std::size_t;
using std::string;
using std::string_view;

namespace {

constexpr size_t off_magic = 0;
constexpr size_t off_header_version = 8;
constexpr size_t off_channel_type = 9;
constexpr size_t off_volume_block_size_kib = 10;
constexpr size_t off_archive_uuid = 12;
constexpr size_t off_archive_label = 49;
constexpr size_t off_created_utc = 114;
constexpr size_t off_payload_kind = 122;
constexpr size_t off_volume_seq_num = 123;
constexpr size_t off_global_frame_seq_num = 131;
constexpr size_t off_slice_seq_num = 139;
constexpr size_t off_channel_frame_seq_num = 147;
constexpr size_t off_frame_payload_size = 155;
constexpr size_t off_flags = 159;
constexpr size_t off_reserved = 167;
constexpr size_t reserved_size = 113;
constexpr size_t off_sideband = 280;
constexpr size_t off_signature = 408;
constexpr size_t off_frame_hash = 480;

constexpr size_t sb_off_total_slices = 0;
constexpr size_t sb_off_total_content_bytes = 8;
constexpr size_t sb_off_archive_digest = 16;
constexpr size_t sb_off_reserved = 48;

void put_u16(uint8_t *bytes, size_t offset, uint16_t value) {
    bytes[offset] = static_cast<uint8_t>(value & 0xffU);
    bytes[offset + 1] = static_cast<uint8_t>((value >> 8) & 0xffU);
}

void put_u32(uint8_t *bytes, size_t offset, uint32_t value) {
    for (size_t i = 0; i < 4; ++i) {
        bytes[offset + i] = static_cast<uint8_t>((value >> (i * 8)) & 0xffU);
    }
}

void put_u64(uint8_t *bytes, size_t offset, uint64_t value) {
    for (size_t i = 0; i < 8; ++i) {
        bytes[offset + i] = static_cast<uint8_t>((value >> (i * 8)) & 0xffU);
    }
}

void put_i64(uint8_t *bytes, size_t offset, int64_t value) {
    put_u64(bytes, offset, static_cast<uint64_t>(value));
}

uint16_t get_u16(const uint8_t *bytes, size_t offset) {
    return static_cast<uint16_t>(bytes[offset]) |
           static_cast<uint16_t>(bytes[offset + 1]) << 8;
}

uint32_t get_u32(const uint8_t *bytes, size_t offset) {
    uint32_t value = 0;
    for (size_t i = 0; i < 4; ++i) {
        value |= static_cast<uint32_t>(bytes[offset + i]) << (i * 8);
    }
    return value;
}

uint64_t get_u64(const uint8_t *bytes, size_t offset) {
    uint64_t value = 0;
    for (size_t i = 0; i < 8; ++i) {
        value |= static_cast<uint64_t>(bytes[offset + i]) << (i * 8);
    }
    return value;
}

int64_t get_i64(const uint8_t *bytes, size_t offset) {
    return static_cast<int64_t>(get_u64(bytes, offset));
}

void validate_fixed_string(string_view value, size_t field_size,
                           string_view name) {
    if (value.size() >= field_size)
        throw std::runtime_error(
            std::format("{} longer than {} bytes", name, field_size - 1));
    if (value.find('\0') != string_view::npos)
        throw std::runtime_error(std::format("{} contains a NUL byte", name));
}

void put_fixed_string(HeaderBytes &bytes, size_t offset, size_t field_size,
                      string_view value) {
    std::memcpy(bytes.data() + offset, value.data(), value.size());
    std::memset(bytes.data() + offset + value.size(), 0,
                field_size - value.size());
}

string get_fixed_string(const uint8_t *bytes, size_t offset,
                        size_t field_size) {
    if (bytes[offset + field_size - 1] != 0) {
        throw std::runtime_error("fixed string field without trailing NUL");
    }

    const auto *begin = reinterpret_cast<const char *>(bytes + offset);
    const char *end = std::find(begin, begin + field_size, '\0');
    // The bytes after the terminator are covered by frame_hash and must not
    // be usable as free space.
    if (std::any_of(end, begin + field_size, [](char c) { return c != 0; }))
        throw std::runtime_error("fixed string field with bytes after NUL");
    return string(begin, end);
}

ChannelType get_channel_type(uint8_t value) {
    switch (value) {
    case static_cast<uint8_t>(ChannelType::CH_CONTENT):
        return ChannelType::CH_CONTENT;
    case static_cast<uint8_t>(ChannelType::CH_METADATA):
        return ChannelType::CH_METADATA;
    case static_cast<uint8_t>(ChannelType::ARCHIVE_END):
        return ChannelType::ARCHIVE_END;
    default:
        throw std::runtime_error("unsupported channel type");
    }
}

PayloadKind get_payload_kind(uint8_t value) {
    switch (value) {
    case static_cast<uint8_t>(PayloadKind::RAW):
        return PayloadKind::RAW;
    case static_cast<uint8_t>(PayloadKind::PAX):
        return PayloadKind::PAX;
    default:
        throw std::runtime_error("unsupported payload kind");
    }
}

void validate_reserved(const uint8_t *data) {
    for (size_t i = off_reserved; i < off_reserved + reserved_size; ++i) {
        if (data[i] != 0) {
            throw std::runtime_error("reserved header bytes must be zero");
        }
    }
}

bool has_nonzero_signature(const SignatureBytes &signature) {
    return std::ranges::any_of(signature,
                               [](uint8_t byte) { return byte != 0; });
}

void validate_serialized_signature(const FrameHeader &header) {
    if (!has_frame_flag_signed(header.flags) &&
        has_nonzero_signature(header.signature)) {
        throw std::runtime_error("unsigned frame cannot carry signature bytes");
    }
}

} // namespace

SidebandBytes encode_archive_end_sideband(const ArchiveEndSummary &summary) {
    SidebandBytes sideband{};
    put_u64(sideband.data(), sb_off_total_slices, summary.total_slices);
    put_u64(sideband.data(), sb_off_total_content_bytes,
            summary.total_content_bytes);
    std::copy(summary.archive_digest.begin(), summary.archive_digest.end(),
              sideband.begin() + sb_off_archive_digest);
    return sideband;
}

ArchiveEndSummary decode_archive_end_sideband(const SidebandBytes &sideband) {
    if (std::any_of(sideband.begin() + sb_off_reserved, sideband.end(),
                    [](uint8_t byte) { return byte != 0; })) {
        throw std::runtime_error(
            "reserved archive-end sideband bytes must be zero");
    }
    ArchiveEndSummary summary;
    summary.total_slices = get_u64(sideband.data(), sb_off_total_slices);
    summary.total_content_bytes =
        get_u64(sideband.data(), sb_off_total_content_bytes);
    std::copy_n(sideband.begin() + sb_off_archive_digest,
                summary.archive_digest.size(), summary.archive_digest.begin());
    return summary;
}

uint32_t decoded_block_size(const FrameHeader &header) {
    return static_cast<uint32_t>(header.volume_block_size_kib) * 1024U;
}

bool valid_block_size(uint32_t block_size) {
    return block_size >= min_block_size && block_size <= max_block_size &&
           block_size % 1024U == 0;
}

namespace {

// Stateless frame-local rules: anything decidable from one header alone.
void validate_header(const FrameHeader &header) {
    const uint32_t block_size = decoded_block_size(header);
    if (!valid_block_size(block_size)) {
        throw std::runtime_error("invalid volume block size");
    }
    if (header.frame_payload_size > block_size - fixed_header_size) {
        throw std::runtime_error(
            "frame payload size exceeds block payload capacity");
    }

    constexpr uint64_t allowed_flags = frame_flag_end | frame_flag_signed |
                                       frame_flag_sideband |
                                       frame_flag_clean_end;
    if ((header.flags & ~allowed_flags) != 0) {
        throw std::runtime_error("reserved frame flag bits set");
    }

    if (header.channel_type == ChannelType::ARCHIVE_END) {
        if (!has_frame_flag_end(header.flags) ||
            !has_frame_flag_sideband(header.flags) ||
            !has_frame_flag_clean_end(header.flags)) {
            throw std::runtime_error(
                "archive-end frame missing required flags");
        }
        if (header.slice_seq_num != 0) {
            throw std::runtime_error(
                "archive-end frame has non-zero slice_seq_num");
        }
        if (header.channel_frame_seq_num != 0) {
            throw std::runtime_error(
                "archive-end frame channel_frame_seq_num must be zero");
        }
        if (header.frame_payload_size != 0) {
            throw std::runtime_error("archive-end frame carries a payload");
        }
        (void)decode_archive_end_sideband(header.sideband_data);
    } else {
        if (has_frame_flag_clean_end(header.flags)) {
            throw std::runtime_error(
                "CLEAN_END is only valid on archive-end frames");
        }
        bool const has_sideband_data = std::ranges::any_of(
            header.sideband_data, [](uint8_t byte) { return byte != 0; });
        if (has_frame_flag_sideband(header.flags) || has_sideband_data) {
            throw std::runtime_error(
                "slice channel frames must not use sideband data");
        }
        if (!has_frame_flag_end(header.flags) &&
            header.frame_payload_size != block_size - fixed_header_size) {
            throw std::runtime_error(
                "non-END frame payload must fill the record");
        }
    }
}

} // namespace

HeaderBytes serialize_frame_header(const FrameHeader &header) {
    get_channel_type(static_cast<uint8_t>(header.channel_type));
    get_payload_kind(static_cast<uint8_t>(header.payload_kind));
    validate_fixed_string(header.archive_uuid, nt_uuid_size, "archive UUID");
    validate_fixed_string(header.archive_label, archive_label_size,
                          "archive label");
    validate_header(header);
    validate_serialized_signature(header);

    HeaderBytes bytes{};

    std::transform(magic.begin(), magic.end(), bytes.begin(),
                   [](char c) { return static_cast<uint8_t>(c); });
    bytes[off_header_version] = header_version;
    bytes[off_channel_type] = static_cast<uint8_t>(header.channel_type);
    put_u16(bytes.data(), off_volume_block_size_kib,
            header.volume_block_size_kib);
    put_fixed_string(bytes, off_archive_uuid, nt_uuid_size,
                     header.archive_uuid);
    put_fixed_string(bytes, off_archive_label, archive_label_size,
                     header.archive_label);
    put_i64(bytes.data(), off_created_utc, header.created_utc);
    bytes[off_payload_kind] = static_cast<uint8_t>(header.payload_kind);
    put_u64(bytes.data(), off_volume_seq_num, header.volume_seq_num);
    put_u64(bytes.data(), off_global_frame_seq_num,
            header.global_frame_seq_num);
    put_u64(bytes.data(), off_slice_seq_num, header.slice_seq_num);
    put_u64(bytes.data(), off_channel_frame_seq_num,
            header.channel_frame_seq_num);
    put_u32(bytes.data(), off_frame_payload_size, header.frame_payload_size);
    put_u64(bytes.data(), off_flags, header.flags);
    std::copy(header.sideband_data.begin(), header.sideband_data.end(),
              bytes.begin() + static_cast<std::ptrdiff_t>(off_sideband));
    std::copy(header.signature.begin(), header.signature.end(),
              bytes.begin() + static_cast<std::ptrdiff_t>(off_signature));
    std::copy(header.frame_hash.begin(), header.frame_hash.end(),
              bytes.begin() + static_cast<std::ptrdiff_t>(off_frame_hash));
    return bytes;
}

bool has_frame_magic(const void *data, std::size_t size) {
    return size >= off_magic + magic.size() &&
           std::memcmp(static_cast<const uint8_t *>(data) + off_magic,
                       magic.data(), magic.size()) == 0;
}

FrameHeader parse_fixed_header(const uint8_t *data, std::size_t size) {
    if (size < fixed_header_size) {
        throw std::runtime_error("short fixed header");
    }
    if (!has_frame_magic(data, size)) {
        throw std::runtime_error("bad magic");
    }
    if (data[off_header_version] != header_version) {
        throw std::runtime_error(std::format("unsupported header version {}",
                                             data[off_header_version]));
    }

    validate_reserved(data);

    FrameHeader header;
    header.channel_type = get_channel_type(data[off_channel_type]);
    header.volume_block_size_kib = get_u16(data, off_volume_block_size_kib);
    header.archive_uuid =
        get_fixed_string(data, off_archive_uuid, nt_uuid_size);
    header.archive_label =
        get_fixed_string(data, off_archive_label, archive_label_size);
    header.created_utc = get_i64(data, off_created_utc);
    header.payload_kind = get_payload_kind(data[off_payload_kind]);
    header.volume_seq_num = get_u64(data, off_volume_seq_num);
    header.global_frame_seq_num = get_u64(data, off_global_frame_seq_num);
    header.slice_seq_num = get_u64(data, off_slice_seq_num);
    header.channel_frame_seq_num = get_u64(data, off_channel_frame_seq_num);
    header.frame_payload_size = get_u32(data, off_frame_payload_size);
    header.flags = get_u64(data, off_flags);
    std::copy(data + off_sideband, data + off_sideband + sideband_size,
              header.sideband_data.begin());
    std::copy(data + off_signature, data + off_signature + signature_size,
              header.signature.begin());
    std::copy(data + off_frame_hash,
              data + off_frame_hash + header.frame_hash.size(),
              header.frame_hash.begin());

    validate_header(header);
    return header;
}

std::string channel_type_name(ChannelType type) {
    switch (type) {
    case ChannelType::CH_CONTENT:
        return "CH_CONTENT";
    case ChannelType::CH_METADATA:
        return "CH_METADATA";
    case ChannelType::ARCHIVE_END:
        return "ARCHIVE_END";
    }
    return "unknown";
}

std::string payload_kind_name(PayloadKind kind) {
    switch (kind) {
    case PayloadKind::RAW:
        return "raw";
    case PayloadKind::PAX:
        return "pax";
    }
    return "unknown";
}

std::string format_created_utc(int64_t created_utc) {
    if (created_utc == created_utc_unspecified) {
        return "unspecified";
    }
    return format_utc_iso8601(created_utc);
}

int64_t parse_created_utc_arg(std::string_view text) {
    if (text == "none") {
        return created_utc_unspecified;
    }
    if (auto const seconds = parse_utc_iso8601(text)) {
        return *seconds;
    }
    // The value of `created_utc_unspecified` is not a valid time.
    return parse_int64(text, "created-utc", created_utc_unspecified + 1,
                       std::numeric_limits<int64_t>::max());
}

namespace {

// The frame hash of a record as if its `volume_seq_num` were the given value.
Hash frame_hash_with_volume_seq(const uint8_t *data, std::size_t size,
                                uint64_t volume_seq_num) {
    if (size < fixed_header_size)
        throw std::runtime_error("record shorter than the fixed header");
    HeaderBytes canonical;
    std::copy_n(data, fixed_header_size, canonical.begin());
    put_u64(canonical.data(), off_volume_seq_num, volume_seq_num);
    std::fill(canonical.begin() + off_signature, canonical.end(), 0);

    Hash hash{};
    blake3_hasher hasher;
    blake3_hasher_init(&hasher);
    blake3_hasher_update(&hasher, canonical.data(), canonical.size());
    blake3_hasher_update(&hasher, data + fixed_header_size,
                         size - fixed_header_size);
    blake3_hasher_finalize(&hasher, hash.data(), hash.size());
    return hash;
}

} // namespace

Hash compute_logical_frame_hash(const uint8_t *data, std::size_t size) {
    return frame_hash_with_volume_seq(data, size, 0);
}

Hash compute_frame_hash(const uint8_t *data, std::size_t size) {
    return frame_hash_with_volume_seq(data, size,
                                      get_u64(data, off_volume_seq_num));
}

Hash advance_archive_digest(const Hash &chain, const Hash &logical_frame_hash) {
    Hash out{};
    blake3_hasher hasher;
    blake3_hasher_init(&hasher);
    blake3_hasher_update(&hasher, chain.data(), chain.size());
    blake3_hasher_update(&hasher, logical_frame_hash.data(),
                         logical_frame_hash.size());
    blake3_hasher_finalize(&hasher, out.data(), out.size());
    return out;
}

CheckedFrame check_frame(const uint8_t *data, std::size_t size) {
    CheckedFrame frame{parse_fixed_header(data, size)};
    frame.size_ok = size == decoded_block_size(frame.header);
    frame.hash_ok = frame.size_ok &&
                    compute_frame_hash(data, size) == frame.header.frame_hash;
    frame.padding_ok =
        frame.size_ok &&
        std::all_of(data + fixed_header_size + frame.header.frame_payload_size,
                    data + size, [](uint8_t byte) { return byte == 0; });
    return frame;
}

std::string make_uuid_v4() {
    std::array<uint8_t, 16> bytes{};
    std::random_device rd;
    for (uint8_t &byte : bytes) {
        byte = static_cast<uint8_t>(rd());
    }
    bytes[6] = static_cast<uint8_t>((bytes[6] & 0x0fU) | 0x40U);
    bytes[8] = static_cast<uint8_t>((bytes[8] & 0x3fU) | 0x80U);
    return std::format("{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-"
                       "{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                       bytes[0], bytes[1], bytes[2], bytes[3], bytes[4],
                       bytes[5], bytes[6], bytes[7], bytes[8], bytes[9],
                       bytes[10], bytes[11], bytes[12], bytes[13], bytes[14],
                       bytes[15]);
}

} // namespace neotape
