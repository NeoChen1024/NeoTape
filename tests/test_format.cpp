#include "neotape/format.hpp"

#include <blake3.h>
#include <catch2/catch_test_macros.hpp>

#include <algorithm>
#include <cstring>
#include <exception>
#include <limits>
#include <stdexcept>
#include <string>
#include <vector>

namespace {

using std::string;

uint16_t le16(const uint8_t *b, std::size_t off) {
    return static_cast<uint16_t>(b[off]) | static_cast<uint16_t>(b[off + 1])
                                               << 8;
}

uint32_t le32(const uint8_t *b, std::size_t off) {
    uint32_t value = 0;
    for (std::size_t i = 0; i < 4; ++i) {
        value |= static_cast<uint32_t>(b[off + i]) << (8 * i);
    }
    return value;
}

uint64_t le64(const uint8_t *b, std::size_t off) {
    uint64_t value = 0;
    for (std::size_t i = 0; i < 8; ++i) {
        value |= static_cast<uint64_t>(b[off + i]) << (8 * i);
    }
    return value;
}

int64_t lei64(const uint8_t *b, std::size_t off) {
    return static_cast<int64_t>(le64(b, off));
}

// Reference BLAKE3 digest, independent of the frame codec.
neotape::Hash blake3_of(const std::vector<uint8_t> &bytes) {
    neotape::Hash hash{};
    blake3_hasher hasher;
    blake3_hasher_init(&hasher);
    blake3_hasher_update(&hasher, bytes.data(), bytes.size());
    blake3_hasher_finalize(&hasher, hash.data(), hash.size());
    return hash;
}

neotape::FrameHeader make_content_header() {
    neotape::FrameHeader header;
    header.channel_type = neotape::ChannelType::CH_CONTENT;
    header.volume_block_size_kib = 4;
    header.archive_uuid = "00000000-0000-4000-8000-000000000123";
    header.archive_label = "unit-test";
    header.created_utc = 1796070600;
    header.payload_kind = neotape::PayloadKind::PAX;
    header.volume_seq_num = 7;
    header.global_frame_seq_num = 9;
    header.slice_seq_num = 2;
    header.channel_frame_seq_num = 0;
    header.frame_payload_size = 123;
    header.flags = neotape::frame_flag_end;
    header.frame_hash[0] = 0xcc;
    header.frame_hash[31] = 0xdd;
    return header;
}

neotape::FrameHeader make_archive_end_header() {
    neotape::FrameHeader header;
    header.channel_type = neotape::ChannelType::ARCHIVE_END;
    header.volume_block_size_kib = 4;
    header.archive_uuid = "00000000-0000-4000-8000-000000000123";
    header.archive_label = "unit-test";
    header.created_utc = 1796070600;
    header.payload_kind = neotape::PayloadKind::PAX;
    header.volume_seq_num = 1;
    header.global_frame_seq_num = 10;
    header.slice_seq_num = 0;
    header.channel_frame_seq_num = 0;
    header.frame_payload_size = 0;
    header.flags = neotape::frame_flag_end | neotape::frame_flag_sideband |
                   neotape::frame_flag_clean_end;
    neotape::ArchiveEndSummary summary;
    summary.total_slices = 3;
    summary.total_content_bytes = 987654;
    summary.archive_digest[0] = 0x11;
    summary.archive_digest[31] = 0xee;
    header.sideband_data = neotape::encode_archive_end_sideband(summary);
    return header;
}

TEST_CASE("format: channel type and payload kind values", "[unit][format]") {
    neotape::FrameHeader header = make_content_header();

    header.channel_type = neotape::ChannelType::CH_CONTENT;
    header.payload_kind = neotape::PayloadKind::RAW;
    neotape::HeaderBytes bytes = neotape::serialize_frame_header(header);
    REQUIRE(bytes[9] == 1);
    REQUIRE(bytes[122] == 1);
    auto parsed = neotape::parse_fixed_header(bytes.data(), bytes.size());
    REQUIRE(parsed.channel_type == neotape::ChannelType::CH_CONTENT);
    REQUIRE(parsed.payload_kind == neotape::PayloadKind::RAW);

    header.channel_type = neotape::ChannelType::CH_METADATA;
    header.payload_kind = neotape::PayloadKind::PAX;
    bytes = neotape::serialize_frame_header(header);
    REQUIRE(bytes[9] == 2);
    REQUIRE(bytes[122] == 2);
    parsed = neotape::parse_fixed_header(bytes.data(), bytes.size());
    REQUIRE(parsed.channel_type == neotape::ChannelType::CH_METADATA);
    REQUIRE(parsed.payload_kind == neotape::PayloadKind::PAX);

    // Value 3 belonged to the retired ch_fec channel and is reserved again.
    bytes[9] = 3;
    REQUIRE_THROWS_AS(neotape::parse_fixed_header(bytes.data(), bytes.size()),
                      std::exception);

    // Payload kind 0 and 3+ are reserved.
    bytes = neotape::serialize_frame_header(header);
    for (uint8_t const bad_kind : {uint8_t{0}, uint8_t{3}, uint8_t{255}}) {
        bytes[122] = bad_kind;
        REQUIRE_THROWS_AS(
            neotape::parse_fixed_header(bytes.data(), bytes.size()),
            std::exception);
    }

    header = make_archive_end_header();
    bytes = neotape::serialize_frame_header(header);
    REQUIRE(bytes[9] == 255);
    REQUIRE(
        neotape::parse_fixed_header(bytes.data(), bytes.size()).channel_type ==
        neotape::ChannelType::ARCHIVE_END);
}

TEST_CASE("format: frame magic separates a non-NeoTape prefix",
          "[unit][format]") {
    std::vector<uint8_t> frame(512);
    std::memcpy(frame.data(), "NeoTape\0", 8);
    REQUIRE(neotape::has_frame_magic(frame.data(), frame.size()));
    REQUIRE(neotape::has_frame_magic(frame.data(), 8));
    REQUIRE_FALSE(neotape::has_frame_magic(frame.data(), 7));

    std::vector<uint8_t> tar(512);
    std::memcpy(tar.data(), "recovery-note.txt", 17);
    std::memcpy(tar.data() + 257, "ustar", 5);
    REQUIRE_FALSE(neotape::has_frame_magic(tar.data(), tar.size()));

    frame[7] = 'X';
    REQUIRE_FALSE(neotape::has_frame_magic(frame.data(), frame.size()));
}

TEST_CASE("format: layout round trip and exact byte offsets",
          "[unit][format]") {
    neotape::FrameHeader const header = make_content_header();
    neotape::HeaderBytes bytes = neotape::serialize_frame_header(header);

    REQUIRE(bytes.size() == 512);
    REQUIRE(std::memcmp(bytes.data(), "NeoTape\0", 8) == 0);
    REQUIRE(bytes[8] == 1);
    REQUIRE(bytes[9] == 1);
    REQUIRE(le16(bytes.data(), 10) == 4);
    REQUIRE(lei64(bytes.data(), 114) == 1796070600);
    REQUIRE(bytes[122] == 2);
    REQUIRE(le64(bytes.data(), 123) == 7);
    REQUIRE(le64(bytes.data(), 131) == 9);
    REQUIRE(le64(bytes.data(), 139) == 2);
    REQUIRE(le64(bytes.data(), 147) == 0);
    REQUIRE(le32(bytes.data(), 155) == 123);
    REQUIRE(le64(bytes.data(), 159) == neotape::frame_flag_end);
    REQUIRE(bytes[167] == 0);
    REQUIRE(bytes[279] == 0);
    REQUIRE(bytes[280] == 0);
    REQUIRE(bytes[407] == 0);
    REQUIRE(bytes[408] == 0);
    REQUIRE(bytes[479] == 0);
    REQUIRE(bytes[480] == 0xcc);
    REQUIRE(bytes[511] == 0xdd);

    neotape::FrameHeader parsed =
        neotape::parse_fixed_header(bytes.data(), bytes.size());
    REQUIRE(parsed.channel_type == neotape::ChannelType::CH_CONTENT);
    REQUIRE(parsed.volume_block_size_kib == 4);
    REQUIRE(parsed.archive_uuid == header.archive_uuid);
    REQUIRE(parsed.archive_label == header.archive_label);
    REQUIRE(parsed.created_utc == 1796070600);
    REQUIRE(parsed.payload_kind == neotape::PayloadKind::PAX);
    REQUIRE(parsed.volume_seq_num == 7);
    REQUIRE(parsed.global_frame_seq_num == 9);
    REQUIRE(parsed.slice_seq_num == 2);
    REQUIRE(parsed.channel_frame_seq_num == 0);
    REQUIRE(parsed.frame_payload_size == 123);
    REQUIRE((parsed.signature[0] == 0 && parsed.signature[71] == 0));
    REQUIRE((parsed.frame_hash[0] == 0xcc && parsed.frame_hash[31] == 0xdd));
    REQUIRE(neotape::decoded_block_size(parsed) == 4096);

    // Unspecified created_utc is INT64_MIN (00 00 00 00 00 00 00 80 LE),
    // distinct from Unix epoch 0.
    neotape::FrameHeader undated = header;
    undated.created_utc = neotape::created_utc_unspecified;
    auto const undated_bytes = neotape::serialize_frame_header(undated);
    for (std::size_t i = 0; i < 7; ++i)
        REQUIRE(undated_bytes[114 + i] == 0x00);
    REQUIRE(undated_bytes[121] == 0x80);
    REQUIRE(neotape::parse_fixed_header(undated_bytes.data(),
                                        undated_bytes.size())
                .created_utc == neotape::created_utc_unspecified);
}

TEST_CASE("format: archive_end sideband layout and digest chain",
          "[unit][format]") {
    neotape::FrameHeader const end_header = make_archive_end_header();
    neotape::HeaderBytes const bytes =
        neotape::serialize_frame_header(end_header);

    REQUIRE(le64(bytes.data(), 159) ==
            (neotape::frame_flag_end | neotape::frame_flag_sideband |
             neotape::frame_flag_clean_end));
    REQUIRE(le64(bytes.data(), 280) == 3);
    REQUIRE(le64(bytes.data(), 288) == 987654);
    REQUIRE(bytes[296] == 0x11);
    REQUIRE(bytes[327] == 0xee);
    REQUIRE(std::all_of(bytes.begin() + 328, bytes.begin() + 408,
                        [](uint8_t b) { return b == 0; }));

    auto const parsed = neotape::parse_fixed_header(bytes.data(), bytes.size());
    auto const decoded =
        neotape::decode_archive_end_sideband(parsed.sideband_data);
    REQUIRE(decoded.total_slices == 3);
    REQUIRE(decoded.total_content_bytes == 987654);
    REQUIRE(decoded.archive_digest[0] == 0x11);
    REQUIRE(decoded.archive_digest[31] == 0xee);

    // Independent check of the 64-byte linear digest chain step.
    neotape::Hash chain{};
    neotape::Hash frame0{};
    frame0[0] = 0xaa;
    frame0[31] = 0x55;
    std::vector<uint8_t> concat(64, 0);
    std::copy(frame0.begin(), frame0.end(), concat.begin() + 32);
    neotape::Hash const expected_step1 = blake3_of(concat);
    REQUIRE(neotape::advance_archive_digest(chain, frame0) == expected_step1);
}

TEST_CASE("format: signed frame signature round trip", "[unit][format]") {
    neotape::FrameHeader header = make_content_header();
    header.flags |= neotape::frame_flag_signed;
    header.signature[0] = 0xaa;
    header.signature[71] = 0xbb;

    neotape::HeaderBytes bytes = neotape::serialize_frame_header(header);
    REQUIRE(bytes[408] == 0xaa);
    REQUIRE(bytes[479] == 0xbb);

    neotape::FrameHeader parsed =
        neotape::parse_fixed_header(bytes.data(), bytes.size());
    REQUIRE((parsed.signature[0] == 0xaa && parsed.signature[71] == 0xbb));
}

TEST_CASE("format: unsigned serializer rejects signature", "[unit][format]") {
    neotape::FrameHeader header = make_content_header();
    header.signature[0] = 0xaa;

    REQUIRE_THROWS_AS(neotape::serialize_frame_header(header), std::exception);
}

TEST_CASE("format: strings must fit their field and are never truncated",
          "[unit][format]") {
    neotape::FrameHeader header = make_content_header();
    header.archive_label = std::string(neotape::archive_label_size - 1, 'x');
    auto const bytes = neotape::serialize_frame_header(header);
    REQUIRE(
        neotape::parse_fixed_header(bytes.data(), bytes.size()).archive_label ==
        header.archive_label);

    header.archive_label.push_back('x');
    REQUIRE_THROWS_AS(neotape::serialize_frame_header(header),
                      std::runtime_error);
    header = make_content_header();
    header.archive_label = std::string("a\0b", 3);
    REQUIRE_THROWS_AS(neotape::serialize_frame_header(header),
                      std::runtime_error);
    header = make_content_header();
    header.archive_uuid = std::string(neotape::nt_uuid_size, '0');
    REQUIRE_THROWS_AS(neotape::serialize_frame_header(header),
                      std::runtime_error);
}

TEST_CASE("format: validation", "[unit][format]") {
    neotape::FrameHeader const header = make_content_header();
    neotape::HeaderBytes bytes = neotape::serialize_frame_header(header);

    // _reserved covers offsets 167..279.
    for (std::size_t const off : {std::size_t{167}, std::size_t{279}}) {
        auto reserved = bytes;
        reserved[off] = 1;
        REQUIRE_THROWS_AS(
            neotape::parse_fixed_header(reserved.data(), reserved.size()),
            std::exception);
    }

    // Bit 2 is SIDEBAND (prohibited on slice channels); bit 3 is retired
    // FEC_PROTECTED. Flags start at offset 159.
    for (uint8_t const flag : {uint8_t{0x04}, uint8_t{0x08}}) {
        auto reserved_flag = bytes;
        reserved_flag[159] = static_cast<uint8_t>(reserved_flag[159] | flag);
        REQUIRE_THROWS_AS(neotape::parse_fixed_header(reserved_flag.data(),
                                                      reserved_flag.size()),
                          std::exception);
    }

    auto after_nul = bytes;
    after_nul[60] = 1;
    REQUIRE_THROWS_AS(
        neotape::parse_fixed_header(after_nul.data(), after_nul.size()),
        std::exception);

    auto sideband = bytes;
    sideband[280] = 1;
    REQUIRE_THROWS_AS(
        neotape::parse_fixed_header(sideband.data(), sideband.size()),
        std::exception);

    auto content_clean_end =
        neotape::serialize_frame_header(make_content_header());
    content_clean_end[166] =
        static_cast<uint8_t>(content_clean_end[166] | 0x80u);
    REQUIRE_THROWS_AS(neotape::parse_fixed_header(content_clean_end.data(),
                                                  content_clean_end.size()),
                      std::exception);

    bytes = neotape::serialize_frame_header(make_archive_end_header());
    neotape::FrameHeader const parsed =
        neotape::parse_fixed_header(bytes.data(), bytes.size());
    REQUIRE(parsed.channel_type == neotape::ChannelType::ARCHIVE_END);

    // archive_end requires CLEAN_END (bit 63), END (bit 0), and SIDEBAND (bit 2).
    bytes[166] = static_cast<uint8_t>(bytes[166] & 0x7fu);
    REQUIRE_THROWS_AS(neotape::parse_fixed_header(bytes.data(), bytes.size()),
                      std::exception);

    bytes = neotape::serialize_frame_header(make_archive_end_header());
    bytes[159] = static_cast<uint8_t>(bytes[159] & ~0x01u);
    REQUIRE_THROWS_AS(neotape::parse_fixed_header(bytes.data(), bytes.size()),
                      std::exception);

    bytes = neotape::serialize_frame_header(make_archive_end_header());
    bytes[159] = static_cast<uint8_t>(bytes[159] & ~0x04u);
    REQUIRE_THROWS_AS(neotape::parse_fixed_header(bytes.data(), bytes.size()),
                      std::exception);

    // _sideband_reserved (frame offsets 328..407) must be zero on archive_end.
    bytes = neotape::serialize_frame_header(make_archive_end_header());
    bytes[328] = 1;
    REQUIRE_THROWS_AS(neotape::parse_fixed_header(bytes.data(), bytes.size()),
                      std::exception);

    bytes = neotape::serialize_frame_header(make_archive_end_header());
    bytes[139] = 1;
    REQUIRE_THROWS_AS(neotape::parse_fixed_header(bytes.data(), bytes.size()),
                      std::exception);

    bytes = neotape::serialize_frame_header(make_archive_end_header());
    bytes[147] = 1;
    REQUIRE_THROWS_AS(neotape::parse_fixed_header(bytes.data(), bytes.size()),
                      std::exception);

    bytes = neotape::serialize_frame_header(make_archive_end_header());
    bytes[155] = 1;
    REQUIRE_THROWS_AS(neotape::parse_fixed_header(bytes.data(), bytes.size()),
                      std::exception);
}

TEST_CASE("format: frame hash canonicalization", "[unit][format]") {
    neotape::FrameHeader const header = make_content_header();
    neotape::HeaderBytes header_bytes = neotape::serialize_frame_header(header);

    std::vector<uint8_t> record(4096, 0);
    std::copy(header_bytes.begin(), header_bytes.end(), record.begin());
    record[512] = 0x42;
    record[513] = 0x43;

    neotape::Hash const hash =
        neotape::compute_frame_hash(record.data(), record.size());

    std::vector<uint8_t> canonical = record;
    std::fill(canonical.begin() + 408, canonical.begin() + 480, 0);
    std::fill(canonical.begin() + 480, canonical.begin() + 512, 0);
    REQUIRE(hash == blake3_of(canonical));

    std::vector<uint8_t> changed_sig_and_hash = record;
    changed_sig_and_hash[408] ^= 0xff;
    changed_sig_and_hash[480] ^= 0xff;
    REQUIRE(hash == neotape::compute_frame_hash(changed_sig_and_hash.data(),
                                                changed_sig_and_hash.size()));

    std::vector<uint8_t> changed_payload = record;
    changed_payload[512] ^= 0xff;
    REQUIRE(hash != neotape::compute_frame_hash(changed_payload.data(),
                                                changed_payload.size()));
}

} // namespace

