#include "neotape/resume.hpp"
#include "support/temp_directory.hpp"

#include <catch2/catch_test_macros.hpp>

#include <filesystem>
#include <fstream>
#include <iterator>
#include <string>
#include <string_view>

namespace {

namespace fs = std::filesystem;
using namespace std::string_literals;
using neotape::Hash;
using neotape::read_resume_file;
using neotape::test::TemporaryDirectory;

const std::string zero_digest = std::string(64, '0');
const std::string sample_digest =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

Hash make_sample_hash() {
    Hash h{};
    for (std::size_t i = 0; i < 32; ++i) {
        uint8_t const hi = static_cast<uint8_t>((2 * i) % 16);
        uint8_t const lo = static_cast<uint8_t>((2 * i + 1) % 16);
        h[i] = static_cast<uint8_t>((hi << 4) | lo);
    }
    return h;
}

// Written out byte for byte: the file format is a compatibility contract.
const std::string header_bytes =
    "/neotape-resume/1\0\n"
    "/archive_uuid/3f2c9d1e-5b7a-4c1e-9f60-2a8d4e6b1c35\0\n"
    "/block_size_kib/1024\0\n"
    "/created_utc/1796070600\0\n"
    "/sign_key_id/9a41c7e2b05d3f18\0\n"
    "/plan_blake3/"
    "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff\0\n"
    "/archive_name/home 2026/full\nline two\0\n"s;

std::string slice_record(std::string_view prefix,
                         std::string_view digest = zero_digest) {
    std::string out(prefix);
    out += '/';
    out += digest;
    out.append("\0\n", 2);
    return out;
}

void write_file(const fs::path &path, std::string_view bytes) {
    std::ofstream output(path, std::ios::binary | std::ios::trunc);
    output.write(bytes.data(), static_cast<std::streamsize>(bytes.size()));
    REQUIRE(output.good());
}

std::string read_file(const fs::path &path) {
    std::ifstream input(path, std::ios::binary);
    REQUIRE(input.is_open());
    return {std::istreambuf_iterator<char>(input), {}};
}

} // namespace

TEST_CASE("resume file header and slice starts are read from fixed bytes",
          "[unit][resume]") {
    TemporaryDirectory temporary;
    fs::path const path = temporary.path() / "resume";
    write_file(path, header_bytes + slice_record("/slice/1/5120/1/1000") +
                         slice_record("/slice/2/10311/1/2000") +
                         slice_record("/slice/3/15540/2/3000", sample_digest));

    auto const state = read_resume_file(path);
    REQUIRE(state.header.archive_uuid ==
            "3f2c9d1e-5b7a-4c1e-9f60-2a8d4e6b1c35");
    REQUIRE(state.header.block_size_kib == 1024);
    REQUIRE(state.header.created_utc == 1796070600);
    REQUIRE(state.header.sign_key_id == "9a41c7e2b05d3f18");
    REQUIRE(state.header.plan_blake3.size() == 64);
    REQUIRE(state.header.archive_name == "home 2026/full\nline two");
    REQUIRE(state.points.size() == 3);
    REQUIRE(state.points[2].slice == 3);
    REQUIRE(state.points[2].global_seq == 15540);
    REQUIRE(state.points[2].volume == 2);
    REQUIRE(state.points[2].content_bytes == 3000);
    REQUIRE(state.points[2].archive_digest == make_sample_hash());
    REQUIRE(state.valid_size == fs::file_size(path));
}

TEST_CASE("resume header encoding matches the fixed bytes", "[unit][resume]") {
    REQUIRE(neotape::encode_resume_header({
                .archive_uuid = "3f2c9d1e-5b7a-4c1e-9f60-2a8d4e6b1c35",
                .block_size_kib = 1024,
                .created_utc = 1796070600,
                .sign_key_id = "9a41c7e2b05d3f18",
                .plan_blake3 = "00112233445566778899aabbccddeeff"
                               "00112233445566778899aabbccddeeff",
                .archive_name = "home 2026/full\nline two",
            }) == header_bytes);
    REQUIRE(neotape::encode_resume_point(
                {7, 123456, 3, 987654, make_sample_hash()}) ==
            slice_record("/slice/7/123456/3/987654", sample_digest));
}

TEST_CASE("a later slice record supersedes that slice and all after it",
          "[unit][resume]") {
    TemporaryDirectory temporary;
    fs::path const path = temporary.path() / "resume";
    write_file(path, header_bytes + slice_record("/slice/1/100/1/10") +
                         slice_record("/slice/2/200/1/20") +
                         slice_record("/slice/3/300/2/30") +
                         slice_record("/slice/2/200/4/20"));

    auto const state = read_resume_file(path);
    REQUIRE(state.points.size() == 2);
    REQUIRE(state.points.back().slice == 2);
    REQUIRE(state.points.back().volume == 4);
}

