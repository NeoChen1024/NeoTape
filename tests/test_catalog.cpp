#include "neotape/catalog.hpp"
#include "neotape/format.hpp"
#include "neotape/tape.hpp"
#include "neotape/tape_ioctl.hpp"

#include <algorithm>
#include <catch2/catch_test_macros.hpp>
#include <cerrno>
#include <cstddef>
#include <cstdint>
#include <istream>
#include <iterator>
#include <memory>
#include <span>
#include <string>
#include <utility>
#include <vector>

namespace {

constexpr size_t block_size = 4096;
constexpr size_t payload_capacity = block_size - neotape::fixed_header_size;

// A read-only tape: files[i] is the list of records before filemark i.
struct ScriptedTape : mt::TapeDevice {
    explicit ScriptedTape(
        std::vector<std::vector<std::vector<std::byte>>> tape_files)
        : TapeDevice(-1, "scripted-tape"), files(std::move(tape_files)) {}

    std::vector<std::vector<std::vector<std::byte>>> files;
    size_t fileno = 0;
    size_t blkno = 0;

    mt::MediaRecord read_record() override {
        if (fileno >= files.size())
            return {mt::RecordEvent::end, {}, fileno, device_path()};
        if (blkno >= files[fileno].size()) {
            size_t const ended = fileno++;
            blkno = 0;
            return {mt::RecordEvent::filemark, {}, ended, device_path()};
        }
        return {mt::RecordEvent::record, files[fileno][blkno++], fileno,
                device_path()};
    }

    void do_mtop(int op, int count) override {
        if (op != mt::MTFSF ||
            fileno + static_cast<size_t>(count) > files.size())
            throw mt::Error(device_path(), "mtop", EIO);
        fileno += static_cast<size_t>(count);
        blkno = 0;
    }
};

// A ch_metadata frame of slice 0 with a valid frame hash.
std::vector<std::byte> catalog_frame(uint64_t volume, uint64_t sequence,
                                     std::span<const std::byte> payload,
                                     bool last) {
    neotape::FrameHeader header;
    header.channel_type = neotape::ChannelType::CH_METADATA;
    header.volume_block_size_kib = block_size / 1024;
    header.archive_uuid = "00000000-0000-4000-8000-000000000017";
    header.archive_label = "catalog";
    header.payload_kind = neotape::PayloadKind::PAX;
    header.volume_seq_num = volume;
    header.global_frame_seq_num = sequence;
    header.channel_frame_seq_num = sequence;
    header.frame_payload_size = static_cast<uint32_t>(payload.size());
    header.flags = last ? neotape::frame_flag_end : 0;

    std::vector<std::byte> record(block_size, std::byte{0});
    std::ranges::copy(payload, record.begin() + neotape::fixed_header_size);
    auto const put_header = [&] {
        std::ranges::transform(neotape::serialize_frame_header(header),
                               record.begin(),
                               [](uint8_t b) { return std::byte{b}; });
    };
    put_header();
    header.frame_hash = neotape::compute_frame_hash(
        reinterpret_cast<const uint8_t *>(record.data()), record.size());
    put_header();
    return record;
}

// A record that is not a NeoTape frame, as in a recovery bundle.
std::vector<std::byte> foreign_record() {
    return std::vector<std::byte>(10240, std::byte{0x75});
}

} // namespace

TEST_CASE("catalog reader skips the foreign tape file at the start of each "
          "volume",
          "[unit][catalog]") {
    // The catalog fills two frames on volume 1 and ends in a third frame on
    // volume 2.
    std::vector<std::byte> catalog(2 * payload_capacity + 100);
    for (size_t i = 0; i < catalog.size(); ++i)
        catalog[i] = static_cast<std::byte>((i * 31 + 7) % 251);
    std::span<const std::byte> const bytes(catalog);
    auto const frame0 =
        catalog_frame(1, 0, bytes.subspan(0, payload_capacity), false);
    auto const frame1 = catalog_frame(
        1, 1, bytes.subspan(payload_capacity, payload_capacity), false);
    auto const frame2 =
        catalog_frame(2, 2, bytes.subspan(2 * payload_capacity), true);

    using TapeFiles = std::vector<std::vector<std::vector<std::byte>>>;
    TapeFiles const volume1{{foreign_record(), foreign_record()},
                            {frame0, frame1}};
    TapeFiles volume2;
    SECTION("volume 2 starts with a foreign tape file") {
        volume2 = {{foreign_record(), foreign_record()}, {frame2}};
    }
    SECTION("volume 2 starts with the frames") { volume2 = {{frame2}}; }

    std::vector<size_t> opened;
    neotape::CatalogStreambuf buffer(
        2,
        [&](std::size_t index) {
            opened.push_back(index);
            return neotape::RecordReader(
                std::make_unique<ScriptedTape>(index == 0 ? volume1 : volume2));
        },
        {}, false);
    std::istream stream(&buffer);
    stream.exceptions(std::ios::badbit);
    std::vector<char> read{std::istreambuf_iterator<char>(stream),
                           std::istreambuf_iterator<char>()};

    REQUIRE(read.size() == catalog.size());
    REQUIRE(std::ranges::equal(read, catalog, [](char a, std::byte b) {
        return static_cast<std::byte>(a) == b;
    }));
    REQUIRE(opened == std::vector<size_t>{0, 1});
}