TEST_CASE("format: record check reports size and hash independently",
          "[unit][format]") {
    neotape::FrameHeader header = make_content_header();
    std::vector<uint8_t> record(4096, 0);
    auto bytes = neotape::serialize_frame_header(header);
    std::copy(bytes.begin(), bytes.end(), record.begin());
    header.frame_hash =
        neotape::compute_frame_hash(record.data(), record.size());
    bytes = neotape::serialize_frame_header(header);
    std::copy(bytes.begin(), bytes.end(), record.begin());

    auto frame = neotape::check_frame(record.data(), record.size());
    REQUIRE(frame.size_ok);
    REQUIRE(frame.hash_ok);
    REQUIRE(frame.padding_ok);

    std::vector<uint8_t> padded = record;
    padded[512 + header.frame_payload_size] = 1;
    header.frame_hash =
        neotape::compute_frame_hash(padded.data(), padded.size());
    bytes = neotape::serialize_frame_header(header);
    std::copy(bytes.begin(), bytes.end(), padded.begin());
    frame = neotape::check_frame(padded.data(), padded.size());
    REQUIRE(frame.hash_ok);
    REQUIRE_FALSE(frame.padding_ok);

    std::vector<uint8_t> longer = record;
    longer.push_back(0);
    frame = neotape::check_frame(longer.data(), longer.size());
    REQUIRE_FALSE(frame.size_ok);
    REQUIRE_FALSE(frame.hash_ok);

    std::vector<uint8_t> damaged = record;
    damaged[600] ^= 1;
    frame = neotape::check_frame(damaged.data(), damaged.size());
    REQUIRE(frame.size_ok);
    REQUIRE_FALSE(frame.hash_ok);
}

