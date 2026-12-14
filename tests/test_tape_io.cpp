#include "neotape/format.hpp"
#include "neotape/tape.hpp"
#include "neotape/tape_ioctl.hpp"
#include "neotape/tcp_protocol.hpp"
#include "neotape/writer.hpp"
#include "support/temp_directory.hpp"
#include <algorithm>
#include <array>
#include <catch2/catch_test_macros.hpp>
#include <catch2/generators/catch_generators.hpp>
#include <cerrno>
#include <chrono>
#include <condition_variable>
#include <csignal>
#include <cstdio>
#include <fcntl.h>
#include <filesystem>
#include <fstream>
#include <mutex>
#include <string_view>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <thread>
#include <unistd.h>
#include <utility>
#include <vector>

namespace {
// A socket peer can close while the other side sends. The send must fail
// with EPIPE, and an assertion then reports it, instead of a signal that
// ends the test process.
[[maybe_unused]] const auto previous_sigpipe_handler =
    std::signal(SIGPIPE, SIG_IGN);

int target_fd = -1;
int write_calls = 0, close_calls = 0;
ssize_t write_result = -2; // -2: pass through
ssize_t partial_first = 0; // >0: first call transfers only this many bytes
int write_error = EIO;
bool interrupt_first = false, fail_close = false;

struct Device : mt::TapeDevice {
    explicit Device(int fd) : TapeDevice(fd, "test-tape") {}
};
struct Injection {
    Injection() {
        target_fd = ::open("/dev/null", O_WRONLY);
        REQUIRE(target_fd >= 0);
        write_calls = close_calls = 0;
        write_result = -2;
        partial_first = 0;
        write_error = EIO;
        interrupt_first = fail_close = false;
    }
    ~Injection() { target_fd = -1; }
};

std::vector<std::byte> frame_record() {
    neotape::FrameHeader header;
    header.volume_block_size_kib = 4;
    header.archive_uuid = "00000000-0000-4000-8000-000000000123";
    header.flags = neotape::frame_flag_end;
    std::vector<std::byte> record(4096);
    auto const encoded = neotape::serialize_frame_header(header);
    std::ranges::transform(encoded, record.begin(),
                           [](uint8_t b) { return std::byte{b}; });
    return record;
}
// A complete 4 KiB frame record with a valid frame hash.
std::vector<std::byte>
make_frame(const std::string &uuid, uint64_t vol, uint64_t slice,
           uint64_t gseq, uint64_t flags,
           neotape::ChannelType ch = neotape::ChannelType::CH_CONTENT,
           uint64_t channel_seq = 0) {
    neotape::FrameHeader h;
    h.channel_type = ch;
    h.volume_block_size_kib = 4;
    h.archive_uuid = uuid;
    h.archive_label = "resume-guard";
    h.payload_kind = neotape::PayloadKind::PAX;
    h.volume_seq_num = vol;
    h.slice_seq_num = slice;
    h.global_frame_seq_num = gseq;
    h.channel_frame_seq_num = channel_seq;
    h.frame_payload_size =
        ch == neotape::ChannelType::ARCHIVE_END
            ? 0U
            : ((flags & neotape::frame_flag_end) != 0
                   ? 16U
                   : (4096U - neotape::fixed_header_size));
    h.flags = flags;
    std::vector<std::byte> rec(4096, std::byte{0});
    auto copy_hdr = [&](const neotape::HeaderBytes &hb) {
        std::ranges::transform(hb, rec.begin(),
                               [](uint8_t b) { return std::byte{b}; });
    };
    copy_hdr(neotape::serialize_frame_header(h));
    h.frame_hash = neotape::compute_frame_hash(
        reinterpret_cast<const uint8_t *>(rec.data()), rec.size());
    copy_hdr(neotape::serialize_frame_header(h));
    return rec;
}
} // namespace
extern "C" ssize_t __real_write(int, const void *, size_t);
extern "C" int __real_close(int);
extern "C" ssize_t __wrap_write(int fd, const void *data, size_t size) {
    if (fd != target_fd)
        return __real_write(fd, data, size);
    ++write_calls;
    if (interrupt_first && write_calls == 1) {
        errno = EINTR;
        return -1;
    }
    if (partial_first > 0 && write_calls == 1)
        return __real_write(fd, data, static_cast<size_t>(partial_first));
    if (write_result == -2)
        return __real_write(fd, data, size);
    errno = write_error;
    return write_result;
}
extern "C" int __wrap_close(int fd) {
    if (fd != target_fd)
        return __real_close(fd);
    ++close_calls;
    int result = __real_close(fd);
    if (fail_close) {
        errno = EIO;
        return -1;
    }
    return result;
}

