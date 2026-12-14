#include "neotape/format.hpp"
#include "neotape/media.hpp"
#include "neotape/plan.hpp"
#include "support/temp_directory.hpp"
#include <catch2/catch_test_macros.hpp>
#include <catch2/generators/catch_generators.hpp>
#include <catch2/matchers/catch_matchers_string.hpp>
#include <cstdio>
#include <format>
#include <fstream>
#include <sstream>

namespace {
namespace fs = std::filesystem;
using neotape::test::TemporaryDirectory;
using namespace std::string_literals;

std::string frame_bytes() {
    neotape::FrameHeader header;
    header.channel_type = neotape::ChannelType::CH_CONTENT;
    header.volume_block_size_kib = 4;
    header.archive_uuid = "00000000-0000-4000-8000-000000000123";
    header.flags = neotape::frame_flag_end;
    auto serialized = neotape::serialize_frame_header(header);
    std::string record(4096, '\0');
    std::copy(serialized.begin(), serialized.end(), record.begin());
    return record;
}
} // namespace

TEST_CASE("spool reader preserves file boundaries and ignores a partial "
          "record at the end of a file",
          "[unit][media]") {
    TemporaryDirectory temporary;
    auto bytes = frame_bytes();
    // An interrupted write leaves part of a record: a cut body in one file,
    // a cut header in the next.
    std::ofstream(temporary.path() / "NT000002.NTS", std::ios::binary)
        << bytes << bytes << bytes.substr(0, 600);
    std::ofstream(temporary.path() / "NT000010.NTS", std::ios::binary)
        << bytes.substr(0, 300);
    neotape::RecordReader reader(
        {neotape::MediaLocator::spool, temporary.path().string()});
    for (int i = 0; i < 2; ++i) {
        auto record = reader.next();
        REQUIRE(record.event == neotape::RecordEvent::record);
        REQUIRE(record.file_num == 2);
        REQUIRE(record.record.size() == bytes.size());
    }
    auto mark = reader.next();
    REQUIRE(mark.event == neotape::RecordEvent::filemark);
    REQUIRE(mark.file_num == 2);
    mark = reader.next();
    REQUIRE(mark.event == neotape::RecordEvent::filemark);
    REQUIRE(mark.file_num == 10);
    REQUIRE(reader.next().event == neotape::RecordEvent::end);
}

TEST_CASE("first-record scan skips an unreadable spool tail", "[unit][media]") {
    TemporaryDirectory temporary;
    auto bytes = frame_bytes();
    std::ofstream(temporary.path() / "NT000000.NTS", std::ios::binary)
        << bytes << "damaged tail";
    std::ofstream(temporary.path() / "NT000001.NTS", std::ios::binary) << bytes;
    neotape::RecordReader reader(
        {neotape::MediaLocator::spool, temporary.path().string()});
    REQUIRE(reader.next().event == neotape::RecordEvent::record);
    reader.skip_file();
    auto record = reader.next();
    REQUIRE(record.event == neotape::RecordEvent::record);
    REQUIRE(record.file_num == 1);
    REQUIRE(reader.next().event == neotape::RecordEvent::filemark);
    REQUIRE(reader.next().event == neotape::RecordEvent::end);
}

TEST_CASE("plan reader consumes opaque records incrementally and rejects a "
          "torn trailer",
          "[unit][plan]") {
    TemporaryDirectory temporary;
    auto path = temporary.path() / "plan";
    std::string record =
        "/0/0/f//0644/0/0/0/0/root/0/root///dir/opaque-\x82\xe7\nfile";
    {
        std::ofstream output(path, std::ios::binary);
        output << record << '\0' << '\n' << "/chdir/incomplete";
    }
    neotape::PlanReader reader(path);
    auto first = reader.next();
    REQUIRE(first.has_value());
    REQUIRE(first->entry.has_value());
    REQUIRE(first->entry->path == "dir/opaque-\x82\xe7\nfile");
    REQUIRE(first->entry->mode == 0644);
    REQUIRE_THROWS(reader.next());
}

TEST_CASE("spool rejects duplicate numeric file numbers before playback",
          "[unit][media]") {
    TemporaryDirectory temporary;
    std::ofstream(temporary.path() / "NT000001.NTS") << frame_bytes();
    std::ofstream(temporary.path() / "NT1.NTS") << frame_bytes();
    REQUIRE_THROWS(neotape::RecordReader(
        {neotape::MediaLocator::spool, temporary.path().string()}));
}

