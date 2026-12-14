#include "neotape/format.hpp"
#include "neotape/frame_builder.hpp"
#include "neotape/validate.hpp"

#include <catch2/catch_test_macros.hpp>
#include <catch2/matchers/catch_matchers_string.hpp>

#include <algorithm>
#include <initializer_list>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <vector>

namespace {

using neotape::ArchiveEndSummary;
using neotape::ChannelType;
using neotape::FrameHeader;
using neotape::FrameValidator;
using neotape::PayloadKind;
using neotape::RestoreFrameValidation;
using neotape::RestoreFrameValidationStatus;
using std::string;
using std::string_view;
using std::vector;

constexpr int64_t test_created_utc = 1796070600;

FrameHeader make_header(ChannelType type, uint64_t global_seq_num,
                        uint64_t slice_seq_num, uint64_t channel_frame_seq_num,
                        uint32_t payload_size, uint64_t flags) {
    FrameHeader header;
    header.channel_type = type;
    header.volume_block_size_kib = 4;
    header.archive_uuid = "00000000-0000-4000-8000-000000000123";
    header.archive_label = "validate-test";
    header.created_utc = test_created_utc;
    header.payload_kind = PayloadKind::PAX;
    header.volume_seq_num = 1;
    header.global_frame_seq_num = global_seq_num;
    header.slice_seq_num = slice_seq_num;
    header.channel_frame_seq_num = channel_frame_seq_num;
    header.frame_payload_size = payload_size;
    header.flags = flags;
    return header;
}

FrameHeader make_content_header(uint64_t global_seq_num, uint64_t slice_seq_num,
                                uint64_t channel_frame_seq_num,
                                uint32_t payload_size, uint64_t flags) {
    return make_header(ChannelType::CH_CONTENT, global_seq_num, slice_seq_num,
                       channel_frame_seq_num, payload_size, flags);
}

FrameHeader make_metadata_header(uint64_t global_seq_num,
                                 uint64_t slice_seq_num,
                                 uint64_t channel_frame_seq_num,
                                 uint32_t payload_size, uint64_t flags) {
    return make_header(ChannelType::CH_METADATA, global_seq_num, slice_seq_num,
                       channel_frame_seq_num, payload_size, flags);
}

FrameHeader make_archive_end_header(uint64_t global_seq_num,
                                    const ArchiveEndSummary &summary = {}) {
    FrameHeader header = make_header(
        ChannelType::ARCHIVE_END, global_seq_num, 0, 0, 0,
        neotape::frame_flag_end | neotape::frame_flag_sideband |
            neotape::frame_flag_clean_end);
    header.sideband_data = neotape::encode_archive_end_sideband(summary);
    return header;
}

vector<std::byte> build_record(FrameHeader header,
                               const vector<std::byte> &payload = {}) {
    REQUIRE(payload.size() == header.frame_payload_size);
    vector<std::byte> record(neotape::decoded_block_size(header), std::byte{0});
    std::ranges::copy(payload, record.begin() + neotape::fixed_header_size);
    neotape::finalize_record(header, record);
    return record;
}

const uint8_t *bytes(const vector<std::byte> &record) {
    return reinterpret_cast<const uint8_t *>(record.data());
}

neotape::CheckedFrame check(const vector<std::byte> &record) {
    return neotape::check_frame(bytes(record), record.size());
}

ArchiveEndSummary
summarize_records(std::span<const vector<std::byte>> logical_records) {
    ArchiveEndSummary summary;
    for (const auto &rec : logical_records) {
        FrameHeader const hdr = check(rec).header;
        summary.total_slices =
            std::max(summary.total_slices, hdr.slice_seq_num + 1);
        if (hdr.channel_type == ChannelType::CH_CONTENT)
            summary.total_content_bytes += hdr.frame_payload_size;
        summary.archive_digest = neotape::advance_archive_digest(
            summary.archive_digest,
            neotape::compute_logical_frame_hash(bytes(rec), rec.size()));
    }
    return summary;
}

vector<std::byte>
build_archive_end_for(uint64_t global_seq_num,
                      std::span<const vector<std::byte>> logical_records) {
    return build_record(make_archive_end_header(
        global_seq_num, summarize_records(logical_records)));
}

std::optional<string> feed(FrameValidator &validator,
                           const vector<std::byte> &record) {
    return validator.validate(check(record), bytes(record));
}

RestoreFrameValidation restore(FrameValidator &validator,
                               const vector<std::byte> &record) {
    return validator.validate_restore_frame(check(record), bytes(record));
}

RestoreFrameValidation salvage(FrameValidator &validator,
                               const vector<std::byte> &record) {
    return validator.validate_salvage_frame(check(record), bytes(record));
}

TEST_CASE("validate: restore mode metadata hash warning",
          "[unit][validation]") {
    FrameValidator validator;

    vector<std::byte> const metadata_payload = {std::byte{'m'}, std::byte{'e'},
                                                std::byte{'t'}, std::byte{'a'}};
    auto clean_metadata_record =
        build_record(make_metadata_header(0, 0, 0, metadata_payload.size(),
                                          neotape::frame_flag_end),
                     metadata_payload);
    vector<std::byte> const content_payload = {std::byte{'o'}, std::byte{'k'}};
    auto content_record =
        build_record(make_content_header(1, 0, 0, content_payload.size(),
                                         neotape::frame_flag_end),
                     content_payload);
    vector<vector<std::byte>> const original_stream = {clean_metadata_record,
                                                       content_record};
    auto archive_end_record = build_archive_end_for(2, original_stream);

    auto metadata_record = clean_metadata_record;
    metadata_record[neotape::fixed_header_size] ^= std::byte{0x01};

    RestoreFrameValidation const metadata_result =
        restore(validator, metadata_record);
    REQUIRE(metadata_result.status == RestoreFrameValidationStatus::warning);
    REQUIRE_THAT(metadata_result.message, Catch::Matchers::ContainsSubstring(
                                              "metadata frame hash mismatch"));
    REQUIRE(validator.expected_global_frame_seq == 1);

    RestoreFrameValidation const content_result =
        restore(validator, content_record);
    REQUIRE(content_result.status == RestoreFrameValidationStatus::ok);

    // archive_digest reflects the undamaged metadata, so restore mode warns
    // while still checking total_slices and total_content_bytes.
    RestoreFrameValidation const archive_end_result =
        restore(validator, archive_end_record);
    REQUIRE(archive_end_result.status == RestoreFrameValidationStatus::warning);
    REQUIRE(validator.saw_archive_end);
}

TEST_CASE("validate: archive_end summary mismatches are rejected",
          "[unit][validation]") {
    vector<std::byte> const payload = {std::byte{'a'}, std::byte{'b'}};
    auto content = build_record(
        make_content_header(0, 0, 0, payload.size(), neotape::frame_flag_end),
        payload);
    vector<vector<std::byte>> const stream = {content};
    ArchiveEndSummary const valid_summary = summarize_records(stream);

    SECTION("wrong total_slices") {
        FrameValidator validator;
        REQUIRE_FALSE(feed(validator, content));
        ArchiveEndSummary bad = valid_summary;
        bad.total_slices = 2;
        auto end = build_record(make_archive_end_header(1, bad));
        auto const err = feed(validator, end);
        REQUIRE(err.has_value());
        REQUIRE_THAT(*err, Catch::Matchers::ContainsSubstring("total_slices"));
    }
    SECTION("wrong total_content_bytes") {
        FrameValidator validator;
        REQUIRE_FALSE(feed(validator, content));
        ArchiveEndSummary bad = valid_summary;
        bad.total_content_bytes = 999;
        auto end = build_record(make_archive_end_header(1, bad));
        auto const err = feed(validator, end);
        REQUIRE(err.has_value());
        REQUIRE_THAT(*err,
                     Catch::Matchers::ContainsSubstring("total_content_bytes"));
    }
    SECTION("wrong archive_digest is fatal in both full and restore modes") {
        ArchiveEndSummary bad = valid_summary;
        bad.archive_digest[0] ^= 0xff;
        auto end = build_record(make_archive_end_header(1, bad));

        FrameValidator full;
        REQUIRE_FALSE(feed(full, content));
        auto const err = feed(full, end);
        REQUIRE(err.has_value());
        REQUIRE_THAT(*err,
                     Catch::Matchers::ContainsSubstring("archive_digest"));

        FrameValidator restoring;
        REQUIRE(restore(restoring, content).status ==
                RestoreFrameValidationStatus::ok);
        REQUIRE(restore(restoring, end).status ==
                RestoreFrameValidationStatus::fatal);
    }
}

TEST_CASE("validate: created_utc and payload_kind must stay constant",
          "[unit][validation]") {
    auto first =
        build_record(make_content_header(0, 0, 0, 0, neotape::frame_flag_end));

    SECTION("created_utc change is rejected") {
        FrameValidator validator;
        REQUIRE_FALSE(feed(validator, first));
        FrameHeader second_hdr =
            make_content_header(1, 1, 0, 0, neotape::frame_flag_end);
        second_hdr.created_utc = test_created_utc + 1;
        auto const err = feed(validator, build_record(second_hdr));
        REQUIRE(err.has_value());
        REQUIRE_THAT(*err,
                     Catch::Matchers::ContainsSubstring("created_utc mismatch"));
    }
    SECTION("payload_kind change is rejected") {
        FrameValidator validator;
        REQUIRE_FALSE(feed(validator, first));
        FrameHeader second_hdr =
            make_content_header(1, 1, 0, 0, neotape::frame_flag_end);
        second_hdr.payload_kind = PayloadKind::RAW;
        auto const err = feed(validator, build_record(second_hdr));
        REQUIRE(err.has_value());
        REQUIRE_THAT(*err, Catch::Matchers::ContainsSubstring(
                               "payload_kind mismatch"));
    }
}

TEST_CASE("validate: restore mode metadata structural failure is fatal",
          "[unit][validation]") {
    FrameValidator validator;

    vector<std::byte> const metadata_payload = {std::byte{'m'}};
    auto first_record =
        build_record(make_metadata_header(0, 0, 0, metadata_payload.size(),
                                          neotape::frame_flag_end),
                     metadata_payload);
    auto first_result = restore(validator, first_record);
    REQUIRE(first_result.status == RestoreFrameValidationStatus::ok);

    FrameHeader second_header = make_metadata_header(
        1, 1, 0, metadata_payload.size(), neotape::frame_flag_end);
    second_header.archive_uuid = "00000000-0000-4000-8000-000000000999";
    auto second_record = build_record(second_header, metadata_payload);
    RestoreFrameValidation const second_result =
        restore(validator, second_record);
    REQUIRE(second_result.status == RestoreFrameValidationStatus::fatal);
    REQUIRE_THAT(second_result.message,
                 Catch::Matchers::ContainsSubstring("archive_uuid mismatch"));
}

TEST_CASE(
    "validate: validator rejects first frame with nonzero channel frame seq",
    "[unit][validation]") {
    FrameValidator validator;

    vector<std::byte> const payload = {std::byte{'x'}};
    auto record = build_record(
        make_content_header(0, 0, 1, payload.size(), neotape::frame_flag_end),
        payload);
    auto const error = feed(validator, record);
    REQUIRE(error.has_value());
    REQUIRE_THAT(*error, Catch::Matchers::ContainsSubstring(
                             "channel_frame_seq_num 1 != expected 0"));
}

TEST_CASE(
    "validate: validator rejects new slice without channel frame seq reset",
    "[unit][validation]") {
    FrameValidator validator;

    vector<std::byte> const payload = {std::byte{'a'}};
    auto first_record = build_record(
        make_content_header(0, 0, 0, payload.size(), neotape::frame_flag_end),
        payload);
    REQUIRE(!feed(validator, first_record).has_value());

    auto second_record = build_record(
        make_content_header(1, 1, 1, payload.size(), neotape::frame_flag_end),
        payload);
    auto const error = feed(validator, second_record);
    REQUIRE(error.has_value());
    REQUIRE_THAT(*error, Catch::Matchers::ContainsSubstring(
                             "channel_frame_seq_num 1 != expected 0"));
}

TEST_CASE("validate: validator rejects archive end without preceding end",
          "[unit][validation]") {
    FrameValidator validator;

    vector<std::byte> const payload(4096 - neotape::fixed_header_size,
                                    std::byte{'b'});
    auto content_record =
        build_record(make_content_header(0, 0, 0, payload.size(), 0), payload);
    REQUIRE(!feed(validator, content_record).has_value());

    auto archive_end_record = build_record(make_archive_end_header(1));
    auto const error = feed(validator, archive_end_record);
    REQUIRE(error.has_value());
    REQUIRE_THAT(*error,
                 Catch::Matchers::ContainsSubstring(
                     "archive_end before all slice channels reached END"));
}

TEST_CASE("validate: validator rejects multiple groups in same slice",
          "[unit][validation]") {
    FrameValidator validator;

    vector<std::byte> const payload = {std::byte{'c'}};
    auto first_record = build_record(
        make_content_header(0, 0, 0, payload.size(), neotape::frame_flag_end),
        payload);
    REQUIRE(!feed(validator, first_record).has_value());

    auto second_record = build_record(
        make_content_header(1, 0, 0, payload.size(), neotape::frame_flag_end),
        payload);
    auto const error = feed(validator, second_record);
    REQUIRE(error.has_value());
    REQUIRE_THAT(*error, Catch::Matchers::ContainsSubstring(
                             "CH_CONTENT frame after channel END"));
}

TEST_CASE("validate: validator seed accepts volume local start and rejects gap",
          "[unit][validation]") {
    FrameValidator validator;

    uint32_t const payload_capacity = 4096 - neotape::fixed_header_size;
    vector<std::byte> const full_payload(payload_capacity, std::byte{'s'});
    auto first_record = build_record(
        make_content_header(42, 3, 7, payload_capacity, 0), full_payload);
    FrameHeader const first_header = check(first_record).header;
    validator.seed_for_stream_start(first_header);
    REQUIRE(!feed(validator, first_record).has_value());

    vector<std::byte> const final_payload = {std::byte{'x'}};
    auto gap_record =
        build_record(make_content_header(44, 3, 8, final_payload.size(),
                                         neotape::frame_flag_end),
                     final_payload);
    auto const error = feed(validator, gap_record);
    REQUIRE(error.has_value());
    REQUIRE_THAT(*error, Catch::Matchers::ContainsSubstring(
                             "global_frame_seq_num 44 != expected 43"));
}

TEST_CASE("validate: non-zero payload padding is rejected in both modes",
          "[unit][validation]") {
    vector<std::byte> const payload = {std::byte{'p'}, std::byte{'a'},
                                       std::byte{'d'}};
    FrameHeader const header =
        make_content_header(0, 0, 0, payload.size(), neotape::frame_flag_end);
    vector<std::byte> record(neotape::decoded_block_size(header), std::byte{0});
    std::ranges::copy(payload, record.begin() + neotape::fixed_header_size);
    record.back() = std::byte{0x5a};
    FrameHeader finalized = header;
    neotape::finalize_record(finalized, record);
    REQUIRE(neotape::check_frame(
                reinterpret_cast<const uint8_t *>(record.data()), record.size())
                .hash_ok);

    FrameValidator restoring;
    RestoreFrameValidation result = restore(restoring, record);
    REQUIRE(result.status == RestoreFrameValidationStatus::fatal);
    REQUIRE_THAT(result.message, Catch::Matchers::ContainsSubstring("padding"));

    FrameValidator salvaging;
    result = salvage(salvaging, record);
    REQUIRE(result.status == RestoreFrameValidationStatus::fatal);
    REQUIRE_THAT(result.message, Catch::Matchers::ContainsSubstring("padding"));
}

TEST_CASE("validate: salvage relaxes consistency but keeps integrity",
          "[unit][validation]") {
    FrameValidator validator;
    vector<std::byte> payload = {std::byte{'s'}, std::byte{'a'},
                                 std::byte{'v'}};
    FrameHeader header = make_content_header(99, 42, 17, payload.size(),
                                             neotape::frame_flag_end);
    header.archive_uuid = "00000000-0000-4000-8000-999999999999";
    auto record = build_record(header, payload);

    RestoreFrameValidation result = salvage(validator, record);
    REQUIRE(result.status == RestoreFrameValidationStatus::ok);

    record[neotape::fixed_header_size] ^= std::byte{1};
    result = salvage(validator, record);
    REQUIRE(result.status == RestoreFrameValidationStatus::fatal);
    REQUIRE_THAT(result.message,
                 Catch::Matchers::ContainsSubstring("frame hash mismatch"));
}

} // namespace

