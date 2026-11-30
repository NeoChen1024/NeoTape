#include "neotape/socket_util.hpp"
#include "neotape/tcp_protocol.hpp"
#include "neotape/volume_server.hpp"

#include <catch2/catch_test_macros.hpp>
#include <catch2/matchers/catch_matchers_string.hpp>
#include <stdexcept>
#include <string>
#include <sys/socket.h>
#include <thread>
#include <unistd.h>

namespace {
using neotape::tcp::Message;
using neotape::tcp::MessageType;

// A connected client/server pair; the client side is written up front so
// serving runs synchronously on the test thread.
struct SocketPair {
    int fds[2];
    SocketPair() { REQUIRE(::socketpair(AF_UNIX, SOCK_STREAM, 0, fds) == 0); }
    ~SocketPair() {
        ::close(fds[0]);
        ::close(fds[1]);
    }
    SocketPair(const SocketPair &) = delete;
    SocketPair &operator=(const SocketPair &) = delete;
    int client() const { return fds[0]; }
    int server() const { return fds[1]; }
};

neotape::VolumeServerOptions options(std::string archive_name) {
    neotape::VolumeServerOptions opts;
    opts.volume_block_size = 4096;
    opts.archive_name = std::move(archive_name);
    opts.log_label = "test";
    return opts;
}

neotape::VolumeServeResult serve(const neotape::VolumeServerOptions &opts,
                                 int server,
                                 neotape::VolumeRecordQueue &queue) {
    neotape::VolumeServeState state;
    neotape::FrameRetentionBuffer retention(opts.retention_frame_count);
    return neotape::serve_volume_client(
        server, opts, "00000000-0000-4000-8000-000000000123", state, retention,
        queue, [] { return std::string(); });
}
} // namespace

TEST_CASE("volume server ends only the connection on a peer failure",
          "[unit][server]") {
    SocketPair sockets;
    neotape::VolumeRecordQueue queue;
    // A message type the protocol does not define.
    uint8_t const garbage[9] = {0x7f, 0, 0, 0, 0, 0, 0, 0, 0};
    REQUIRE(::write(sockets.client(), garbage, sizeof garbage) ==
            sizeof garbage);
    auto const result = serve(options("archive"), sockets.server(), queue);
    REQUIRE_FALSE(result.archive_complete);
    REQUIRE_FALSE(result.volume_committed);
}

TEST_CASE("volume server propagates a local fault instead of retrying",
          "[unit][server]") {
    SocketPair sockets;
    neotape::VolumeRecordQueue queue;
    // The producer is done; serving builds archive_end, whose header
    // cannot carry an over-long label.
    neotape::push_record(queue, neotape::VolumeRecord{.record = {},
                                                      .global_seq_num = 0,
                                                      .tape_eof = false,
                                                      .done = true});
    neotape::tcp::write_message(sockets.client(),
                                neotape::tcp::next_frame_message(1));
    REQUIRE_THROWS_WITH(
        serve(options(std::string(100, 'x')), sockets.server(), queue),
        Catch::Matchers::ContainsSubstring("archive label"));
}

TEST_CASE("volume server rejects empty or zero-credit next_frame",
          "[unit][server]") {
    for (std::size_t const len : {std::size_t{0}, std::size_t{4}}) {
        CAPTURE(len);
        SocketPair sockets;
        neotape::VolumeRecordQueue queue;
        neotape::tcp::write_message(
            sockets.client(),
            Message{MessageType::next_frame,
                    std::vector<std::byte>(len, std::byte{0})});
        auto const result = serve(options("archive"), sockets.server(), queue);
        REQUIRE_FALSE(result.archive_complete);
        REQUIRE_FALSE(result.volume_committed);
        auto const reply = neotape::tcp::read_message(sockets.client());
        REQUIRE(reply.has_value());
        REQUIRE(reply->type == MessageType::error);
    }
}

TEST_CASE("volume server streams multiple items from one credit grant and "
          "flushes unused credit at archive_end",
          "[unit][server]") {
    SocketPair sockets;
    auto const opts = options("batch");
    std::string const uuid = "00000000-0000-4000-8000-000000000123";
    neotape::FrameBuilder builder(opts.volume_block_size, uuid,
                                  opts.archive_name);
    std::array<std::byte, 16> const payload{std::byte{0x42}};
    neotape::VolumeRecordQueue queue;
    neotape::push_frames(queue, builder.feed(payload));
    neotape::push_frames(queue, builder.flush());
    neotape::push_record(queue, {.record = {},
                                 .global_seq_num = 0,
                                 .tape_eof = true,
                                 .done = false,
                                 .end_summary = {}});
    neotape::push_record(queue, {.record = {},
                                 .global_seq_num = builder.next_global_seq_num(),
                                 .tape_eof = false,
                                 .done = true,
                                 .end_summary = builder.end_summary()});

    // Grant 10 credits up front: server sends frame 0, tape_eof, and
    // archive_end (frame 1), discards the remaining 7 credits, and completes
    // cleanly once ACKs 0 and 1 arrive (even if another pipelined next_frame
    // was already in flight).
    neotape::VolumeServeResult result;
    std::thread server_thread([&] {
        result = serve(opts, sockets.server(), queue);
    });
    neotape::tcp::write_message(sockets.client(),
                                neotape::tcp::next_frame_message(10));

    auto const m0 = neotape::tcp::read_message(sockets.client());
    auto const m1 = neotape::tcp::read_message(sockets.client());
    auto const m2 = neotape::tcp::read_message(sockets.client());
    REQUIRE((m0 && m0->type == MessageType::frame_record));
    REQUIRE((m1 && m1->type == MessageType::tape_eof));
    REQUIRE((m2 && m2->type == MessageType::frame_record));

    neotape::tcp::write_message(sockets.client(),
                                neotape::tcp::next_frame_message(1));
    neotape::tcp::write_message(
        sockets.client(),
        Message{MessageType::ack_frame, neotape::uint64_to_le_bytes(0)});
    neotape::tcp::write_message(
        sockets.client(),
        Message{MessageType::ack_frame, neotape::uint64_to_le_bytes(1)});
    server_thread.join();

    REQUIRE(result.archive_complete);
    REQUIRE(result.volume_committed);
    REQUIRE(result.frame_transmissions == 2);
}

