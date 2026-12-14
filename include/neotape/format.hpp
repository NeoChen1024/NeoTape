#pragma once

#include <array>
#include <cstddef>
#include <cstdint>
#include <limits>
#include <string>

namespace neotape {

inline constexpr std::size_t fixed_header_size = 512;
inline constexpr std::array<char, 8> magic = {'N', 'e', 'o', 'T',
                                              'a', 'p', 'e', '\0'};
inline constexpr uint8_t header_version = 1;
inline constexpr uint32_t min_block_size = 4096;
inline constexpr uint32_t max_block_size = 8 * 1024 * 1024;
inline constexpr std::size_t nt_uuid_size = 37;
inline constexpr std::size_t archive_label_size = 65;
inline constexpr std::size_t signature_size = 72;
inline constexpr std::size_t sideband_size = 128;
inline constexpr int64_t created_utc_unspecified =
    std::numeric_limits<int64_t>::min();
inline constexpr std::size_t max_replay_window = 1024;

using HeaderBytes = std::array<uint8_t, fixed_header_size>;
using Hash = std::array<uint8_t, 32>;
using SignatureBytes = std::array<uint8_t, signature_size>;
using SidebandBytes = std::array<uint8_t, sideband_size>;

enum class ChannelType : uint8_t {
    CH_CONTENT = 1,
    CH_METADATA = 2,
    ARCHIVE_END = 255,
};

enum class PayloadKind : uint8_t {
    RAW = 1,
    PAX = 2,
};

inline constexpr uint64_t frame_flag_end = 1ULL << 0;
inline constexpr uint64_t frame_flag_signed = 1ULL << 1;
inline constexpr uint64_t frame_flag_sideband = 1ULL << 2;
inline constexpr uint64_t frame_flag_clean_end = 1ULL << 63;

constexpr bool has_frame_flag_end(uint64_t flags) {
    return (flags & frame_flag_end) != 0;
}
constexpr bool has_frame_flag_signed(uint64_t flags) {
    return (flags & frame_flag_signed) != 0;
}
constexpr bool has_frame_flag_sideband(uint64_t flags) {
    return (flags & frame_flag_sideband) != 0;
}
constexpr bool has_frame_flag_clean_end(uint64_t flags) {
    return (flags & frame_flag_clean_end) != 0;
}

struct ArchiveEndSummary {
    uint64_t total_slices = 0;
    uint64_t total_content_bytes = 0;
    Hash archive_digest{};
};

struct FrameHeader {
    ChannelType channel_type{ChannelType::CH_CONTENT};
    uint16_t volume_block_size_kib{0};
    std::string archive_uuid;
    std::string archive_label;
    int64_t created_utc{created_utc_unspecified};
    PayloadKind payload_kind{PayloadKind::RAW};
    uint64_t volume_seq_num{0};
    uint64_t global_frame_seq_num{0};
    uint64_t slice_seq_num{0};
    uint64_t channel_frame_seq_num{0};
    uint32_t frame_payload_size{0};
    uint64_t flags{0};
    SidebandBytes sideband_data{};
    SignatureBytes signature{};
    Hash frame_hash{};
};

// Both directions enforce every frame-local header rule and throw
// std::runtime_error on violation. Strings must fit their field with a
// terminating NUL; they are never truncated.
HeaderBytes serialize_frame_header(const FrameHeader &header);
FrameHeader parse_fixed_header(const uint8_t *data, std::size_t size);
SidebandBytes encode_archive_end_sideband(const ArchiveEndSummary &summary);
ArchiveEndSummary decode_archive_end_sideband(const SidebandBytes &sideband);
// Whether a record begins with the NeoTape magic. Records before the first
// such record on a medium are a non-NeoTape prefix, such as a BOT recovery
// bundle, which readers skip instead of treating as damaged frames.
bool has_frame_magic(const void *data, std::size_t size);

std::string channel_type_name(ChannelType type);
std::string payload_kind_name(PayloadKind kind);
// `created_utc` for display: UTC ISO-8601, or "unspecified".
std::string format_created_utc(int64_t created_utc);
// `created_utc` from a command-line value: "none", UTC ISO-8601
// (`YYYY-MM-DDTHH:MM:SSZ`) or epoch seconds.
int64_t parse_created_utc_arg(std::string_view text);
// BLAKE3 over the canonical image of a complete record.
Hash compute_frame_hash(const uint8_t *data, std::size_t size);
// Volume-independent logical frame hash (`volume_seq_num` zeroed in addition
// to `signature` and `frame_hash`), used for replay equivalence and
// `archive_digest`.
Hash compute_logical_frame_hash(const uint8_t *data, std::size_t size);
// `BLAKE3(chain || logical_frame_hash)` step of the archive digest chain.
Hash advance_archive_digest(const Hash &chain, const Hash &logical_frame_hash);
uint32_t decoded_block_size(const FrameHeader &header);
bool valid_block_size(uint32_t block_size);

// Record-level integrity, computed once per received record. Throws only when
// the fixed header itself is invalid; the signature policy is applied
// separately by validate_frame_signature().
struct CheckedFrame {
    FrameHeader header;
    bool size_ok = false; // record length equals the decoded block size
    bool hash_ok = false; // implies size_ok
    bool padding_ok =
        false; // bytes after the payload are zero; implies size_ok
};
CheckedFrame check_frame(const uint8_t *data, std::size_t size);
std::string make_uuid_v4();

} // namespace neotape