TEST_CASE("validate: replayed end marker does not reopen archive",
          "[unit][validation][replay]") {
    FrameValidator validator;
    auto content =
        build_record(make_content_header(0, 0, 0, 0, neotape::frame_flag_end));
    vector<vector<std::byte>> const stream = {content};
    auto ending = build_archive_end_for(1, stream);
    for (auto const &record : {content, ending, content, ending}) {
        REQUIRE_FALSE(feed(validator, record));
    }
    REQUIRE(validator.last_was_replay);
    REQUIRE(validator.expected_global_frame_seq == 2);
    REQUIRE(validator.saw_archive_end);
    auto appended =
        build_record(make_content_header(2, 1, 0, 0, neotape::frame_flag_end));
    REQUIRE(feed(validator, appended).has_value());
}

TEST_CASE("validate: replay window enforces 1024-frame bound",
          "[unit][validation][replay]") {
    FrameValidator validator;
    uint32_t const full = 4096 - neotape::fixed_header_size;
    vector<std::byte> const payload(full, std::byte{0x33});
    vector<vector<std::byte>> frames;
    frames.reserve(neotape::max_replay_window + 1);
    for (std::size_t i = 0; i <= neotape::max_replay_window; ++i) {
        frames.push_back(build_record(make_content_header(i, 0, i, full, 0),
                                      payload));
    }
    for (std::size_t i = 0; i < neotape::max_replay_window; ++i) {
        REQUIRE_FALSE(feed(validator, frames[i]));
    }
    // Exactly 1024 frames back is still retained.
    validator.begin_connection();
    REQUIRE_FALSE(feed(validator, frames[0]));
    REQUIRE(validator.last_was_replay);
    validator.begin_connection();

    // Advancing one more logical frame evicts frame 0 from the 1024-entry window.
    REQUIRE_FALSE(feed(validator, frames[neotape::max_replay_window]));
    validator.begin_connection();
    auto const evicted = feed(validator, frames[0]);
    REQUIRE(evicted.has_value());
    REQUIRE_THAT(*evicted, Catch::Matchers::ContainsSubstring(
                               "prior comparison state unavailable"));
}