TEST_CASE("volume server replays pipelined tape_eof after unacked slice end",
          "[unit][server]") {
    auto const opts = options("replay-eof");
    std::string const uuid = "00000000-0000-4000-8000-000000000124";
    neotape::FrameBuilder builder(opts.volume_block_size, uuid,
                                  opts.archive_name);
    std::array<std::byte, 16> const p0{std::byte{0x11}};
    std::array<std::byte, 16> const p1{std::byte{0x22}};

    neotape::VolumeRecordQueue queue;
    builder.begin_channel(0);
    neotape::push_frames(queue, builder.feed(p0));
    neotape::push_frames(queue, builder.flush());
    neotape::push_record(queue, {.record = {},
                                 .global_seq_num = 0,
                                 .tape_eof = true,
                                 .done = false,
                                 .end_summary = {}});
    builder.begin_channel(1);
    neotape::push_frames(queue, builder.feed(p1));
    neotape::push_frames(queue, builder.flush());
    neotape::push_record(queue, {.record = {},
                                 .global_seq_num = 0,
                                 .tape_eof = true,
                                 .done = false,
                                 .end_summary = {}});
    neotape::push_record(queue, {.record = {},
                                 .global_seq_num = builder.next_global_seq_num(),
                                 .tape_eof = false,
                                 .done = true,
                                 .end_summary = builder.end_summary()});

    neotape::FrameRetentionBuffer retention(opts.retention_frame_count);
    neotape::VolumeServeState state{};

    {
        SocketPair first;
        neotape::VolumeServeResult r1;
        std::thread server_thread([&] {
            r1 = neotape::serve_volume_client(
                first.server(), opts, uuid, state, retention, queue,
                [] { return std::string{}; });
        });
        neotape::tcp::write_message(first.client(),
                                    neotape::tcp::next_frame_message(4));
        auto const f0 = neotape::tcp::read_message(first.client());
        auto const f1 = neotape::tcp::read_message(first.client());
        auto const f2 = neotape::tcp::read_message(first.client());
        REQUIRE((f0 && f0->type == MessageType::frame_record));
        REQUIRE((f1 && f1->type == MessageType::tape_eof));
        REQUIRE((f2 && f2->type == MessageType::frame_record));
        ::shutdown(first.client(), SHUT_RDWR);
        server_thread.join();
        REQUIRE_FALSE(r1.archive_complete);
        REQUIRE_FALSE(r1.volume_committed);
        REQUIRE(r1.frame_transmissions == 2);
    }

    SocketPair second;
    neotape::VolumeServeResult r2;
    std::thread second_thread([&] {
        r2 = neotape::serve_volume_client(second.server(), opts, uuid, state,
                                          retention, queue,
                                          [] { return std::string{}; });
    });
    neotape::tcp::write_message(second.client(),
                                neotape::tcp::next_frame_message(10));

    auto const m0 = neotape::tcp::read_message(second.client());
    auto const m1 = neotape::tcp::read_message(second.client());
    auto const m2 = neotape::tcp::read_message(second.client());
    auto const m3 = neotape::tcp::read_message(second.client());
    auto const m4 = neotape::tcp::read_message(second.client());
    REQUIRE((m0 && m0->type == MessageType::frame_record));
    REQUIRE((m1 && m1->type == MessageType::tape_eof));
    REQUIRE((m2 && m2->type == MessageType::frame_record));
    REQUIRE((m3 && m3->type == MessageType::tape_eof));
    REQUIRE((m4 && m4->type == MessageType::frame_record));

    neotape::tcp::write_message(
        second.client(),
        Message{MessageType::ack_frame, neotape::uint64_to_le_bytes(0)});
    neotape::tcp::write_message(
        second.client(),
        Message{MessageType::ack_frame, neotape::uint64_to_le_bytes(1)});
    neotape::tcp::write_message(
        second.client(),
        Message{MessageType::ack_frame, neotape::uint64_to_le_bytes(2)});
    second_thread.join();

    REQUIRE(r2.archive_complete);
    REQUIRE(r2.volume_committed);
}