TEST_CASE(
    "plan reader checks signed epochs and rejects invalid numeric domains",
    "[unit][plan]") {
    auto const mtime = GENERATE(std::string("-9223372036854775808"),
                                std::string("9223372036854775807"));
    TemporaryDirectory temporary;
    auto path = temporary.path() / "plan";
    std::ofstream(path, std::ios::binary)
        << "/0/0/f//0644/0/" << mtime << "//0//0////file" << '\0' << '\n';
    neotape::PlanReader reader(path);
    auto rec = reader.next();
    REQUIRE(rec->entry->mtime.has_value());
    REQUIRE(std::to_string(rec->entry->mtime->sec) == mtime);
    REQUIRE(rec->entry->mtime->nsec == 0);
}

TEST_CASE("plan reader rejects overflow negative IDs and unknown kinds",
          "[unit][plan]") {
    auto const record = GENERATE(
        "/0/0/f//0644/0/9223372036854775808//0//0////file",
        "/0/0/f//0644/0/0//4294967296//0////file",
        "/0/0/f//0644/0/0//-1//0////file",
        "/0/0/f//0644/18446744073709551616/0//0//0////file",
        "/0/0/x//0644/0/0//0//0////file",
        "/0/1/f//0644/0/0//0//0////file",
        "/0/0/f//10000/0///0//0////file",
        "/0/0/f//0644/0/0.123//0//0////file",
        "/0/0/l//0777/0///0//0////link",
        "/0/0/l/l/0777/5///0//0////link",
        "/0/0/f/d/0644/0///0//0////file",
        "/0/0/c//0600/0///0//0////char");
    TemporaryDirectory temporary;
    auto path = temporary.path() / "plan";
    std::ofstream(path, std::ios::binary) << record << '\0' << '\n';
    neotape::PlanReader reader(path);
    REQUIRE_THROWS(reader.next());
}

TEST_CASE("plan v2 codec encodes and validates sub-entries and hardlinks",
          "[unit][plan]") {
    TemporaryDirectory temporary;
    auto path = temporary.path() / "plan";

    neotape::PlannedEntry dir;
    dir.slice = 0;
    dir.file_num = 0;
    dir.kind = 'd';
    dir.mode = 02755;
    dir.size = 0;
    dir.mtime = neotape::PlanTimestamp{1718400000, 0};
    dir.uid = 1000;
    dir.uname = "alice";
    dir.path = "dir";
    dir.acl_access_text = "user::rwx,group::r-x,other::r-x";
    dir.acl_default_text = "user::rwx,group::r-x,other::r-x";

    neotape::PlannedEntry file;
    file.slice = 0;
    file.file_num = 1;
    file.kind = 'f';
    file.mode = 0644;
    file.size = 1234;
    file.mtime = neotape::PlanTimestamp{1718400000, 500000000};
    file.atime = neotape::PlanTimestamp{0, 0};
    file.uid = 1000;
    file.uname = "alice";
    file.gid = 1000;
    file.gname = "staff";
    file.blake3_hex = std::string(64, 'a');
    file.path = "dir/main.c";
    file.fflags_text = "nodump";
    file.xattrs = {{"user.z", std::string("1\0", 2)}, {"user.a", ""}};
    file.nlink = 2;

    neotape::PlannedEntry hlink;
    hlink.slice = 0;
    hlink.file_num = 2;
    hlink.kind = 'h';
    hlink.mode = 0644;
    hlink.size = 0;
    hlink.path = "dir/alias.c";
    hlink.link_target = "dir/main.c";

    neotape::PlannedEntry dev;
    dev.slice = 1;
    dev.file_num = 0;
    dev.kind = 'c';
    dev.mode = 0666;
    dev.size = 0;
    dev.rdev = neotape::PlanDeviceNumber{1, 3};
    dev.path = "null";

    {
        FILE *f = std::fopen(path.c_str(), "wb");
        REQUIRE(f != nullptr);
        neotape::write_plan_record(f, {"/tmp/src", std::nullopt});
        neotape::write_plan_record(f, {std::nullopt, dir});
        neotape::write_plan_record(f, {std::nullopt, file});
        neotape::write_plan_record(f, {std::nullopt, hlink});
        neotape::write_plan_record(f, {std::nullopt, dev});
        REQUIRE(std::fclose(f) == 0);
    }

    // Verify independent canonical wire representation (sorted xattr order,
    // canonical ext order 'kfx', mode 0644, omitted unset fields).
    std::ifstream raw(path, std::ios::binary);
    std::string raw_bytes((std::istreambuf_iterator<char>(raw)), {});
    std::string const expected_file_rec =
        std::string("/0/1/f/kfx/0644/1234/1718400000.500000000/0/1000/alice/"
                    "1000/staff//") +
        std::string(64, 'a') +
        "/dir/main.c\0\n"
        "/nlink/2\0\n"
        "/fflags/nodump\0\n"
        "/xattr/757365722e61:/757365722e7a:3100\0\n"s;
    REQUIRE(raw_bytes.find(expected_file_rec) != std::string::npos);

    neotape::PlanReader reader(path);
    auto r0 = reader.next();
    REQUIRE((r0 && r0->chdir_dir == "/tmp/src"));
    auto r1 = reader.next();
    REQUIRE((r1 && r1->entry && r1->entry->mode == 02755));
    REQUIRE_FALSE(r1->entry->gid.has_value());
    REQUIRE(r1->entry->nlink == 1);
    REQUIRE(r1->entry->acl_access_text == "user::rwx,group::r-x,other::r-x");
    REQUIRE(r1->entry->acl_default_text == "user::rwx,group::r-x,other::r-x");
    auto r2 = reader.next();
    REQUIRE((r2 && r2->entry));
    REQUIRE(r2->entry->mtime == neotape::PlanTimestamp{1718400000, 500000000});
    REQUIRE(r2->entry->atime == neotape::PlanTimestamp{0, 0});
    REQUIRE(r2->entry->nlink == 2);
    REQUIRE(r2->entry->xattrs.size() == 2);
    REQUIRE(r2->entry->xattrs[0].name == "user.a");
    REQUIRE(r2->entry->xattrs[0].value.empty());
    REQUIRE(r2->entry->xattrs[1].name == "user.z");
    REQUIRE(r2->entry->xattrs[1].value == std::string("1\0", 2));
    auto r3 = reader.next();
    REQUIRE((r3 && r3->entry && r3->entry->kind == 'h' &&
             r3->entry->link_target == "dir/main.c"));
    auto r4 = reader.next();
    REQUIRE((r4 && r4->entry && r4->entry->rdev == neotape::PlanDeviceNumber{1, 3}));
    REQUIRE_FALSE(reader.next().has_value());
}