TEST_CASE("validate: block size cannot change on a new volume",
          "[unit][validation]") {
    FrameValidator validator;
    auto first =
        build_record(make_content_header(0, 0, 0, 0, neotape::frame_flag_end));
    REQUIRE_FALSE(feed(validator, first));
    auto next_header = make_content_header(1, 1, 0, 0, neotape::frame_flag_end);
    next_header.volume_seq_num = 2;
    next_header.volume_block_size_kib = 8;
    auto next = build_record(next_header);
    REQUIRE(feed(validator, next).has_value());
}

TEST_CASE("validate: volume can begin at every content position",
          "[unit][validation]") {
    constexpr uint32_t block_size = 4096, capacity = block_size - 512;
    auto identity = make_content_header(0, 0, 0, 0, 0);
    neotape::FrameBuilder builder(block_size, identity.archive_uuid, "seed",
                                  test_created_utc, PayloadKind::PAX);
    std::vector<std::byte> source(capacity * 70 + 123, std::byte{0x5a});
    auto records = builder.feed(source);
    auto tail = builder.flush();
    for (auto &frame : tail)
        records.push_back(std::move(frame));
    for (auto &frame : records) {
        auto header = check(frame.record).header;
        neotape::finalize_record(header, frame.record);
    }
    auto ending = neotape::build_archive_end_record(
        block_size, 1, identity.archive_uuid, "seed", test_created_utc,
        PayloadKind::PAX, builder.next_global_seq_num(), builder.end_summary());
    for (size_t begin = 0; begin < records.size(); ++begin) {
        CAPTURE(begin);
        FrameValidator validator;
        validator.seed_for_stream_start(check(records[begin].record).header);
        for (size_t index = begin; index < records.size(); ++index) {
            CAPTURE(index);
            auto const &record = records[index].record;
            auto error = feed(validator, record);
            CAPTURE(error);
            REQUIRE_FALSE(error);
        }
        REQUIRE_FALSE(feed(validator, ending));
    }
}

