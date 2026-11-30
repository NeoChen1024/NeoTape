#include "neotape/format.hpp"
#include "neotape/tape.hpp"
#include "neotape/tape_ioctl.hpp"
#include "neotape/writer.hpp"
#include "support/temp_directory.hpp"
#include <algorithm>
#include <array>
#include <catch2/catch_test_macros.hpp>
#include <catch2/generators/catch_generators.hpp>
#include <cerrno>
#include <fcntl.h>
#include <filesystem>
#include <unistd.h>
#include <utility>
#include <vector>

namespace {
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

TEST_CASE("verify_tape_resume_position validates preceding slice and restores "
          "tape position",
          "[unit][tape][resume]") {
    struct SimulatedTape : mt::TapeDevice {
        SimulatedTape() : TapeDevice(-1, "simulated-tape") {}
        // files[i] is the list of records before filemark i.
        std::vector<std::vector<std::vector<std::byte>>> files;
        size_t fileno = 0;
        size_t blkno = 0;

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
                if (fileno >= files.size() ||
                    blkno < static_cast<size_t>(count)) {
                    throw mt::Error(device_path(), "MTBSR", EIO);
                }
                blkno -= static_cast<size_t>(count);
                return;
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
            return mt::Status(0, 0, 0, gstat, 0, static_cast<int>(fileno),
                              static_cast<int>(blkno));
        }
    };

    auto make_frame = [](const std::string &uuid, uint64_t vol, uint64_t slice,
                         uint64_t gseq, uint64_t flags,
                         neotape::ChannelType ch =
                             neotape::ChannelType::CH_CONTENT) {
        neotape::FrameHeader h;
        h.channel_type = ch;
        h.volume_block_size_kib = 4;
        h.archive_uuid = uuid;
        h.archive_label = "resume-guard";
        h.payload_kind = neotape::PayloadKind::PAX;
        h.volume_seq_num = vol;
        h.slice_seq_num = slice;
        h.global_frame_seq_num = gseq;
        h.channel_frame_seq_num = 0;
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
    };

    std::string const uuid = "00000000-0000-4000-8000-000000000555";
    std::string const other_uuid = "00000000-0000-4000-8000-000000000999";

    neotape::FrameHeader resume_slice1;
    resume_slice1.archive_uuid = uuid;
    resume_slice1.volume_seq_num = 1;
    resume_slice1.slice_seq_num = 1;
    resume_slice1.global_frame_seq_num = 2;

    SECTION("accepts valid slice 0 END boundary and restores cursor") {
        SimulatedTape tape;
        tape.add_file({make_frame(uuid, 1, 0, 0, 0),
                       make_frame(uuid, 1, 0, 1, neotape::frame_flag_end)});
        tape.add_file({make_frame(uuid, 1, 1, 2, 0)});
        tape.fileno = 1;
        tape.blkno = 0;

        REQUIRE_NOTHROW(
            neotape::verify_tape_resume_position(tape, resume_slice1));
        REQUIRE(tape.fileno == 1);
        REQUIRE(tape.blkno == 0);
        // Writing the resumed frame overwrites from tape file 1 blkno 0.
        auto const replacement = make_frame(uuid, 1, 1, 2, neotape::frame_flag_end);
        tape.write_record(replacement.data(), replacement.size());
        REQUIRE(tape.files[1].size() == 1);
    }

    SECTION("rejects mid-file position, wrong slice, missing END, seq gap, and wrong UUID") {
        SimulatedTape tape;
        tape.add_file({make_frame(uuid, 1, 0, 1, neotape::frame_flag_end)});
        tape.fileno = 0;
        tape.blkno = 1;
        REQUIRE_THROWS(neotape::verify_tape_resume_position(tape, resume_slice1));

        tape.blkno = 0; // BOT on volume 1 for slice 1
        REQUIRE_THROWS(neotape::verify_tape_resume_position(tape, resume_slice1));

        neotape::FrameHeader resume_vol2 = resume_slice1;
        resume_vol2.volume_seq_num = 2;
        REQUIRE_NOTHROW(neotape::verify_tape_resume_position(tape, resume_vol2));

        // Partial slice 0 (no END)
        tape.files = {{make_frame(uuid, 1, 0, 1, 0)}};
        tape.fileno = 1;
        REQUIRE_THROWS(neotape::verify_tape_resume_position(tape, resume_slice1));

        // Wrong slice / seq gap / wrong UUID
        tape.files = {{make_frame(uuid, 1, 0, 0, neotape::frame_flag_end)}};
        REQUIRE_THROWS(neotape::verify_tape_resume_position(tape, resume_slice1));

        tape.files = {{make_frame(other_uuid, 1, 0, 1, neotape::frame_flag_end)}};
        REQUIRE_THROWS(neotape::verify_tape_resume_position(tape, resume_slice1));
    }

    SECTION("accepts foreign BOT recovery bundle before slice 0") {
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
    }
}