TEST_CASE("tape never appends another record after a short write",
          "[unit][tape]") {
    auto const count = GENERATE(0, 512, 4095);
    Injection injection;
    Device device(target_fd);
    write_result = count;
    std::array<std::byte, 4096> record{};
    REQUIRE_THROWS_AS(device.write_record(record.data(), record.size()),
                      mt::Error);
    REQUIRE(write_calls == 1);
}
TEST_CASE("tape retries only an interrupted write with no transferred bytes",
          "[unit][tape]") {
    Injection injection;
    Device device(target_fd);
    interrupt_first = true;
    std::array<std::byte, 4096> record{};
    REQUIRE_NOTHROW(device.write_record(record.data(), record.size()));
    REQUIRE(write_calls == 2);
}
TEST_CASE("tape preserves ENOSPC for volume handling", "[unit][tape]") {
    Injection injection;
    Device device(target_fd);
    write_result = -1;
    write_error = ENOSPC;
    std::array<std::byte, 4096> record{};
    try {
        device.write_record(record.data(), record.size());
        FAIL("expected ENOSPC");
    } catch (const mt::Error &error) {
        REQUIRE(error.error_code() == ENOSPC);
    }
    REQUIRE(write_calls == 1);
}
TEST_CASE("tape surfaces close failures without retrying released descriptors",
          "[unit][tape]") {
    Injection injection;
    {
        Device device(target_fd);
        fail_close = true;
        REQUIRE_THROWS_AS(device.close(), mt::Error);
        REQUIRE(device.fd() == -1);
        REQUIRE_NOTHROW(device.close());
    }
    REQUIRE(close_calls == 1);
}

TEST_CASE("spool writer drops a partial record and reports ENOSPC like EOT",
          "[unit][tape]") {
    neotape::test::TemporaryDirectory temporary;
    auto const record = frame_record();
    Injection injection;
    {
        mt::SpoolTapeWriter writer(temporary.path());
        target_fd = writer.fd();
        REQUIRE_NOTHROW(writer.write_record(record.data(), record.size()));
        // Disk full in the middle of the second record.
        write_calls = 0;
        partial_first = 100;
        write_result = -1;
        write_error = ENOSPC;
        try {
            writer.write_record(record.data(), record.size());
            FAIL("expected ENOSPC");
        } catch (const mt::Error &error) {
            REQUIRE(error.error_code() == ENOSPC);
        }
        auto const pending = temporary.path() / "NT000000.TMP";
        REQUIRE(std::filesystem::file_size(pending) == record.size());
        target_fd = -1;
    }
    // The acknowledged record is committed as a tape file; the partial one
    // never reaches the medium.
    auto const committed = temporary.path() / "NT000000.NTS";
    REQUIRE(std::filesystem::file_size(committed) == record.size());
    REQUIRE_FALSE(std::filesystem::exists(temporary.path() / "NT000000.TMP"));
}

TEST_CASE("tape flush errors leave the just-written record unacknowledged",
          "[unit][tape]") {
    struct DeferredFailure : mt::TapeDevice {
        DeferredFailure() : TapeDevice(-1, "deferred-error-tape") {}
        int writes = 0, status_calls = 0;
        void write_record(const void *, std::size_t) override { ++writes; }
        mt::Status status() override {
            if (++status_calls == 2)
                throw mt::Error("deferred-error-tape", "status flush", ENOSPC);
            return mt::Status(0, 0, 0, 0, 0, 0, 0);
        }
    } device;
    neotape::RecordSink sink(&device);
    std::array<std::byte, 4096> record{};
    // A success return would let the session ACK data whose flush failed.
    REQUIRE_THROWS_AS(sink.write(record), mt::Error);
    REQUIRE(device.writes == 1);
}

TEST_CASE("tape requests variable block mode and backward spacing ioctls",
          "[unit][tape]") {
    struct Recorder : mt::TapeDevice {
        Recorder() : TapeDevice(-1, "recording-tape") {}
        std::vector<std::pair<int, int>> operations;
        void do_mtop(int op, int count) override {
            operations.emplace_back(op, count);
        }
    } device;
    device.set_variable_block_mode();
    device.space_back_filemarks(1);
    device.space_back_records(1);
    // <linux/mtio.h>: MTSETBLK=20, MTBSF=2, MTBSR=4.
    REQUIRE(device.operations ==
            std::vector<std::pair<int, int>>{{20, 0}, {2, 1}, {4, 1}});
}

