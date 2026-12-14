#include "neotape/format.hpp"
#include "neotape/socket_util.hpp"
#include "neotape/tcp_protocol.hpp"
#include "support/checks.hpp"
#include "support/process.hpp"
#include "support/temp_directory.hpp"

#include <catch2/catch_test_macros.hpp>
#include <catch2/generators/catch_generators.hpp>

#include <algorithm>
#include <chrono>
#include <cstddef>
#include <cstdint>
#include <filesystem>
#include <fstream>
#include <iterator>
#include <string>
#include <string_view>
#include <sys/socket.h>
#include <sys/time.h>
#include <vector>

namespace {

using namespace std::chrono_literals;
namespace fs = std::filesystem;
using neotape::test::Process;
using neotape::test::ProcessOptions;
using neotape::test::ProcessResult;
using neotape::test::TemporaryDirectory;
using neotape::test::wait_for_unix_socket;

using neotape::test::require_success;

using neotape::test::spool_files;

using neotape::test::read_bytes;

using neotape::test::write_pattern;

using neotape::test::require_contains;

} // namespace

TEST_CASE("archiver and writer create a valid spool",
          "[integration][archive][socket]") {
    TemporaryDirectory temporary;
    fs::path const source = temporary.path() / "source";
    fs::path const socket = temporary.path() / "archiver.sock";
    fs::path const spool = temporary.path() / "spool";
    fs::create_directory(source);
    std::ofstream(source / "a.txt") << "hello\n";

    ProcessResult const missing_listener =
        Process::run(ProcessOptions{{NEOTAPE_ARCHIVER, source.string()}}, 10s);
    REQUIRE(missing_listener.exit_code != 0);
    require_contains(missing_listener, "--listen is required");

    Process archiver(
        ProcessOptions{{NEOTAPE_ARCHIVER, "-l", "unix://" + socket.string(),
                        "-b", "4K", "-n", "smoke", source.string()}});
    REQUIRE(wait_for_unix_socket(socket, archiver, 5s));

    ProcessResult const writer = Process::run(
        ProcessOptions{{NEOTAPE_WRITE, "-s", "unix://" + socket.string(), "-t",
                        "spool:" + spool.string(), "-B", "8M"}},
        30s);
    require_success(writer);
    ProcessResult const archiver_result = archiver.wait(30s);
    require_success(archiver_result);

    std::vector<fs::path> const files = spool_files(spool);
    REQUIRE(files.size() == 2);
    std::vector<std::byte> const content = read_bytes(files.front());
    std::vector<std::byte> const archive_end = read_bytes(files.back());
    REQUIRE(content.size() >= 4096);
    REQUIRE(archive_end.size() == 4096);
    REQUIRE(std::to_integer<unsigned char>(content[9]) == 1);
    REQUIRE(std::to_integer<unsigned char>(archive_end[9]) == 0xff);
    REQUIRE(std::string(reinterpret_cast<const char *>(content.data()), 8) ==
            std::string("NeoTape\0", 8));
}

TEST_CASE("null writer validates an archive across capacity-limited volumes",
          "[integration][archive][null][socket]") {
    TemporaryDirectory temporary;
    fs::path const source = temporary.path() / "source";
    fs::path const socket = temporary.path() / "archiver.sock";
    fs::create_directory(source);
    write_pattern(source / fs::path("opaque-\x82\xe7.bin"), 64 * 1024);

    Process archiver(ProcessOptions{
        {NEOTAPE_ARCHIVER, "--listen", "unix://" + socket.string(),
         "--volume-block-size", "4096", "--retention-frame-count", "1",
         "--archive-name", "null-test", "-C", source.string(), "."}});
    REQUIRE(wait_for_unix_socket(socket, archiver, 5s));

    int volume_count = 0;
    for (; volume_count < 32; ++volume_count) {
        ProcessResult const writer = Process::run(
            ProcessOptions{{NEOTAPE_WRITE, "--source",
                            "unix://" + socket.string(), "--target", "null",
                            "--max-volume-bytes", "4K"}},
            30s);
        INFO("stdout:\n" << writer.standard_output);
        INFO("stderr:\n" << writer.standard_error);
        REQUIRE_FALSE(writer.timed_out);
        REQUIRE((writer.exit_code == 0 || writer.exit_code == 3));
        if (writer.exit_code == 0) {
            break;
        }
    }

    REQUIRE(volume_count > 0);
    REQUIRE(volume_count < 32);
    ProcessResult const archiver_result = archiver.wait(30s);
    require_success(archiver_result);
}