TEST_CASE("frame builder builds the archive_end of its own frames",
          "[unit][validation]") {
    constexpr uint32_t block_size = 4096, capacity = block_size - 512;
    auto identity = make_content_header(0, 0, 0, 0, 0);
    neotape::FrameBuilder builder(block_size, identity.archive_uuid, "seed",
                                  test_created_utc, PayloadKind::PAX);
    std::vector<std::byte> source(capacity * 2 + 123, std::byte{0x5a});
    auto records = builder.feed(source);
    // The last 123 bytes wait for flush(). An archive_end at this point
    // would leave them out of the archive.
    REQUIRE_THROWS_AS(builder.build_archive_end(), std::logic_error);
    for (auto &frame : builder.flush())
        records.push_back(std::move(frame));
    REQUIRE(records.size() == 3);

    auto ending = builder.build_archive_end();
    REQUIRE(ending.global_seq_num == 3);

    // The volume server gives each record its volume number. A reader then
    // accepts the frames and the archive_end as one archive.
    FrameValidator validator;
    for (auto &frame : records) {
        neotape::patch_volume_seq_num(frame.record, 1);
        REQUIRE_FALSE(feed(validator, frame.record));
    }
    neotape::patch_volume_seq_num(ending.record, 1);
    REQUIRE_FALSE(feed(validator, ending.record));

    FrameHeader const header = check(ending.record).header;
    REQUIRE(header.channel_type == ChannelType::ARCHIVE_END);
    REQUIRE(header.archive_uuid == identity.archive_uuid);
    REQUIRE(header.archive_label == "seed");
    REQUIRE(header.created_utc == test_created_utc);
    REQUIRE(header.payload_kind == PayloadKind::PAX);
    REQUIRE(header.global_frame_seq_num == 3);
    auto const summary =
        neotape::decode_archive_end_sideband(header.sideband_data);
    REQUIRE(summary.total_slices == 1);
    REQUIRE(summary.total_content_bytes == source.size());
}