TEST_CASE("plan reader rejects invalid ext order and xattr order",
          "[unit][plan]") {
    auto read_all = [](const std::string &content) {
        std::istringstream in(content);
        neotape::PlanReader reader(in, "mem");
        while (reader.next().has_value()) {
        }
    };
    // Each rejected input differs from the accepted one before it only in
    // the property under test, so the rejection cannot come from framing.
    // The `s` suffix keeps the embedded NUL bytes and takes the length from
    // the literal.

    // Ext flags in canonical order 'fx', then out of order 'xf'.
    REQUIRE_NOTHROW(read_all("/0/0/f/fx/0644/0///0//0////a\0\n"
                             "/fflags/nodump\0\n"
                             "/xattr/75:01\0\n"s));
    REQUIRE_THROWS(read_all("/0/0/f/xf/0644/0///0//0////a\0\n"
                            "/xattr/75:01\0\n"
                            "/fflags/nodump\0\n"s));

    // Ext flag 'x' with its sub-entry record, then without it.
    REQUIRE_NOTHROW(read_all("/0/0/f/x/0644/0///0//0////a\0\n"
                             "/xattr/75:01\0\n"s));
    REQUIRE_THROWS(read_all("/0/0/f/x/0644/0///0//0////a\0\n"s));

    // Xattr names in ascending byte order, then descending.
    REQUIRE_NOTHROW(read_all("/0/0/f/x/0644/0///0//0////a\0\n"
                             "/xattr/757365722e61:02/757365722e62:01\0\n"s));
    REQUIRE_THROWS(read_all("/0/0/f/x/0644/0///0//0////a\0\n"
                            "/xattr/757365722e62:01/757365722e61:02\0\n"s));
}