TEST_CASE("unacknowledged archive end is retained after a protocol error",
          "[integration][archive][socket]") {
    TemporaryDirectory temporary;
    fs::path const socket = temporary.path() / "raw.sock";
    Process server(
        ProcessOptions{{NEOTAPE_RAW_STORE, "-l", "unix://" + socket.string(),
                        "-b", "4K", "--input", "/dev/null"}});
    REQUIRE(wait_for_unix_socket(socket, server, 5s));

    std::vector<std::byte> archive_end;
    for (bool const acknowledge : {false, true}) {
        neotape::FdGuard client(
            neotape::connect_to_server("unix://" + socket.string()));
        timeval timeout{5, 0};
        REQUIRE(::setsockopt(client.fd, SOL_SOCKET, SO_RCVTIMEO, &timeout,
                             sizeof(timeout)) == 0);
        using neotape::tcp::MessageType;
        neotape::tcp::write_message(client.fd,
                                    neotape::tcp::next_frame_message(1));
        auto response = neotape::tcp::read_message(client.fd);
        if (response.has_value() && response->type == MessageType::tape_eof) {
            neotape::tcp::write_message(client.fd,
                                        neotape::tcp::next_frame_message(1));
            response = neotape::tcp::read_message(client.fd);
        }
        REQUIRE(response.has_value());
        REQUIRE(response->type == MessageType::frame_record);
        auto const header = neotape::parse_fixed_header(
            reinterpret_cast<const uint8_t *>(response->payload.data()),
            response->payload.size());
        REQUIRE(header.channel_type == neotape::ChannelType::ARCHIVE_END);
        if (acknowledge) {
            REQUIRE(response->payload == archive_end);
            neotape::tcp::write_message(
                client.fd,
                {MessageType::ack_frame,
                 neotape::uint64_to_le_bytes(header.global_frame_seq_num)});
        } else {
            archive_end = response->payload;
            neotape::tcp::write_message(
                client.fd, neotape::tcp::Message{MessageType::tape_eof, {}});
            response = neotape::tcp::read_message(client.fd);
            REQUIRE(response.has_value());
            REQUIRE(response->type == MessageType::error);
            REQUIRE_FALSE(neotape::tcp::read_message(client.fd).has_value());
        }
    }
    require_success(server.wait(5s));
}

TEST_CASE("raw spool passes inspect and scan reporting",
          "[integration][raw-store][inspect][scan][socket]") {
    TemporaryDirectory temporary;
    fs::path const input = temporary.path() / "input.bin";
    fs::path const socket = temporary.path() / "raw.sock";
    fs::path const spool = temporary.path() / "spool";
    fs::path const bundle = temporary.path() / "recovery.tar";
    constexpr std::size_t block_size = 4096;
    constexpr std::size_t capacity = block_size - 512;
    write_pattern(input, capacity * 3 + 100);

    require_success(Process::run(
        ProcessOptions{{NEOTAPE_BSDTAR, "-cf", bundle.string(), "-C",
                        temporary.path().string(), "input.bin"}},
        30s));
    fs::create_directory(spool);
    std::ofstream(spool / "RECOVERY.TAR") << "stale bundle\n";
    ProcessResult const conflicting_options = Process::run(
        ProcessOptions{{NEOTAPE_WRITE, "--source", "unix:///nonexistent",
                        "--target", "spool:" + spool.string(), "--append",
                        "--recovery-bundle", bundle.string()}},
        10s);
    REQUIRE(conflicting_options.exit_code != 0);
    require_contains(conflicting_options,
                     "--recovery-bundle cannot be used with --append");

    Process raw_store(ProcessOptions{
        {NEOTAPE_RAW_STORE, "--listen", "unix://" + socket.string(),
         "--volume-block-size", "4096", "--archive-name", "inspect-test",
         "--retention-frame-count", "1", "--input", input.string()}});
    REQUIRE(wait_for_unix_socket(socket, raw_store, 5s));

    ProcessResult const writer = Process::run(
        ProcessOptions{{NEOTAPE_WRITE, "--source", "unix://" + socket.string(),
                        "--target", "spool:" + spool.string(), "--erase",
                        "--recovery-bundle", bundle.string()}},
        30s);
    require_success(writer);
    require_success(raw_store.wait(30s));
    REQUIRE(read_bytes(bundle) == read_bytes(spool / "RECOVERY.TAR"));

    std::vector<fs::path> const files = spool_files(spool);
    REQUIRE(files.size() == 2);
    REQUIRE(read_bytes(files.front()).size() == 4 * block_size);
    REQUIRE(read_bytes(files.back()).size() == block_size);

    ProcessResult const inspect =
        Process::run(ProcessOptions{{NEOTAPE_INSPECT, "--source",
                                     "spool:" + spool.string()}},
                     30s);
    require_success(inspect);
    require_contains(inspect, "Compliance: PASS");
    REQUIRE((inspect.standard_output + inspect.standard_error).find("| FAIL") ==
            std::string::npos);

    ProcessResult const scan = Process::run(
        ProcessOptions{{NEOTAPE_SCAN, "--source", "spool:" + spool.string()}},
        30s);
    require_success(scan);
    auto first_record = read_bytes(files.front());
    auto header = neotape::parse_fixed_header(
        reinterpret_cast<const uint8_t *>(first_record.data()),
        first_record.size());
    REQUIRE(scan.standard_output.find(header.archive_uuid) !=
            std::string::npos);

    ProcessResult const verbose_scan =
        Process::run(ProcessOptions{{NEOTAPE_SCAN, "--source",
                                     "spool:" + spool.string(), "--verbose"}},
                     30s);
    require_success(verbose_scan);
}