TEST_CASE("format: replay identity ignores only the volume ordinal",
          "[unit][format]") {
    neotape::FrameHeader const header = make_content_header();
    std::vector<uint8_t> record(4096, 0);
    auto const bytes = neotape::serialize_frame_header(header);
    std::copy(bytes.begin(), bytes.end(), record.begin());
    record[512] = 0x5a;

    // Independent canonical image: volume_seq_num (offset 123) rewritten to
    // 0, signature and frame_hash (offsets 408..511) zeroed.
    std::vector<uint8_t> canonical = record;
    std::fill(canonical.begin() + 123, canonical.begin() + 131, 0);
    std::fill(canonical.begin() + 408, canonical.begin() + 512, 0);
    REQUIRE(neotape::compute_logical_frame_hash(record.data(), record.size()) ==
            blake3_of(canonical));
}

TEST_CASE("format: created_utc text forms", "[unit][format]") {
    // 0x8000000000000000 is the on-media value for an unspecified time.
    int64_t const unspecified = std::numeric_limits<int64_t>::min();
    REQUIRE(neotape::created_utc_unspecified == unspecified);
    REQUIRE(neotape::format_created_utc(unspecified) == "unspecified");
    REQUIRE(neotape::format_created_utc(0) == "1970-01-01T00:00:00Z");

    REQUIRE(neotape::parse_created_utc_arg("none") == unspecified);
    REQUIRE(neotape::parse_created_utc_arg("0") == 0);
    REQUIRE(neotape::parse_created_utc_arg("-86400") == -86400);
    REQUIRE(neotape::parse_created_utc_arg("2026-11-30T20:30:00Z") ==
            1796070600);

    // The numeric form of the unspecified value is not a time.
    REQUIRE_THROWS(neotape::parse_created_utc_arg("-9223372036854775808"));
    for (const char *bad : {"2025-02-29T00:00:00Z", "2026-11-30 20:30:00Z",
                            "tomorrow"}) {
        CAPTURE(bad);
        REQUIRE_THROWS(neotape::parse_created_utc_arg(bad));
    }
}