TEST_CASE("plan reader reads and validates the link count", "[unit][plan]") {
    auto read_all = [](const std::string &content) {
        std::istringstream in(content);
        neotape::PlanReader reader(in, "mem");
        std::vector<neotape::PlannedEntry> entries;
        while (auto record = reader.next()) {
            if (record->entry)
                entries.push_back(*record->entry);
        }
        return entries;
    };
    // The records are written by hand from docs/spec/09-plan-metadata.md.

    // A regular file with three links, and a symlink with two links whose
    // `/nlink/` record follows its `/link/` record.
    auto const entries = read_all("/0/0/f/k/0644/0///0//0////a\0\n"
                                  "/nlink/3\0\n"
                                  "/0/1/l/lk/0777/0///0//0////s\0\n"
                                  "/link/a\0\n"
                                  "/nlink/2\0\n"
                                  "/0/2/f//0644/0///0//0////b\0\n"s);
    REQUIRE(entries.size() == 3);
    REQUIRE(entries[0].nlink == 3);
    REQUIRE(entries[1].nlink == 2);
    REQUIRE(entries[1].link_target == "a");
    REQUIRE(entries[2].nlink == 1);

    // Each rejected input differs from an accepted one above only in the
    // property under test.
    // A count of 1 has no record.
    REQUIRE_THROWS(read_all("/0/0/f/k/0644/0///0//0////a\0\n"
                            "/nlink/1\0\n"s));
    // The count is a canonical decimal number.
    REQUIRE_THROWS(read_all("/0/0/f/k/0644/0///0//0////a\0\n"
                            "/nlink/03\0\n"s));
    REQUIRE_THROWS(read_all("/0/0/f/k/0644/0///0//0////a\0\n"
                            "/nlink/\0\n"s));
    // The flag needs its record.
    REQUIRE_THROWS(read_all("/0/0/f/k/0644/0///0//0////a\0\n"s));
    // `k` comes after `l`.
    REQUIRE_THROWS(read_all("/0/0/f//0644/0///0//0////a\0\n"
                            "/0/1/l/kl/0777/0///0//0////s\0\n"
                            "/nlink/2\0\n"
                            "/link/a\0\n"s));
    // A hardlink record and a directory have no link count.
    REQUIRE_NOTHROW(read_all("/0/0/f/k/0644/0///0//0////a\0\n"
                             "/nlink/2\0\n"
                             "/0/1/h/l/0644/0///0//0////b\0\n"
                             "/link/a\0\n"s));
    REQUIRE_THROWS(read_all("/0/0/f/k/0644/0///0//0////a\0\n"
                            "/nlink/2\0\n"
                            "/0/1/h/lk/0644/0///0//0////b\0\n"
                            "/link/a\0\n"
                            "/nlink/2\0\n"s));
    REQUIRE_NOTHROW(read_all("/0/0/d//0755/0///0//0////d\0\n"s));
    REQUIRE_THROWS(read_all("/0/0/d/k/0755/0///0//0////d\0\n"
                            "/nlink/2\0\n"s));
}

TEST_CASE("plan reader accepts a hardlink only to an earlier entry of the "
          "slice that has a link count",
          "[unit][plan]") {
    auto read_all = [](const std::string &content) {
        std::istringstream in(content);
        neotape::PlanReader reader(in, "mem");
        size_t entries = 0;
        while (auto record = reader.next())
            entries += record->entry.has_value();
        return entries;
    };
    // The records are written by hand from docs/spec/09-plan-metadata.md.
    // Each rejected input differs from the accepted one only in the property
    // under test.

    // Two hardlinks to one target, and a second target in the next slice.
    REQUIRE(read_all("/0/0/f/k/0644/0///0//0////a\0\n"
                     "/nlink/3\0\n"
                     "/0/1/h/l/0644/0///0//0////b\0\n"
                     "/link/a\0\n"
                     "/0/2/h/l/0644/0///0//0////c\0\n"
                     "/link/a\0\n"
                     "/1/0/f/k/0644/0///0//0////a\0\n"
                     "/nlink/3\0\n"
                     "/1/1/h/l/0644/0///0//0////d\0\n"
                     "/link/a\0\n"s) == 5);
    // The target has no link count.
    REQUIRE_THROWS(read_all("/0/0/f//0644/0///0//0////a\0\n"
                            "/0/1/h/l/0644/0///0//0////b\0\n"
                            "/link/a\0\n"s));
    // The target is in the previous slice.
    REQUIRE_THROWS(read_all("/0/0/f/k/0644/0///0//0////a\0\n"
                            "/nlink/3\0\n"
                            "/1/0/h/l/0644/0///0//0////b\0\n"
                            "/link/a\0\n"s));
    // The target comes after the hardlink.
    REQUIRE_THROWS(read_all("/0/0/h/l/0644/0///0//0////b\0\n"
                            "/link/a\0\n"
                            "/0/1/f/k/0644/0///0//0////a\0\n"
                            "/nlink/3\0\n"s));
    // The target is not an entry.
    REQUIRE_THROWS(read_all("/0/0/f/k/0644/0///0//0////a\0\n"
                            "/nlink/3\0\n"
                            "/0/1/h/l/0644/0///0//0////b\0\n"
                            "/link/x\0\n"s));
    // The target is another hardlink record.
    REQUIRE_THROWS(read_all("/0/0/f/k/0644/0///0//0////a\0\n"
                            "/nlink/3\0\n"
                            "/0/1/h/l/0644/0///0//0////b\0\n"
                            "/link/a\0\n"
                            "/0/2/h/l/0644/0///0//0////c\0\n"
                            "/link/b\0\n"s));
    // The target is a directory.
    REQUIRE_THROWS(read_all("/0/0/d//0755/0///0//0////a\0\n"
                            "/0/1/h/l/0644/0///0//0////b\0\n"
                            "/link/a\0\n"s));
}