TEST_CASE("write_volume discards a slice boundary that comes before the "
          "position check",
          "[unit][tape][resume]") {
    // Records every write and positioning request that reaches the medium.
    struct RecordingTape : mt::TapeDevice {
        RecordingTape() : TapeDevice(-1, "recording-tape") {}
        std::vector<int> operations;
        size_t records = 0;
        void write_record(const void *, std::size_t) override { ++records; }
        void do_mtop(int op, int) override { operations.push_back(op); }
        mt::Status status() override {
            return mt::Status(0, 0, 0, mt::GMT_ONLINE, 0, 3, 0);
        }
    } device;
    neotape::RecordSink sink(&device);

    int fds[2];
    REQUIRE(::socketpair(AF_UNIX, SOCK_STREAM, 0, fds) == 0);
    // A writer that waits for more input fails at this deadline instead of
    // blocking the test run.
    timeval const deadline{.tv_sec = 10, .tv_usec = 0};
    for (int fd : fds)
        REQUIRE(::setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &deadline,
                             sizeof deadline) == 0);

    // The source sends one item for each credit: a slice boundary, then a
    // frame. It closes after the ACK for the frame.
    std::string const uuid = "00000000-0000-4000-8000-000000000666";
    bool second_credit = false, acked = false;
    std::thread source([&, fd = fds[1]] {
        using neotape::tcp::MessageType;
        try {
            if (!neotape::tcp::read_message(fd))
                return;
            neotape::tcp::write_message(fd, {MessageType::tape_eof, {}});
            // The writer gives credit again only if the discarded item used
            // its credit.
            auto const credit = neotape::tcp::read_message(fd);
            second_credit = credit && credit->type == MessageType::next_frame;
            neotape::tcp::write_message(
                fd, {MessageType::frame_record, make_frame(uuid, 1, 1, 2, 0)});
            while (auto message = neotape::tcp::read_message(fd)) {
                if (message->type == MessageType::ack_frame) {
                    acked = true;
                    break;
                }
            }
        } catch (const std::exception &) {
            // The flags record how far the source came.
        }
        ::shutdown(fd, SHUT_RDWR);
    });

    size_t records_at_check = 1;
    bool filemark_before_check = true;
    try {
        neotape::write_volume(fds[0], sink, {}, 1 << 20,
                              [&](const neotape::FrameHeader &) {
                                  records_at_check = device.records;
                                  filemark_before_check =
                                      !device.operations.empty();
                              });
    } catch (const std::exception &) {
        // The source closed after one frame, so the volume has no end.
    }
    ::shutdown(fds[0], SHUT_RDWR);
    source.join();
    ::close(fds[0]);
    ::close(fds[1]);

    REQUIRE(second_credit);
    REQUIRE(records_at_check == 0);
    REQUIRE_FALSE(filemark_before_check);
    REQUIRE(acked);
    REQUIRE(device.records == 1);
    // The slice boundary did not become a filemark at any time.
    REQUIRE(device.operations.empty());
}

TEST_CASE("write_volume reads until the source closes after its last ACK",
          "[unit][tape][socket]") {
    // Reports end of tape after one record, so the first frame fills the
    // volume.
    struct OneRecordTape : mt::TapeDevice {
        OneRecordTape() : TapeDevice(-1, "one-record-tape") {}
        size_t records = 0;
        void write_record(const void *, std::size_t) override { ++records; }
        void do_mtop(int, int) override {}
        mt::Status status() override {
            return mt::Status(
                0, 0, 0, mt::GMT_ONLINE | (records > 0 ? mt::GMT_EOT : 0), 0, 0,
                0);
        }
    } device;
    neotape::RecordSink sink(&device);

    int fds[2];
    REQUIRE(::socketpair(AF_UNIX, SOCK_STREAM, 0, fds) == 0);
    timeval const deadline{.tv_sec = 10, .tv_usec = 0};
    for (int fd : fds)
        REQUIRE(::setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &deadline,
                             sizeof deadline) == 0);
    int send_buffer = 0;
    socklen_t length = sizeof send_buffer;
    REQUIRE(::getsockopt(fds[1], SOL_SOCKET, SO_SNDBUF, &send_buffer,
                         &length) == 0);

    std::string const uuid = "00000000-0000-4000-8000-000000000777";
    auto const first = make_frame(uuid, 1, 0, 0, 0);
    auto const later = make_frame(uuid, 1, 0, 1, 0);
    // More than the socket holds: the source can send all of it only while
    // the writer reads.
    size_t const in_flight = 4 * static_cast<size_t>(send_buffer);

    int acks = 0;
    bool saw_half_close = false, sent_in_flight = false;
    std::thread source([&, fd = fds[1]] {
        using neotape::tcp::MessageType;
        try {
            if (!neotape::tcp::read_message(fd))
                return;
            neotape::tcp::write_message(fd,
                                        {MessageType::frame_record, first});
            // End of file here is the half-close of the writer. A timeout
            // throws instead.
            while (auto message = neotape::tcp::read_message(fd)) {
                if (message->type == MessageType::ack_frame)
                    ++acks;
            }
            saw_half_close = true;
            for (size_t sent = 0; sent < in_flight; sent += later.size())
                neotape::tcp::write_message(fd,
                                            {MessageType::frame_record, later});
            sent_in_flight = true;
        } catch (const std::exception &) {
            // The flags record how far the source came.
        }
        ::shutdown(fd, SHUT_RDWR);
    });

    neotape::WriteResult result{};
    bool threw = false;
    try {
        result = neotape::write_volume(fds[0], sink, {}, 1 << 20);
    } catch (const std::exception &) {
        threw = true;
    }
    // The writer end stays open here: closing it would give the source the
    // end of file that only the half-close may give. If the writer returned
    // early, the source ends at its read deadline.
    source.join();
    ::close(fds[0]);
    ::close(fds[1]);

    REQUIRE_FALSE(threw);
    REQUIRE(result.status == neotape::WriteStatus::volume_full);
    REQUIRE(device.records == 1);
    REQUIRE(acks == 1);
    REQUIRE(saw_half_close);
    REQUIRE(sent_in_flight);
}

