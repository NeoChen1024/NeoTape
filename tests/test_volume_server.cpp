#include "neotape/socket_util.hpp"
#include "neotape/tcp_protocol.hpp"
#include "neotape/volume_server.hpp"

#include <catch2/catch_test_macros.hpp>
#include <catch2/matchers/catch_matchers_string.hpp>
#include <array>
#include <chrono>
#include <csignal>
#include <future>
#include <stdexcept>
#include <string>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <thread>
#include <unistd.h>
#include <utility>
#include <vector>

namespace {
using neotape::tcp::Message;
using neotape::tcp::MessageType;

// These tests close peers on purpose while a server may still be sending.
// The write must fail with EPIPE instead of killing the test process.
[[maybe_unused]] const auto previous_sigpipe_handler =
    std::signal(SIGPIPE, SIG_IGN);

// A connected client/server pair; the client side is written up front so
// serving runs synchronously on the test thread. A client read that gets no
// message fails after the timeout instead of blocking the test run.
struct SocketPair {
    int fds[2];
    SocketPair() {
        REQUIRE(::socketpair(AF_UNIX, SOCK_STREAM, 0, fds) == 0);
        timeval const deadline{.tv_sec = 10, .tv_usec = 0};
        REQUIRE(::setsockopt(fds[0], SOL_SOCKET, SO_RCVTIMEO, &deadline,
                             sizeof deadline) == 0);
    }
    ~SocketPair() {
        ::close(fds[0]);
        ::close(fds[1]);
    }
    SocketPair(const SocketPair &) = delete;
    SocketPair &operator=(const SocketPair &) = delete;
    int client() const { return fds[0]; }
    int server() const { return fds[1]; }
};

// Serves one connection on its own thread. If the test leaves the scope
// before join(), for example on a failed assertion, the destructor ends the
// connection so that the server returns and the thread can be joined.
class ServerThread {
  public:
    template <typename Body>
    ServerThread(const SocketPair &sockets, Body &&body)
        : client_(sockets.client()), thread_(std::forward<Body>(body)) {}
    ~ServerThread() {
        if (thread_.joinable()) {
            ::shutdown(client_, SHUT_RDWR);
            thread_.join();
        }
    }
    ServerThread(const ServerThread &) = delete;
    ServerThread &operator=(const ServerThread &) = delete;
    void join() { thread_.join(); }