TEST_CASE("only the final record of a resume file may be cut short",
          "[unit][resume]") {
    TemporaryDirectory temporary;
    fs::path const path = temporary.path() / "resume";
    std::string const complete =
        header_bytes + slice_record("/slice/1/100/1/10");

    for (std::string const &tail :
         {"/slice/2/2"s, "/slice/2/200/1/20/" + zero_digest,
          "/slice/2/200/1/20/" + zero_digest + "\0"s}) {
        CAPTURE(tail.size());
        write_file(path, complete + tail);
        auto const state = read_resume_file(path);
        REQUIRE(state.points.size() == 1);
        REQUIRE(state.valid_size == complete.size());
    }

    write_file(path, complete + "/slice/2/200/1/20/" + zero_digest + "\0"s +
                         slice_record("/slice/3/300/1/30"));
    REQUIRE_THROWS(read_resume_file(path));
}

TEST_CASE("malformed resume files are rejected", "[unit][resume]") {
    TemporaryDirectory temporary;
    fs::path const path = temporary.path() / "resume";
    std::string const cases[] = {
        "/neotape-resume/2\0\n"s + header_bytes.substr(19),
        header_bytes.substr(0, header_bytes.find("/sign_key_id")),
        header_bytes + "/archive_name/again\0\n"s,
        header_bytes + "/unknown/value\0\n"s,
        header_bytes + slice_record("/slice/0/0/1/0"),
        header_bytes + "/slice/1/100/1\0\n"s,
        header_bytes + slice_record("/slice/1/100/1/10") +
            slice_record("/slice/3/300/1/30"),
        header_bytes + slice_record("/slice/1/100/1/10") +
            slice_record("/slice/2/100/1/20"),
        header_bytes + slice_record("/slice/1/100/2/10") +
            slice_record("/slice/2/200/1/20"),
        header_bytes + slice_record("/slice/1/100/1/30") +
            slice_record("/slice/2/200/1/20"),
        header_bytes + slice_record("/slice/1/+100/1/10"),
        header_bytes + "/slice/1/100/1/10/badhex\0\n"s,
        header_bytes + slice_record("/slice/1/100/1/10") +
            "/archive_end/100\0\n"s,
        header_bytes + "/archive_end/9\0\n"s +
            slice_record("/slice/1/100/1/10"),
        header_bytes + "/archive_end/9\0\n"s + "/archive_end/9\0\n"s,
    };
    for (size_t index = 0; index < std::size(cases); ++index) {
        CAPTURE(index);
        write_file(path, cases[index]);
        REQUIRE_THROWS(read_resume_file(path));
    }
}

TEST_CASE("resume log refuses to replace a file and appends past a torn tail",
          "[unit][resume]") {
    TemporaryDirectory temporary;
    fs::path const path = temporary.path() / "resume";
    neotape::ResumeHeader const header{
        .archive_uuid = "3f2c9d1e-5b7a-4c1e-9f60-2a8d4e6b1c35",
        .block_size_kib = 64,
        .created_utc = neotape::created_utc_unspecified,
        .sign_key_id = {},
        .plan_blake3 = {},
        .archive_name = "a",
    };
    Hash const sample = make_sample_hash();
    {
        neotape::ResumeLog log(path, header);
        log.slice_started(1, 10, 4096, {});
        log.slice_started(2, 20, 8192, sample);
        log.frame_acked(9, 1);
        REQUIRE(read_resume_file(path).points.empty());
        log.frame_acked(10, 1);
        log.frame_acked(25, 2);
    }
    REQUIRE_THROWS(neotape::ResumeLog(path, header));

    std::string const recorded = read_file(path);
    REQUIRE(recorded == neotape::encode_resume_header(header) +
                            slice_record("/slice/1/10/1/4096") +
                            slice_record("/slice/2/20/2/8192", sample_digest));

    write_file(path, recorded + "/slice/3/3"s);
    auto const state = read_resume_file(path);
    {
        neotape::ResumeLog log(path, state, state.points.front());
        log.slice_started(1, 10, 4096, {});
        log.slice_started(2, 21, 9000, sample);
        log.frame_acked(21, 5);
    }
    REQUIRE(read_file(path) ==
            recorded + slice_record("/slice/1/10/1/4096") +
                slice_record("/slice/2/21/5/9000", sample_digest));
    auto const resumed = read_resume_file(path);
    REQUIRE(resumed.points.size() == 2);
    REQUIRE(resumed.points.back().global_seq == 21);
    REQUIRE(resumed.points.back().content_bytes == 9000);
    REQUIRE_FALSE(resumed.archive_end.has_value());

    {
        neotape::ResumeLog log(path, resumed, std::nullopt);
        log.frame_acked(40, 5);
        log.archive_completed();
    }
    std::string const completed = read_file(path);
    REQUIRE(completed.ends_with(
        slice_record("/slice/2/21/5/9000", sample_digest) +
        "/archive_end/40\0\n"s));
    REQUIRE(read_resume_file(path).archive_end == 40);
}