TEST_CASE("write_volume rejects an item that it did not request",
          "[unit][tape][socket]") {
    // Holds each record until a permit arrives. A record in the hold is not
    // complete, so the writer gives no credit for the next item. Without a
    // permit the hold ends at a deadline, so that a failed run does not
    // block.
    struct HeldTape : mt::TapeDevice {
        HeldTape() : TapeDevice(-1, "held-tape") {}
        std::mutex mutex;
        std::condition_variable changed;
        int permits = 0;
        size_t records = 0;
        void write_record(const void *, std::size_t) override {
            std::unique_lock lock(mutex);
            changed.wait_for(lock, std::chrono::seconds(10),
                             [&] { return permits > 0; });
            if (permits > 0)
                --permits;
            ++records;
        }
        void permit() {
            {
                std::scoped_lock lock(mutex);
                ++permits;
            }
            changed.notify_all();
        }
        void do_mtop(int, int) override {}
        mt::Status status() override {
            return mt::Status(0, 0, 0, mt::GMT_ONLINE, 0, 0, 0);
        }
    } device;
    neotape::RecordSink sink(&device);

    int fds[2];
    REQUIRE(::socketpair(AF_UNIX, SOCK_STREAM, 0, fds) == 0);
    timeval const deadline{.tv_sec = 10, .tv_usec = 0};
    for (int fd : fds)
        REQUIRE(::setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &deadline,
                             sizeof deadline) == 0);

    // The output buffer holds one 4 KiB record, so the writer has one frame
    // in flight at most. The source sends three frames for the first
    // credit. The tape gets one permit: the writer can complete one record
    // and give one more credit. The third frame has no credit in any order
    // of the threads, so the result does not depend on the time of the
    // permit.
    std::string const uuid = "00000000-0000-4000-8000-000000000888";
    constexpr size_t block_size = 4096;
    constexpr uint64_t sent_frames = 3;
    std::thread source([&, fd = fds[1]] {
        using neotape::tcp::MessageType;
        try {
            if (!neotape::tcp::read_message(fd))
                return;
            // The frames are in sequence, so only the credit rule can
            // refuse one.
            for (uint64_t g = 0; g < sent_frames; ++g)
                neotape::tcp::write_message(
                    fd, {MessageType::frame_record,
                         make_frame(uuid, 1, 0, g, 0,
                                    neotape::ChannelType::CH_CONTENT, g)});
            // The time of the permit changes only the duration of the
            // test. The writer has no visible reaction when it refuses a
            // frame, and it then waits for the record in the hold. A late
            // permit lets the writer refuse the second frame first, and
            // the test ends at once. After an early permit the writer
            // accepts the second frame and refuses the third frame, and
            // the test ends at the deadline of the hold. So the permit
            // comes 50 ms after the writer took the second frame from the
            // socket.
            auto const limit = std::chrono::steady_clock::now() +
                               std::chrono::seconds(10);
            int unread = 0;
            while (::ioctl(fds[0], FIONREAD, &unread) == 0 &&
                   static_cast<size_t>(unread) >= 2 * block_size &&
                   std::chrono::steady_clock::now() < limit)
                std::this_thread::sleep_for(std::chrono::milliseconds(1));
            std::this_thread::sleep_for(std::chrono::milliseconds(50));
            device.permit();
            while (neotape::tcp::read_message(fd)) {
            }
        } catch (const std::exception &) {
            // The writer closed or the deadline passed.
        }
    });

    bool threw = false;
    try {
        neotape::write_volume(fds[0], sink, {}, block_size);
    } catch (const std::exception &) {
        threw = true;
    }
    ::shutdown(fds[0], SHUT_RDWR);
    source.join();
    ::close(fds[0]);
    ::close(fds[1]);

    REQUIRE(threw);
    REQUIRE(device.records >= 1);
    REQUIRE(device.records < sent_frames);
}