TEST_CASE("validate: built metadata stream followed by content in slice 0",
          "[unit][validation]") {
    constexpr uint32_t block_size = 4096, capacity = block_size - 512;
    auto identity = make_content_header(0, 0, 0, 0, 0);
    neotape::FrameBuilder builder(block_size, identity.archive_uuid, "seed",
                                  test_created_utc, PayloadKind::PAX);

    vector<std::byte> catalog(capacity * 2 + 7, std::byte{0x6d});
    vector<std::byte> content(capacity + 3, std::byte{0x63});
    builder.begin_channel(0, ChannelType::CH_METADATA);
    auto records = builder.feed(catalog);
    for (auto &frame : builder.flush())
        records.push_back(std::move(frame));
    builder.begin_channel(0);
    for (auto &frame : builder.feed(content))
        records.push_back(std::move(frame));
    for (auto &frame : builder.flush())
        records.push_back(std::move(frame));
    REQUIRE(records.size() == 5);

    // channel_type is byte 9, channel_frame_seq_num a LE u64 at 147, and
    // END is bit 0 of the flags at 159.
    struct Expected {
        uint8_t channel, channel_seq, end;
    };
    constexpr Expected expected[] = {
        {2, 0, 0}, {2, 1, 0}, {2, 2, 1}, {1, 0, 0}, {1, 1, 1}};
    FrameValidator validator;
    vector<std::byte> seen_catalog;
    for (size_t index = 0; index < records.size(); ++index) {
        CAPTURE(index);
        auto &record = records[index].record;
        auto header = check(record).header;
        neotape::finalize_record(header, record);
        REQUIRE(bytes(record)[9] == expected[index].channel);
        REQUIRE(bytes(record)[147] == expected[index].channel_seq);
        REQUIRE((bytes(record)[159] & 1) == expected[index].end);
        REQUIRE_FALSE(feed(validator, record));
        if (expected[index].channel == 2)
            seen_catalog.insert(seen_catalog.end(), record.begin() + 512,
                                record.begin() + 512 +
                                    header.frame_payload_size);
    }
    REQUIRE(seen_catalog == catalog);
}