TEST_CASE("pipelined reader stops at archive_end when a second archive follows "
          "on the same spool",
          "[integration][protocol][reader][socket]") {
    TemporaryDirectory temporary;
    fs::path const first_in = temporary.path() / "first.bin";
    fs::path const second_in = temporary.path() / "second.bin";
    fs::path const first_out = temporary.path() / "first.out";
    fs::path const spool = temporary.path() / "spool";
    write_pattern(first_in, 6000);
    write_pattern(second_in, 9000);

    auto write_archive = [&](const fs::path &in, bool append) {
        fs::path const sock = temporary.path() / "store.sock";
        fs::remove(sock);
        Process store(ProcessOptions{
            {NEOTAPE_RAW_STORE, "--listen", "unix://" + sock.string(),
             "--input", in.string(), "-b", "4K"}});
        REQUIRE(wait_for_unix_socket(sock, store, 5s));
        std::vector<std::string> writer_args{
            NEOTAPE_WRITE, "--source", "unix://" + sock.string(), "--target",
            "spool:" + spool.string()};
        writer_args.push_back(append ? "--append" : "--erase");
        require_success(Process::run(ProcessOptions{writer_args}, 30s));
        require_success(store.wait(30s));
    };

    write_archive(first_in, false);
    write_archive(second_in, true);
    REQUIRE(spool_files(spool).size() == 4);

    // Extractor grants 16 pipelined credits up front, while the first archive
    // only has 3 frames (2 content + 1 archive_end). Reader must stop at
    // archive_end without reading into the second archive's spool files.
    fs::path const extract_sock = temporary.path() / "extract.sock";
    Process extractor(ProcessOptions{
        {NEOTAPE_EXTRACTOR, "--listen", "unix://" + extract_sock.string(), "-o",
         first_out.string()}});
    REQUIRE(wait_for_unix_socket(extract_sock, extractor, 5s));
    ProcessResult const read_res = Process::run(
        ProcessOptions{{NEOTAPE_READ, "--source", "spool:" + spool.string(),
                        "--connect", "unix://" + extract_sock.string()}},
        30s);
    require_success(read_res);
    require_success(extractor.wait(30s));
    require_contains(read_res, "forwarded_frames=3 ");
    REQUIRE(read_bytes(first_out) == read_bytes(first_in));
}