TEST_CASE("verify_spool_resume_position accepts a spool that holds only an "
          "empty first tape file",
          "[unit][spool][resume]") {
    // A writer that does not resume and gets a slice boundary as the first
    // item of a volume leaves an empty NT000000.NTS.
    neotape::test::TemporaryDirectory temporary;
    { std::ofstream empty(temporary.path() / "NT000000.NTS"); }
    REQUIRE(std::filesystem::file_size(temporary.path() / "NT000000.NTS") ==
            0);

    neotape::FrameHeader first;
    first.archive_uuid = "00000000-0000-4000-8000-000000000556";
    first.slice_seq_num = 1;
    first.global_frame_seq_num = 2;

    SECTION("a continuation volume can start there") {
        first.volume_seq_num = 2;
        REQUIRE_NOTHROW(
            neotape::verify_spool_resume_position(temporary.path(), first));
    }
    SECTION("volume 1 cannot start with a later slice") {
        first.volume_seq_num = 1;
        REQUIRE_THROWS(
            neotape::verify_spool_resume_position(temporary.path(), first));
    }
    SECTION("an empty file that is not the first tape file is refused") {
        first.volume_seq_num = 2;
        std::filesystem::rename(temporary.path() / "NT000000.NTS",
                                temporary.path() / "NT000001.NTS");
        REQUIRE_THROWS(
            neotape::verify_spool_resume_position(temporary.path(), first));
    }
}