TEST_CASE("plan reader limits the hardlink targets of one slice",
          "[unit][plan]") {
    // Each target has a path of 1 byte. The limit below is reached when
    // the reader holds two targets.
    uint64_t const limit = 2 * (neotape::plan_link_target_overhead + 1);
    auto target = [](int slice, int file, char name) {
        return std::format("/{}/{}/f/k/0644/0///0//0////{}", slice, file,
                           name) +
               "\0\n/nlink/2\0\n"s;
    };
    auto hardlink = [](int slice, int file, char name, char to) {
        return std::format("/{}/{}/h/l/0644/0///0//0////{}", slice, file,
                           name) +
               "\0\n"s + std::format("/link/{}", to) + "\0\n"s;
    };
    std::vector<uint64_t> unchecked;
    auto read_all = [&](const std::string &content, uint64_t size, bool warn) {
        std::istringstream in(content);
        neotape::PlanReaderOptions options{.metadata_buffer_size = size,
                                           .on_unchecked_slice = {}};
        if (warn)
            options.on_unchecked_slice = [&](uint64_t slice) {
                unchecked.push_back(slice);
            };
        neotape::PlanReader reader(in, "mem", options);
        size_t entries = 0;
        while (auto record = reader.next())
            entries += record->entry.has_value();
        return entries;
    };

    // Two targets in each slice: the count starts again at a slice start.
    std::string const within = target(0, 0, 'a') + target(0, 1, 'b') +
                               hardlink(0, 2, 'c', 'b') + target(1, 0, 'a') +
                               target(1, 1, 'b');
    REQUIRE(read_all(within, limit, false) == 5);
    // A third target in slice 0.
    std::string const over = target(0, 0, 'a') + target(0, 1, 'b') +
                             target(0, 2, 'c') + hardlink(0, 3, 'd', 'x') +
                             target(1, 0, 'a') + hardlink(1, 1, 'b', 'a');
    REQUIRE_THROWS_WITH(read_all(over, limit, false),
                        Catch::Matchers::ContainsSubstring("metadata buffer"));
    // One target fits in each limit.
    REQUIRE(read_all(target(0, 0, 'a') + hardlink(0, 1, 'b', 'a'), 1, false) ==
            2);

    // A reader that only reports: the hardlink to `x` in slice 0 is not
    // checked, and slice 1 is checked again.
    REQUIRE(read_all(over, limit, true) == 6);
    REQUIRE(unchecked == std::vector<uint64_t>{0});
    unchecked.clear();
    REQUIRE_THROWS_WITH(read_all(over + hardlink(1, 2, 'c', 'x'), limit, true),
                        Catch::Matchers::ContainsSubstring("hardlink target"));
    // The reader reports the first such slice only.
    unchecked.clear();
    REQUIRE(read_all(target(0, 0, 'a') + target(0, 1, 'b') +
                         target(0, 2, 'c') + target(1, 0, 'a') +
                         target(1, 1, 'b') + target(1, 2, 'c'),
                     limit, true) == 6);
    REQUIRE(unchecked == std::vector<uint64_t>{0});
}

TEST_CASE("spool filename grammar is 8.3, case-insensitive, and ignores "
          "unrelated files",
          "[unit][media]") {
    REQUIRE(neotape::spool_file_number("NT000012.NTS") == 12);
    REQUIRE(neotape::spool_file_number("nt12.nts") == 12);
    REQUIRE_FALSE(neotape::spool_file_number("NT000012.TMP"));
    REQUIRE_FALSE(neotape::spool_file_number("NT.NTS"));
    REQUIRE_FALSE(neotape::spool_file_number("NT1234567.NTS"));
    REQUIRE_FALSE(neotape::spool_file_number("NTX00001.NTS"));
    REQUIRE_FALSE(neotape::spool_file_number("RECOVERY.TAR"));
}