TEST_CASE("reader keeps at most 1024 frames without an ACK in flight",
          "[integration][protocol][reader][socket]") {
    TemporaryDirectory temporary;
    fs::path const input = temporary.path() / "input.bin";
    fs::path const spool = temporary.path() / "spool";
    fs::path const store_socket = temporary.path() / "store.sock";
    fs::path const extract_socket = temporary.path() / "extract.sock";
    // 1100 frames of 4 KiB: more than the limit of 1024 from
    // docs/spec/07-tcp-protocol.md.
    constexpr size_t limit = 1024;
    write_pattern(input, 1100 * (4096 - 512));
    Process store(ProcessOptions{
        {NEOTAPE_RAW_STORE, "--listen", "unix://" + store_socket.string(),
         "--input", input.string(), "-b", "4K"}});
    REQUIRE(wait_for_unix_socket(store_socket, store, 5s));
    require_success(Process::run(
        ProcessOptions{{NEOTAPE_WRITE, "--source",
                        "unix://" + store_socket.string(), "--target",
                        "spool:" + spool.string(), "--erase"}},
        30s));
    require_success(store.wait(30s));

    // This test is the extractor: it grants more credit than the limit and
    // sends no ACK.
    neotape::FdGuard listener(
        neotape::create_listener("unix://" + extract_socket.string()));
    timeval timeout{10, 0};
    REQUIRE(::setsockopt(listener.fd, SOL_SOCKET, SO_RCVTIMEO, &timeout,
                         sizeof(timeout)) == 0);
    Process reader(ProcessOptions{
        {NEOTAPE_READ, "--source", "spool:" + spool.string(), "--connect",
         "unix://" + extract_socket.string()}});
    int const accepted = ::accept(listener.fd, nullptr, nullptr);
    REQUIRE(accepted >= 0);
    neotape::FdGuard connection(accepted);
    REQUIRE(::setsockopt(connection.fd, SOL_SOCKET, SO_RCVTIMEO, &timeout,
                         sizeof(timeout)) == 0);
    neotape::tcp::write_message(connection.fd,
                                neotape::tcp::next_frame_message(2000));

    size_t frames = 0;
    while (frames < limit) {
        auto const message = neotape::tcp::read_message(connection.fd);
        REQUIRE(message.has_value());
        REQUIRE(message->type == neotape::tcp::MessageType::frame_record);
        ++frames;
    }
    // The reader now waits for an ACK. The close ends it, and what it sent
    // beyond the limit, if anything, is still in the socket.
    ::shutdown(connection.fd, SHUT_WR);
    while (auto const message = neotape::tcp::read_message(connection.fd)) {
        if (message->type == neotape::tcp::MessageType::frame_record)
            ++frames;
    }
    REQUIRE(frames == limit);
    ProcessResult const ended = reader.wait(30s);
    REQUIRE_FALSE(ended.timed_out);
    REQUIRE(ended.exit_code != 0);
}

TEST_CASE("reader answers a protocol violation with an error message",
          "[integration][protocol][reader][socket]") {
    // docs/spec/07-tcp-protocol.md: a message is 1 type byte, an 8-byte
    // little-endian length and the payload. Type 1 is next_frame, 4 is
    // error and 5 is ack_frame. The bytes are written by hand, so the test
    // does not depend on the encoder of the reader.
    auto const violation = GENERATE(
        // next_frame with a 3-byte payload
        std::vector<uint8_t>{1, 3, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0},
        // next_frame with credit 0
        std::vector<uint8_t>{1, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0},
        // ack_frame for a frame that the reader did not send
        std::vector<uint8_t>{5, 8, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0,
                             0},
        // frame_record, which an extractor never sends
        std::vector<uint8_t>{2, 0, 0, 0, 0, 0, 0, 0, 0});
    CAPTURE(violation);

    TemporaryDirectory temporary;
    fs::path const spool = temporary.path() / "spool";
    fs::path const extract_socket = temporary.path() / "extract.sock";
    fs::create_directory(spool);

    neotape::FdGuard listener(
        neotape::create_listener("unix://" + extract_socket.string()));
    timeval timeout{10, 0};
    REQUIRE(::setsockopt(listener.fd, SOL_SOCKET, SO_RCVTIMEO, &timeout,
                         sizeof(timeout)) == 0);
    Process reader(ProcessOptions{
        {NEOTAPE_READ, "--source", "spool:" + spool.string(), "--connect",
         "unix://" + extract_socket.string()}});
    int const accepted = ::accept(listener.fd, nullptr, nullptr);
    REQUIRE(accepted >= 0);
    neotape::FdGuard connection(accepted);
    REQUIRE(::setsockopt(connection.fd, SOL_SOCKET, SO_RCVTIMEO, &timeout,
                         sizeof(timeout)) == 0);
    REQUIRE(::send(connection.fd, violation.data(), violation.size(),
                   MSG_NOSIGNAL) == static_cast<ssize_t>(violation.size()));

    std::vector<uint8_t> reply;
    uint8_t buffer[256];
    for (;;) {
        ssize_t const n = ::recv(connection.fd, buffer, sizeof(buffer), 0);
        REQUIRE(n >= 0);
        if (n == 0)
            break;
        reply.insert(reply.end(), buffer, buffer + n);
    }
    REQUIRE(reply.size() > 9);
    REQUIRE(reply[0] == 4);
    uint64_t length = 0;
    for (int i = 8; i >= 1; --i)
        length = (length << 8) | reply[static_cast<size_t>(i)];
    REQUIRE(length == reply.size() - 9);

    ProcessResult const ended = reader.wait(30s);
    REQUIRE_FALSE(ended.timed_out);
    REQUIRE(ended.exit_code != 0);
}