TEST_CASE("verify_tape_resume_position validates preceding slice and restores "
          "tape position",
          "[unit][tape][resume]") {
    struct SimulatedTape : mt::TapeDevice {
        SimulatedTape() : TapeDevice(-1, "simulated-tape") {}
        // files[i] is the list of records before filemark i.
        std::vector<std::vector<std::vector<std::byte>>> files;
        size_t fileno = 0;
        size_t blkno = 0;
        // Number of coming read_record calls that fail with EIO.
        int read_failures = 0;
        // Number of coming MTFSF commands that fail with EIO.
        int forward_failures = 0;
        // A drive that does not report the tape file number gives -1.
        bool reports_fileno = true;

        void add_file(std::vector<std::vector<std::byte>> records) {
            files.push_back(std::move(records));
        }

        void write_record(const void *data, std::size_t size) override {
            while (files.size() <= fileno) {
                files.emplace_back();
            }
            if (blkno < files[fileno].size()) {
                files.resize(fileno + 1);
                files[fileno].resize(blkno);
            }
            auto const *bytes = static_cast<const std::byte *>(data);
            files[fileno].emplace_back(bytes, bytes + size);
            ++blkno;
        }

        mt::MediaRecord read_record() override {
            if (read_failures > 0) {
                --read_failures;
                throw mt::Error(device_path(), "read", EIO);
            }
            if (fileno >= files.size()) {
                return {mt::RecordEvent::end, {}, fileno, device_path()};
            }
            if (blkno >= files[fileno].size()) {
                size_t const ended = fileno++;
                blkno = 0;
                return {mt::RecordEvent::filemark, {}, ended, device_path()};
            }
            return {mt::RecordEvent::record, files[fileno][blkno++], fileno,
                    device_path()};
        }

        void do_mtop(int op, int count) override {
            switch (op) {
            case mt::MTREW:
                fileno = 0;
                blkno = 0;
                return;
            case mt::MTFSF:
                if (forward_failures > 0) {
                    --forward_failures;
                    throw mt::Error(device_path(), "MTFSF", EIO);
                }
                if (fileno + static_cast<size_t>(count) > files.size()) {
                    throw mt::Error(device_path(), "MTFSF", EIO);
                }
                fileno += static_cast<size_t>(count);
                blkno = 0;
                return;
            case mt::MTBSF:
                if (fileno < static_cast<size_t>(count)) {
                    throw mt::Error(device_path(), "MTBSF", EIO);
                }
                fileno -= static_cast<size_t>(count);
                blkno = files[fileno].size();
                return;
            case mt::MTFSR:
                if (fileno >= files.size() ||
                    blkno + static_cast<size_t>(count) > files[fileno].size()) {
                    throw mt::Error(device_path(), "MTFSR", EIO);
                }
                blkno += static_cast<size_t>(count);
                return;
            case mt::MTBSR:
                if (fileno < files.size() &&
                    blkno >= static_cast<size_t>(count)) {
                    blkno -= static_cast<size_t>(count);
                    return;
                }
                // A filemark stops the command. The Linux st driver then
                // reports the tape file before that filemark (st.c: on
                // SENSE_FMK, drv_file--).
                if (fileno > 0) {
                    --fileno;
                    blkno = files[fileno].size();
                }
                throw mt::Error(device_path(), "MTBSR", EIO);
            case mt::MTWEOF:
                if (blkno != files[fileno].size()) {
                    throw mt::Error(device_path(), "MTWEOF", EIO);
                }
                ++fileno;
                blkno = 0;
                return;
            default:
                throw mt::Error(device_path(), "mtop", ENOTSUP);
            }
        }

        mt::Status status() override {
            long gstat = mt::GMT_ONLINE;
            if (fileno == 0 && blkno == 0) {
                gstat |= mt::GMT_BOT;
            }
            if (fileno >= files.size() && blkno == 0) {
                gstat |= mt::GMT_EOD;
            }
            return mt::Status(0, 0, 0, gstat, 0,
                              reports_fileno ? static_cast<int>(fileno) : -1,
                              static_cast<int>(blkno));
        }
    };

    std::string const uuid = "00000000-0000-4000-8000-000000000555";
    std::string const other_uuid = "00000000-0000-4000-8000-000000000999";
    constexpr uint64_t end_flag = neotape::frame_flag_end;

    // One tape record that starts with a POSIX ustar header block, built
    // from the header layout in POSIX.1 (name at 0, checksum at 148, magic
    // "ustar\0" and version "00" at 257), as a recovery bundle starts.
    auto make_bundle_record = [] {
        std::vector<std::byte> rec(8192, std::byte{0});
        auto put = [&](size_t offset, std::string_view text) {
            std::ranges::transform(text, rec.begin() + offset, [](char c) {
                return static_cast<std::byte>(c);
            });
        };
        put(0, "./PaxHeaders/README");
        put(100, "0000644");
        put(124, "00000000000");
        put(148, "        ");
        rec[156] = static_cast<std::byte>('x');
        put(257, std::string_view("ustar\0"
                                  "00",
                                  8));
        unsigned sum = 0;
        for (size_t i = 0; i < 512; ++i)
            sum += std::to_integer<unsigned>(rec[i]);
        char field[8];
        std::snprintf(field, sizeof field, "%06o", sum);
        put(148, std::string_view(field, 6));
        rec[154] = std::byte{0};
        rec[155] = static_cast<std::byte>(' ');
        return rec;
    };

    // The frame that the resumed run sends first: slice 1 starts at global
    // frame 2.
    auto resume_frame = [&](uint64_t volume) {
        neotape::FrameHeader h;
        h.archive_uuid = uuid;
        h.volume_seq_num = volume;
        h.slice_seq_num = 1;
        h.global_frame_seq_num = 2;
        return h;
    };
    auto const resume_slice1 = resume_frame(1);
    auto const resume_vol2 = resume_frame(2);

    auto require_at = [](const SimulatedTape &tape, size_t fileno) {
        REQUIRE(tape.fileno == fileno);
        REQUIRE(tape.blkno == 0);
    };

    // Tape file 0 holds slice 0, which `last` ends; the interrupted slice 1
    // is in tape file 1, and the tape is at the start of tape file 1.
    auto tape_after_slice0 = [&](SimulatedTape &tape,
                                 std::vector<std::byte> last) {
        tape.add_file({make_frame(uuid, 1, 0, 0, 0), std::move(last)});
        tape.add_file({make_frame(uuid, 1, 1, 2, 0)});
        tape.fileno = 1;
        tape.blkno = 0;
    };

    SECTION("accepts the position after the END frame of the previous slice") {
        SimulatedTape tape;
        tape_after_slice0(tape, make_frame(uuid, 1, 0, 1, end_flag));

        REQUIRE_NOTHROW(
            neotape::verify_tape_resume_position(tape, resume_slice1));
        require_at(tape, 1);
        // The resumed frame replaces the interrupted slice from its start.
        auto const replacement = make_frame(uuid, 1, 1, 2, end_flag);
        tape.write_record(replacement.data(), replacement.size());
        REQUIRE(tape.files[1].size() == 1);
    }

    // Each rejected layout differs from the accepted one above in one
    // property of the preceding frame. After a rejection the tape is back
    // at the position that the operator chose.
    SECTION("rejects a preceding frame of the wrong slice") {
        SimulatedTape tape;
        tape_after_slice0(tape, make_frame(uuid, 1, 1, 1, end_flag));
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_slice1));
        require_at(tape, 1);
    }
    SECTION("rejects a preceding frame without END") {
        SimulatedTape tape;
        tape_after_slice0(tape, make_frame(uuid, 1, 0, 1, 0));
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_slice1));
        require_at(tape, 1);
    }
    SECTION("rejects a gap in the global frame sequence") {
        SimulatedTape tape;
        tape_after_slice0(tape, make_frame(uuid, 1, 0, 0, end_flag));
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_slice1));
        require_at(tape, 1);
    }
    SECTION("rejects a preceding frame of another archive") {
        SimulatedTape tape;
        tape_after_slice0(tape, make_frame(other_uuid, 1, 0, 1, end_flag));
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_slice1));
        require_at(tape, 1);
    }
    SECTION("rejects a preceding frame that fails its hash") {
        SimulatedTape tape;
        auto damaged = make_frame(uuid, 1, 0, 1, end_flag);
        damaged[neotape::fixed_header_size] ^= std::byte{0x01};
        tape_after_slice0(tape, std::move(damaged));
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_slice1));
        require_at(tape, 1);
    }
    SECTION("rejects a position inside a tape file") {
        SimulatedTape tape;
        tape_after_slice0(tape, make_frame(uuid, 1, 0, 1, end_flag));
        tape.blkno = 1;
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_slice1));
        // Nothing moved: the position was refused before any inspection.
        REQUIRE(tape.fileno == 1);
        REQUIRE(tape.blkno == 1);
    }

    SECTION("returns to the chosen position when the inspection fails") {
        SimulatedTape tape;
        tape_after_slice0(tape, make_frame(uuid, 1, 0, 1, end_flag));
        tape.read_failures = 1;
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_slice1));
        require_at(tape, 1);
    }
    SECTION("a failed return does not tell the operator to use --force") {
        SimulatedTape tape;
        tape_after_slice0(tape, make_frame(uuid, 1, 0, 1, end_flag));
        // The check reads a record in tape file 0. The MTFSF that returns
        // to tape file 1 then fails, and the tape stays in tape file 0.
        tape.forward_failures = 1;
        std::string message;
        try {
            neotape::verify_tape_resume_position(tape, resume_slice1);
        } catch (const std::exception &error) {
            message = error.what();
        }
        REQUIRE(tape.fileno == 0);
        REQUIRE_FALSE(message.empty());
        // With --force the writer would write at this wrong position.
        REQUIRE(message.find("to override") == std::string::npos);
    }
    SECTION("rejects a drive that does not report the tape file number") {
        SimulatedTape tape;
        tape_after_slice0(tape, make_frame(uuid, 1, 0, 1, end_flag));
        tape.reports_fileno = false;
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_slice1));
        // Nothing moved: without the number there is no way back.
        REQUIRE(tape.fileno == 1);
        REQUIRE(tape.blkno == 0);
    }
    SECTION("returns across two filemarks when the preceding file is empty") {
        SimulatedTape tape;
        tape.add_file({make_frame(uuid, 1, 0, 0, 0),
                       make_frame(uuid, 1, 0, 1, end_flag)});
        tape.add_file({});
        tape.add_file({make_frame(uuid, 1, 1, 2, 0)});
        tape.fileno = 2;
        tape.blkno = 0;
        // MTBSR stops at the filemark before the empty file and leaves the
        // tape in tape file 0.
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_slice1));
        require_at(tape, 2);
    }

    SECTION("at BOT, volume 1 cannot start with a later slice") {
        SimulatedTape tape;
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_slice1));
        require_at(tape, 0);
    }
    SECTION("at BOT, accepts a blank continuation volume") {
        SimulatedTape tape;
        REQUIRE_NOTHROW(
            neotape::verify_tape_resume_position(tape, resume_vol2));
        require_at(tape, 0);
    }
    SECTION("at BOT, accepts the interrupted copy of the resumed slice") {
        SimulatedTape tape;
        tape.add_file({make_frame(uuid, 2, 1, 2, 0)});
        REQUIRE_NOTHROW(
            neotape::verify_tape_resume_position(tape, resume_vol2));
        require_at(tape, 0);
    }
    // A writer that does not resume and gets a slice boundary as the first
    // item of a volume writes a filemark at BOT. The volume then starts with an empty tape
    // file, and its first slice is in tape file 1.
    SECTION("at BOT, accepts an empty tape file before the interrupted "
            "copy") {
        SimulatedTape tape;
        tape.add_file({});
        tape.add_file({make_frame(uuid, 2, 1, 2, 0)});
        REQUIRE_NOTHROW(
            neotape::verify_tape_resume_position(tape, resume_vol2));
        require_at(tape, 0);
    }
    SECTION("at BOT, rejects two empty tape files") {
        SimulatedTape tape;
        tape.add_file({});
        tape.add_file({});
        tape.add_file({make_frame(uuid, 2, 1, 2, 0)});
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_vol2));
        require_at(tape, 0);
    }
    SECTION("after an empty first tape file, accepts the interrupted copy") {
        SimulatedTape tape;
        tape.add_file({});
        tape.add_file({make_frame(uuid, 2, 1, 2, 0)});
        tape.fileno = 1;
        REQUIRE_NOTHROW(
            neotape::verify_tape_resume_position(tape, resume_vol2));
        require_at(tape, 1);
    }
    SECTION("after an empty first tape file, accepts a blank medium") {
        SimulatedTape tape;
        tape.add_file({});
        tape.fileno = 1;
        REQUIRE_NOTHROW(
            neotape::verify_tape_resume_position(tape, resume_vol2));
        require_at(tape, 1);
    }
    SECTION("after an empty first tape file, rejects an earlier frame") {
        SimulatedTape tape;
        tape.add_file({});
        tape.add_file({make_frame(uuid, 2, 0, 1, end_flag)});
        tape.fileno = 1;
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_vol2));
        require_at(tape, 1);
    }
    SECTION("after an empty first tape file, volume 1 cannot start with a "
            "later slice") {
        SimulatedTape tape;
        tape.add_file({});
        tape.fileno = 1;
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_slice1));
        require_at(tape, 1);
    }
    SECTION("after a recovery bundle and an empty tape file, accepts the "
            "interrupted copy") {
        size_t const position = GENERATE(size_t{1}, size_t{2});
        SimulatedTape tape;
        tape.add_file({make_bundle_record()});
        tape.add_file({});
        tape.add_file({make_frame(uuid, 2, 1, 2, 0)});
        tape.fileno = position;
        REQUIRE_NOTHROW(
            neotape::verify_tape_resume_position(tape, resume_vol2));
        require_at(tape, position);
    }
    SECTION("at BOT, rejects a first frame that fails its hash") {
        SimulatedTape tape;
        auto damaged = make_frame(uuid, 2, 1, 2, 0);
        damaged[neotape::fixed_header_size] ^= std::byte{0x01};
        tape.add_file({std::move(damaged)});
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_vol2));
        require_at(tape, 0);
    }
    SECTION("at BOT, rejects a volume that starts with an earlier frame") {
        // The volume starts with the end of slice 0. Writing slice 1 at BOT
        // would destroy it.
        SimulatedTape tape;
        tape.add_file({make_frame(uuid, 2, 0, 1, end_flag)});
        tape.add_file({make_frame(uuid, 2, 1, 2, 0)});
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_vol2));
        require_at(tape, 0);
    }
    SECTION("at BOT, rejects a volume of another archive") {
        SimulatedTape tape;
        tape.add_file({make_frame(other_uuid, 2, 1, 2, 0)});
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_vol2));
        require_at(tape, 0);
    }
    SECTION("at BOT, rejects a volume that starts with a recovery bundle") {
        SimulatedTape tape;
        tape.add_file({make_bundle_record()});
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_vol2));
        require_at(tape, 0);
    }

    // The position after a recovery bundle in the first tape file follows
    // the rules of BOT.
    SECTION("after a recovery bundle, accepts a blank continuation volume") {
        SimulatedTape tape;
        tape.add_file({make_bundle_record(),
                       std::vector<std::byte>(8192, std::byte{0})});
        tape.fileno = 1;
        REQUIRE_NOTHROW(
            neotape::verify_tape_resume_position(tape, resume_vol2));
        require_at(tape, 1);
    }
    SECTION("after a recovery bundle, accepts the interrupted copy of the "
            "resumed slice") {
        SimulatedTape tape;
        tape.add_file({make_bundle_record()});
        tape.add_file({make_frame(uuid, 2, 1, 2, 0)});
        tape.fileno = 1;
        REQUIRE_NOTHROW(
            neotape::verify_tape_resume_position(tape, resume_vol2));
        require_at(tape, 1);
    }
    SECTION("after a recovery bundle, rejects an earlier frame") {
        SimulatedTape tape;
        tape.add_file({make_bundle_record()});
        tape.add_file({make_frame(uuid, 2, 0, 1, end_flag)});
        tape.fileno = 1;
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_vol2));
        require_at(tape, 1);
    }
    SECTION("after a recovery bundle, volume 1 cannot start with a later "
            "slice") {
        SimulatedTape tape;
        tape.add_file({make_bundle_record()});
        tape.fileno = 1;
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_slice1));
        require_at(tape, 1);
    }
    SECTION("a first tape file without a pax header is not a recovery "
            "bundle") {
        SimulatedTape tape;
        tape.add_file({std::vector<std::byte>(8192, std::byte{0x41})});
        tape.fileno = 1;
        REQUIRE_THROWS(
            neotape::verify_tape_resume_position(tape, resume_vol2));
        require_at(tape, 1);
    }

    SECTION("accepts a foreign tape file before slice 0") {
        SimulatedTape tape;
        tape.add_file({std::vector<std::byte>(4096, std::byte{0x41})});
        tape.fileno = 1;
        tape.blkno = 0;

        neotape::FrameHeader slice0;
        slice0.archive_uuid = uuid;
        slice0.volume_seq_num = 1;
        slice0.slice_seq_num = 0;
        slice0.global_frame_seq_num = 0;
        REQUIRE_NOTHROW(neotape::verify_tape_resume_position(tape, slice0));
        require_at(tape, 1);
    }
}