TEST_CASE("validate: slice channels may interleave in any order",
          "[unit][validation]") {
    constexpr uint32_t full = 4096 - 512;
    constexpr uint64_t end = neotape::frame_flag_end;
    vector<vector<std::byte>> records = {
        build_record(make_content_header(0, 0, 0, full, 0),
                     vector<std::byte>(full)),
        build_record(make_metadata_header(1, 0, 0, full, 0),
                     vector<std::byte>(full)),
        build_record(make_content_header(2, 0, 1, full, 0),
                     vector<std::byte>(full)),
        build_record(make_metadata_header(3, 0, 1, 0, end)),
        build_record(make_content_header(4, 0, 2, 0, end)),
        build_record(make_content_header(5, 1, 0, 0, end)),
        build_record(make_metadata_header(6, 1, 0, 0, end)),
    };
    records.push_back(build_archive_end_for(7, records));

    SECTION("whole stream") {
        FrameValidator validator;
        for (size_t index = 0; index < records.size(); ++index) {
            CAPTURE(index);
            REQUIRE_FALSE(feed(validator, records[index]));
        }
    }
    SECTION("a volume may begin between interleaved frames") {
        for (size_t begin = 1; begin < records.size(); ++begin) {
            CAPTURE(begin);
            FrameValidator validator;
            validator.seed_for_stream_start(check(records[begin]).header);
            for (size_t index = begin; index < records.size(); ++index) {
                CAPTURE(index);
                REQUIRE_FALSE(feed(validator, records[index]));
            }
        }
    }
    SECTION("each channel still ends once and stays contiguous") {
        FrameValidator validator;
        for (size_t index = 0; index < 4; ++index)
            REQUIRE_FALSE(feed(validator, records[index]));
        REQUIRE(feed(validator,
                     build_record(make_metadata_header(4, 0, 2, 0, end))));
        FrameValidator skipping;
        for (size_t index = 0; index < 2; ++index)
            REQUIRE_FALSE(feed(skipping, records[index]));
        REQUIRE(
            feed(skipping, build_record(make_content_header(2, 0, 2, 0, end))));
        FrameValidator unfinished;
        for (size_t index = 0; index < 3; ++index)
            REQUIRE_FALSE(feed(unfinished, records[index]));
        REQUIRE(feed(unfinished,
                     build_record(make_content_header(3, 1, 0, 0, end))));
    }
}