  private:
    int client_;
    std::thread thread_;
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
    ServerThread server_thread(sockets, [&] {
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
        ServerThread server_thread(first, [&] {
            r1 = neotape::serve_volume_client(
                first.server(), opts, uuid, state, retention, queue,
                [] { return std::string{}; });
        });
        // Exactly the three items read below. With a larger grant the server
        // may or may not send the next item before the shutdown, so what
        // the second connection replays would depend on timing.
        neotape::tcp::write_message(first.client(),
                                    neotape::tcp::next_frame_message(3));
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
    ServerThread second_thread(second, [&] {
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

TEST_CASE("volume server accepts an ACK that arrives while it sends the next "
          "frame",
          "[unit][server]") {
    auto opts = options("late-ack");
    // One frame is larger than the socket buffer, so the server stays inside
    // the send of a frame until the client reads all of it.
    opts.volume_block_size = 1024 * 1024;
    std::vector<uint64_t> acked;
    opts.on_ack = [&](uint64_t seq, uint64_t) { acked.push_back(seq); };
    std::string const uuid = "00000000-0000-4000-8000-000000000125";
    neotape::FrameBuilder builder(opts.volume_block_size, uuid,
                                  opts.archive_name);
    std::vector<std::byte> const payload(opts.volume_block_size * 3 / 2,
                                         std::byte{0x33});
    neotape::VolumeRecordQueue queue;
    builder.begin_channel(0);
    neotape::push_frames(queue, builder.feed(payload));
    neotape::push_frames(queue, builder.flush());
    REQUIRE(builder.next_global_seq_num() == 2);

    neotape::FrameRetentionBuffer retention(opts.retention_frame_count);
    neotape::VolumeServeState state{};
    SocketPair sockets;
    int send_buffer = 0;
    socklen_t length = sizeof send_buffer;
    REQUIRE(::getsockopt(sockets.server(), SOL_SOCKET, SO_SNDBUF, &send_buffer,
                         &length) == 0);
    REQUIRE(static_cast<uint32_t>(send_buffer) < opts.volume_block_size / 2);

    neotape::VolumeServeResult result;
    ServerThread server_thread(sockets, [&] {
        result = neotape::serve_volume_client(sockets.server(), opts, uuid,
                                              state, retention, queue,
                                              [] { return std::string{}; });
    });
    neotape::tcp::write_message(sockets.client(),
                                neotape::tcp::next_frame_message(2));
    auto const first = neotape::tcp::read_message(sockets.client());
    REQUIRE((first && first->type == MessageType::frame_record));
    // The start of the second frame. The server looked for client messages
    // before it began this send, and it cannot complete the send.
    std::array<std::byte, 64> start{};
    REQUIRE(::recv(sockets.client(), start.data(), start.size(),
                   MSG_WAITALL) == static_cast<ssize_t>(start.size()));

    // The writer commits the first frame, sends its ACK and stops reading.
    neotape::tcp::write_message(
        sockets.client(),
        Message{MessageType::ack_frame, neotape::uint64_to_le_bytes(0)});
    ::shutdown(sockets.client(), SHUT_RDWR);
    server_thread.join();

    REQUIRE(acked == std::vector<uint64_t>{0});
    REQUIRE(state.has_acked_any_frame);
    REQUIRE(state.last_acked_global_frame == 0);
    REQUIRE(result.volume_committed);
    REQUIRE_FALSE(result.archive_complete);
}

TEST_CASE("volume server sees a writer half-close while it waits for the "
          "producer",
          "[unit][server]") {
    auto opts = options("half-close");
    std::string const uuid = "00000000-0000-4000-8000-000000000126";
    neotape::FrameBuilder builder(opts.volume_block_size, uuid,
                                  opts.archive_name);
    std::array<std::byte, 16> const payload{std::byte{0x44}};
    // The producer has one frame ready and then nothing more.
    neotape::VolumeRecordQueue queue;
    builder.begin_channel(0);
    neotape::push_frames(queue, builder.feed(payload));
    neotape::push_frames(queue, builder.flush());
    REQUIRE(builder.next_global_seq_num() == 1);

    neotape::FrameRetentionBuffer retention(opts.retention_frame_count);
    neotape::VolumeServeState state{};
    SocketPair sockets;
    std::promise<neotape::VolumeServeResult> served;
    auto returned = served.get_future();
    ServerThread server_thread(sockets, [&] {
        served.set_value(neotape::serve_volume_client(
            sockets.server(), opts, uuid, state, retention, queue,
            [] { return std::string{}; }));
    });

    // The writer has credit left when its volume is full: it sends the ACK
    // for the frame that it wrote and closes its sending direction.
    neotape::tcp::write_message(sockets.client(),
                                neotape::tcp::next_frame_message(2));
    auto const frame = neotape::tcp::read_message(sockets.client());
    REQUIRE((frame && frame->type == MessageType::frame_record));
    neotape::tcp::write_message(
        sockets.client(),
        Message{MessageType::ack_frame, neotape::uint64_to_le_bytes(0)});
    ::shutdown(sockets.client(), SHUT_WR);

    bool const in_time =
        returned.wait_for(std::chrono::seconds(10)) == std::future_status::ready;
    // A server that still waits for the producer returns when the queue
    // closes, so that the thread can be joined.
    queue.close();
    server_thread.join();
    REQUIRE(in_time);
    auto const result = returned.get();
    REQUIRE(result.volume_committed);
    REQUIRE_FALSE(result.archive_complete);
    REQUIRE(state.last_acked_global_frame == 0);
}

TEST_CASE("volume server rejects an ACK for a frame that it has not sent",
          "[unit][server]") {
    auto const opts = options("early-ack");
    std::string const uuid = "00000000-0000-4000-8000-000000000127";
    neotape::FrameBuilder builder(opts.volume_block_size, uuid,
                                  opts.archive_name);
    // Two frames are ready; the client grants credit for one.
    std::vector<std::byte> const payload(builder.payload_capacity() + 16,
                                         std::byte{0x55});
    neotape::VolumeRecordQueue queue;
    builder.begin_channel(0);
    neotape::push_frames(queue, builder.feed(payload));
    neotape::push_frames(queue, builder.flush());
    REQUIRE(builder.next_global_seq_num() == 2);

    neotape::FrameRetentionBuffer retention(opts.retention_frame_count);
    neotape::VolumeServeState state{};
    SocketPair sockets;
    neotape::VolumeServeResult result;
    ServerThread server_thread(sockets, [&] {
        result = neotape::serve_volume_client(sockets.server(), opts, uuid,
                                              state, retention, queue,
                                              [] { return std::string{}; });
    });
    neotape::tcp::write_message(sockets.client(),
                                neotape::tcp::next_frame_message(1));
    auto const frame = neotape::tcp::read_message(sockets.client());
    REQUIRE((frame && frame->type == MessageType::frame_record));
    neotape::tcp::write_message(
        sockets.client(),
        Message{MessageType::ack_frame, neotape::uint64_to_le_bytes(0)});
    // Frame 1 is the next frame in sequence, but the server has not sent
    // it: no writer can have committed it.
    neotape::tcp::write_message(
        sockets.client(),
        Message{MessageType::ack_frame, neotape::uint64_to_le_bytes(1)});
    auto const reply = neotape::tcp::read_message(sockets.client());
    server_thread.join();

    REQUIRE((reply && reply->type == MessageType::error));
    REQUIRE(state.last_acked_global_frame == 0);
    REQUIRE_FALSE(result.archive_complete);
}

// Waits until the server took every byte that the client sent. The server
// then has the credit and no record, so it waits for the producer and the
// client. A check that passes before the server begins that wait is still
// correct; it only does not show the wake-up.
bool server_took_input(const SocketPair &sockets) {
    auto const limit =
        std::chrono::steady_clock::now() + std::chrono::seconds(10);
    int unread = 1;
    while (::ioctl(sockets.server(), FIONREAD, &unread) == 0 && unread > 0 &&
           std::chrono::steady_clock::now() < limit)
        std::this_thread::sleep_for(std::chrono::milliseconds(1));
    return unread == 0;
}

TEST_CASE("volume server sends a record that arrives while it waits",
          "[unit][server]") {
    auto const opts = options("late-record");
    std::string const uuid = "00000000-0000-4000-8000-000000000128";
    neotape::FrameBuilder builder(opts.volume_block_size, uuid,
                                  opts.archive_name);
    std::array<std::byte, 16> const payload{std::byte{0x66}};
    neotape::VolumeRecordQueue queue;
    neotape::FrameRetentionBuffer retention(opts.retention_frame_count);
    neotape::VolumeServeState state{};
    SocketPair sockets;
    ServerThread server_thread(sockets, [&] {
        neotape::serve_volume_client(sockets.server(), opts, uuid, state,
                                     retention, queue,
                                     [] { return std::string{}; });
    });
    neotape::tcp::write_message(sockets.client(),
                                neotape::tcp::next_frame_message(1));
    REQUIRE(server_took_input(sockets));

    builder.begin_channel(0);
    neotape::push_frames(queue, builder.feed(payload));
    neotape::push_frames(queue, builder.flush());
    // The read fails at the deadline of the socket if the server did not
    // wake up.
    auto const frame = neotape::tcp::read_message(sockets.client());
    REQUIRE((frame && frame->type == MessageType::frame_record));
}

TEST_CASE("volume server ends when the producer closes while it waits",
          "[unit][server]") {
    auto const opts = options("late-close");
    std::string const uuid = "00000000-0000-4000-8000-000000000129";
    neotape::VolumeRecordQueue queue;
    neotape::FrameRetentionBuffer retention(opts.retention_frame_count);
    neotape::VolumeServeState state{};
    SocketPair sockets;
    std::promise<neotape::VolumeServeResult> served;
    auto returned = served.get_future();
    ServerThread server_thread(sockets, [&] {
        served.set_value(neotape::serve_volume_client(
            sockets.server(), opts, uuid, state, retention, queue,
            [] { return std::string{"producer failed"}; }));
    });
    neotape::tcp::write_message(sockets.client(),
                                neotape::tcp::next_frame_message(1));
    REQUIRE(server_took_input(sockets));

    queue.close();
    bool const in_time =
        returned.wait_for(std::chrono::seconds(10)) == std::future_status::ready;
    // The destructor of the server thread ends a server that still waits.
    REQUIRE(in_time);
    REQUIRE_FALSE(returned.get().archive_complete);
    // The client gets the reason of the producer.
    auto const reply = neotape::tcp::read_message(sockets.client());
    REQUIRE((reply && reply->type == MessageType::error));
}
