#include "neotape/pax_writer.hpp"
#include "support/checks.hpp"
#include "support/process.hpp"
#include "support/temp_directory.hpp"

#include <archive.h>
#include <archive_entry.h>
#include <memory>
#include <optional>
#include <set>
#include <thread>

#include <catch2/catch_test_macros.hpp>
#include <catch2/generators/catch_generators.hpp>

#include <chrono>
#include <filesystem>
#include <fstream>
#include <string>
#include <string_view>
#include <vector>

#include <fcntl.h>
#include <sys/stat.h>
#include <sys/xattr.h>

namespace {

using namespace std::chrono_literals;
namespace fs = std::filesystem;
using neotape::test::Process;
using neotape::test::ProcessOptions;
using neotape::test::ProcessResult;
using neotape::test::TemporaryDirectory;

using neotape::test::require_success;

// Calls `inspect` with the header of entry `path` in the pax file. Returns
// false if the pax file has no such entry.
template <typename Inspect>
bool with_pax_entry(const std::string &pax_file, std::string_view path,
                    Inspect inspect) {
    std::unique_ptr<archive, decltype(&archive_read_free)> reader(
        archive_read_new(), archive_read_free);
    REQUIRE(archive_read_support_format_tar(reader.get()) == ARCHIVE_OK);
    REQUIRE(archive_read_open_filename(reader.get(), pax_file.c_str(),
                                       10240) == ARCHIVE_OK);
    archive_entry *entry = nullptr;
    while (archive_read_next_header(reader.get(), &entry) == ARCHIVE_OK) {
        if (path == archive_entry_pathname(entry)) {
            inspect(entry);
            return true;
        }
    }
    return false;
}

std::optional<std::string> entry_xattr(archive_entry *entry,
                                       std::string_view wanted) {
    archive_entry_xattr_reset(entry);
    const char *name = nullptr;
    const void *value = nullptr;
    size_t size = 0;
    while (archive_entry_xattr_next(entry, &name, &value, &size) ==
           ARCHIVE_OK) {
        if (wanted == name)
            return std::string(static_cast<const char *>(value), size);
    }
    return std::nullopt;
}

TEST_CASE(
    "planned pax preserves contents while progress samples slice turnover",
    "[integration][pax][plan]") {
    TemporaryDirectory temporary;
    fs::path const plan_path = temporary.path() / "plan";
    std::ofstream plan(plan_path, std::ios::binary);
    constexpr unsigned slice_count = 64;
    for (unsigned i = 0; i < slice_count; ++i) {
        fs::path const source = temporary.path() / std::to_string(i);
        std::string const contents = "slice contents " + std::to_string(i);
        std::ofstream(source) << contents;
        plan << '/' << i << "/0/f//0644/" << contents.size()
             << "/0//0/root/0/root///" << source.filename().string() << '\0'
             << '\n';
    }
    plan.close();

    neotape::PaxWriterOptions options;
    options.plan_path = plan_path;
    struct WorkingDirectoryGuard {
        fs::path original = fs::current_path();
        ~WorkingDirectoryGuard() { fs::current_path(original); }
    } working_directory;
    options.chdir_dir = temporary.path().string();
    options.output_buf_size = 4096;
    options.io_thread = 4;
    std::vector<std::byte> bytes;
    neotape::PaxWriterCallbacks callbacks;
    callbacks.write_chunk = [&](neotape::PaxChunk chunk) {
        bytes.insert(bytes.end(), chunk.bytes.begin(), chunk.bytes.end());
        // Keep slice turnover active across several periodic stats samples.
        std::this_thread::sleep_for(25ms);
    };
    auto const result = neotape::write_pax(options, std::move(callbacks));
    REQUIRE(result.slices == slice_count);

    std::unique_ptr<archive, decltype(&archive_read_free)> reader(
        archive_read_new(), archive_read_free);
    REQUIRE(reader != nullptr);
    REQUIRE(archive_read_support_format_tar(reader.get()) == ARCHIVE_OK);
    REQUIRE(archive_read_open_memory(reader.get(), bytes.data(),
                                     bytes.size()) == ARCHIVE_OK);
    archive_entry *entry = nullptr;
    for (unsigned i = 0; i < slice_count; ++i) {
        REQUIRE(archive_read_next_header(reader.get(), &entry) == ARCHIVE_OK);
        std::string const expected = "slice contents " + std::to_string(i);
        std::string restored(expected.size(), '\0');
        REQUIRE(
            archive_read_data(reader.get(), restored.data(), restored.size()) ==
            static_cast<la_ssize_t>(expected.size()));
        REQUIRE(restored == expected);
    }
    REQUIRE(archive_read_next_header(reader.get(), &entry) == ARCHIVE_EOF);
}

TEST_CASE("mt-pax defers file opens under descriptor pressure",
          "[integration][pax][resource-limit]") {
    TemporaryDirectory temporary;
    fs::path const source = temporary.path() / "source";
    fs::path const fifo = temporary.path() / "archive.pipe";
    fs::create_directory(source);
    for (int index = 0; index < 60; ++index) {
        fs::path const file =
            source / ("file-" + std::to_string(index) + ".bin");
        {
            std::ofstream stream(file);
        }
        fs::resize_file(file, 5 * 1024 * 1024);
    }
    REQUIRE(::mkfifo(fifo.c_str(), 0600) == 0);

    Process slow_reader(ProcessOptions{
        {NEOTAPE_DD, "if=" + fifo.string(), "of=/dev/null", "bs=64K"}});
    ProcessOptions writer_options{
        {NEOTAPE_MT_PAX, "-f", fifo.string(), "-C", temporary.path().string(),
         "--io-thread", "1", "--output-buffer-size", "1M", "source"}};
    writer_options.open_file_limit = 28;
    Process writer(std::move(writer_options));
    ProcessResult const writer_result = writer.wait(30s);
    require_success(writer_result);
    REQUIRE(writer_result.standard_error.find("Can't open") ==
            std::string::npos);
    require_success(slow_reader.wait(10s));
}

} // namespace

TEST_CASE("multi-threaded mt-pax preserves files and symlinks",
          "[integration][pax]") {
    TemporaryDirectory temporary;
    fs::path const source = temporary.path() / "src";
    fs::path const directories = source / "dirs";
    fs::path const small = source / "small";
    fs::path const archive = temporary.path() / "archive.tar";
    fs::path const output = temporary.path() / "out";
    fs::create_directories(directories);
    fs::create_directories(small);
    fs::create_directory(output);

    for (int index = 0; index < 80; ++index) {
        fs::path const directory =
            directories / ("dir-" + std::to_string(index));
        fs::create_directory(directory);
        std::ofstream(small / ("file-" + std::to_string(index) + ".txt"))
            << "small file " << index << '\n';
        fs::create_symlink("../../small/file-" + std::to_string(index) + ".txt",
                           directory / ("link-" + std::to_string(index)));
    }
    neotape::test::write_pattern(source / "large-a.bin", 5 * 1024 * 1024);
    neotape::test::write_pattern(source / "large-b.bin", 6 * 1024 * 1024);

    ProcessResult const archive_result = Process::run(
        ProcessOptions{{NEOTAPE_MT_PAX, "-f", archive.string(), "-C",
                        temporary.path().string(), "--io-thread", "4", "-P",
                        "25", "--output-buffer-size", "8M", "src"}},
        120s);
    require_success(archive_result);
    REQUIRE(fs::file_size(archive) > 0);

    ProcessResult const extract_result =
        Process::run(ProcessOptions{{NEOTAPE_BSDTAR, "-xpf", archive.string(),
                                     "-C", output.string()}},
                     30s);
    require_success(extract_result);

    std::set<fs::path> expected_paths;
    std::set<fs::path> actual_paths;
    for (auto const &entry : fs::recursive_directory_iterator(source)) {
        // lexically_relative preserves symlink names instead of resolving them.
        auto const relative = entry.path().lexically_relative(source);
        expected_paths.insert(relative);
        auto const restored = output / "src" / relative;
        CAPTURE(relative);
        REQUIRE(fs::symlink_status(restored).type() ==
                entry.symlink_status().type());
        if (entry.is_symlink()) {
            REQUIRE(fs::read_symlink(restored) ==
                    fs::read_symlink(entry.path()));
        } else if (entry.is_regular_file()) {
            REQUIRE(neotape::test::read_file(restored) ==
                    neotape::test::read_file(entry.path()));
        }
    }
    for (auto const &entry : fs::recursive_directory_iterator(output / "src"))
        actual_paths.insert(entry.path().lexically_relative(output / "src"));
    REQUIRE(actual_paths == expected_paths);
}

TEST_CASE("mt-pax preserves opaque pathname and symlink target bytes",
          "[integration][pax][filename]") {
    TemporaryDirectory temporary;
    fs::path const source = temporary.path() / "src";
    fs::path const archive = temporary.path() / "planned-000000.pax";
    fs::path const output = temporary.path() / "out";
    fs::create_directory(source);
    fs::create_directory(output);

    std::string const opaque_name = "opaque-\x82\xe7\n.bin";
    fs::path const opaque_path = source / fs::path(opaque_name);
    std::ofstream(opaque_path) << "opaque filename payload\n";
    fs::create_symlink(fs::path(opaque_name), source / "opaque-link");

    fs::path const plan = temporary.path() / "plan";
    require_success(Process::run(
        ProcessOptions{{NEOTAPE_PLAN, "-C", temporary.path().string(), "-o",
                        plan.string(), "src"}},
        30s));
    ProcessResult const archive_result = Process::run(
        ProcessOptions{{NEOTAPE_MT_PAX, "-v", "--slice-output-prefix",
                        (temporary.path() / "planned-").string(), "--plan",
                        plan.string()}},
        30s);
    require_success(archive_result);
    REQUIRE(archive_result.standard_error.find("opaque-\\x82\\xe7\\x0a.bin") !=
            std::string::npos);
    REQUIRE(archive_result.standard_error.find(opaque_name) ==
            std::string::npos);

    ProcessResult const extract_result =
        Process::run(ProcessOptions{{NEOTAPE_BSDTAR, "-xpf", archive.string(),
                                     "-C", output.string()}},
                     30s);
    require_success(extract_result);

    fs::path const extracted_file = output / "src" / fs::path(opaque_name);
    REQUIRE(fs::is_regular_file(extracted_file));
    std::ifstream payload(extracted_file);
    REQUIRE(std::string(std::istreambuf_iterator<char>(payload), {}) ==
            "opaque filename payload\n");
    REQUIRE(fs::read_symlink(output / "src/opaque-link").native() ==
            opaque_name);
}

TEST_CASE("planned mt-pax output is deterministic across filesystem metadata "
          "changes",
          "[integration][pax][plan]") {
    TemporaryDirectory temporary;
    fs::path const source = temporary.path() / "src";
    fs::path const output = temporary.path() / "out";
    fs::create_directory(source);
    fs::create_directory(output);

    fs::path const alpha = source / "alpha.txt";
    fs::path const empty = source / "empty.txt";
    {
        std::ofstream(alpha) << "deterministic content\n";
        std::ofstream empty_out(empty);
    }
    ::chmod(alpha.c_str(), 0640);
    std::string const xval = "xattr-value-1";
    (void)::setxattr(alpha.c_str(), "user.test", xval.data(), xval.size(), 0);
    struct timespec const initial_times[2]{{1700000000, 111000000},
                                           {1700000100, 222000000}};
    REQUIRE(::utimensat(AT_FDCWD, alpha.c_str(), initial_times,
                        AT_SYMLINK_NOFOLLOW) == 0);

    fs::path const plan = temporary.path() / "plan";
    require_success(Process::run(
        ProcessOptions{{NEOTAPE_PLAN, "-H", "-C", temporary.path().string(),
                        "-o", plan.string(), "src"}},
        30s));

    auto run_planned = [&](const std::string &prefix_name) {
        ProcessResult const res = Process::run(
            ProcessOptions{{NEOTAPE_MT_PAX, "--plan", plan.string(),
                            "--slice-output-prefix",
                            (temporary.path() / prefix_name).string(), "-j",
                            "4"}},
            30s);
        require_success(res);
        return std::pair{
            neotape::test::read_file(temporary.path() / (prefix_name + "000000.pax")),
            res.standard_error};
    };

    auto const [first_pax, first_err] = run_planned("first-");

    // Mutate live disk metadata (mode, mtime, atime, xattr) without changing
    // file bytes; the second pax run from the same plan must match bit-for-bit.
    ::chmod(alpha.c_str(), 0600);
    (void)::setxattr(alpha.c_str(), "user.test", "changed", 7, 0);
    struct timespec const mutated_times[2]{{1710000000, 333000000},
                                           {1710000200, 444000000}};
    REQUIRE(::utimensat(AT_FDCWD, alpha.c_str(), mutated_times,
                        AT_SYMLINK_NOFOLLOW) == 0);

    auto const [second_pax, second_err] = run_planned("second-");
    REQUIRE(second_pax == first_pax);
    REQUIRE(second_pax.find("deterministic content\n") != std::string::npos);

    require_success(Process::run(
        ProcessOptions{{NEOTAPE_BSDTAR, "-xpf",
                        (temporary.path() / "second-000000.pax").string(), "-C",
                        output.string()}},
        30s));
    struct stat restored_st{};
    REQUIRE(::lstat((output / "src/alpha.txt").c_str(), &restored_st) == 0);
    REQUIRE((restored_st.st_mode & 0777) == 0640);
    REQUIRE(restored_st.st_mtime == 1700000100);
}

TEST_CASE("planned mt-pax stores the xattr and ACL values of the source",
          "[integration][pax][plan][xattr]") {
    TemporaryDirectory temporary;
    fs::path const source = temporary.path() / "src";
    fs::create_directory(source);
    fs::path const file = source / "meta.txt";
    std::ofstream(file) << "metadata carrier\n";

    // An xattr value with a NUL byte, and an access ACL with one named user
    // entry: user 12345 can read.
    std::string const xattr_value("v\0w", 3);
    constexpr uint32_t acl_user = 12345;
    auto le16 = [](std::string &out, unsigned value) {
        out.push_back(static_cast<char>(value & 0xff));
        out.push_back(static_cast<char>(value >> 8));
    };
    auto acl_entry = [&](std::string &out, unsigned tag, unsigned perm,
                         uint32_t id) {
        le16(out, tag);
        le16(out, perm);
        le16(out, id & 0xffff);
        le16(out, id >> 16);
    };
    // The Linux `system.posix_acl_access` value: version 2, then
    // (tag, permissions, id) entries. Tags: 0x01 owner, 0x02 named user,
    // 0x04 owning group, 0x10 mask, 0x20 other. Permission 4 is read.
    std::string acl;
    le16(acl, 2);
    le16(acl, 0);
    acl_entry(acl, 0x01, 6, 0xffffffff);
    acl_entry(acl, 0x02, 4, acl_user);
    acl_entry(acl, 0x04, 4, 0xffffffff);
    acl_entry(acl, 0x10, 4, 0xffffffff);
    acl_entry(acl, 0x20, 0, 0xffffffff);
    if (::setxattr(file.c_str(), "user.neotape-test", xattr_value.data(),
                   xattr_value.size(), 0) != 0 ||
        ::setxattr(file.c_str(), "system.posix_acl_access", acl.data(),
                   acl.size(), 0) != 0) {
        SKIP("the filesystem of the test directory has no user xattrs or "
             "POSIX ACLs");
    }

    fs::path const plan = temporary.path() / "plan";
    require_success(Process::run(
        ProcessOptions{{NEOTAPE_PLAN, "-C", temporary.path().string(), "-o",
                        plan.string(), "src"}},
        30s));
    std::string const prefix = (temporary.path() / "slice-").string();
    require_success(Process::run(
        ProcessOptions{{NEOTAPE_MT_PAX, "--plan", plan.string(),
                        "--slice-output-prefix", prefix}},
        30s));

    // Read the pax output with libarchive and compare with the values that
    // this test set on the source.
    bool found_acl_user = false;
    bool const found_entry = with_pax_entry(
        prefix + "000000.pax", "src/meta.txt", [&](archive_entry *entry) {
            REQUIRE(entry_xattr(entry, "user.neotape-test") == xattr_value);
            archive_entry_acl_reset(entry, ARCHIVE_ENTRY_ACL_TYPE_ACCESS);
            int type = 0, permset = 0, tag = 0, qualifier = 0;
            const char *acl_name = nullptr;
            while (archive_entry_acl_next(entry, ARCHIVE_ENTRY_ACL_TYPE_ACCESS,
                                          &type, &permset, &tag, &qualifier,
                                          &acl_name) == ARCHIVE_OK) {
                if (tag == ARCHIVE_ENTRY_ACL_USER &&
                    qualifier == static_cast<int>(acl_user)) {
                    found_acl_user = true;
                    REQUIRE(permset == ARCHIVE_ENTRY_ACL_READ);
                }
            }
        });
    REQUIRE(found_entry);
    REQUIRE(found_acl_user);
}

TEST_CASE("planned mt-pax keeps hardlinks usable when their target is left "
          "out",
          "[integration][pax][plan][hardlink]") {
    // One worker count without and one with worker threads, and a target
    // below and above the 4 MiB limit for worker-serialized files: these
    // take different paths through the pipeline.
    const char *const io_threads = GENERATE("1", "4");
    size_t const target_size = GENERATE(size_t{10}, size_t{5} * 1024 * 1024);
    bool const first_link_deleted = GENERATE(false, true);
    CAPTURE(io_threads, target_size, first_link_deleted);

    TemporaryDirectory temporary;
    fs::path const source = temporary.path() / "src";
    fs::create_directory(source);
    neotape::test::write_pattern(source / "a.bin", target_size);
    for (const char *link : {"b.bin", "c.bin", "d.bin"})
        fs::create_hard_link(source / "a.bin", source / link);
    std::ofstream(source / "zz_after.txt") << "after intact\n";
    std::string const content = neotape::test::read_file(source / "a.bin");
    REQUIRE(content.size() == target_size);
    // The plan stores an xattr with the target only, not with its links.
    std::string const xattr_value = "of-the-inode";
    bool const has_xattr =
        ::setxattr((source / "a.bin").c_str(), "user.neotape-test",
                   xattr_value.data(), xattr_value.size(), 0) == 0;

    fs::path const plan = temporary.path() / "plan";
    require_success(Process::run(
        ProcessOptions{{NEOTAPE_PLAN, "-H", "-C", source.string(), "-o",
                        plan.string(), "a.bin", "b.bin", "c.bin", "d.bin",
                        "zz_after.txt"}},
        30s));
    // The plan names a.bin as the target of the three other names.
    std::string const plan_bytes = neotape::test::read_file(plan);
    size_t links = 0;
    for (size_t at = plan_bytes.find("/link/a.bin"); at != std::string::npos;
         at = plan_bytes.find("/link/a.bin", at + 1))
        ++links;
    REQUIRE(links == 3);

    fs::remove(source / "a.bin");
    if (first_link_deleted)
        fs::remove(source / "b.bin");

    std::string const prefix = (temporary.path() / "slice-").string();
    ProcessResult const archived = Process::run(
        ProcessOptions{{NEOTAPE_MT_PAX, "--plan", plan.string(),
                        "--slice-output-prefix", prefix, "-j", io_threads}},
        60s);
    require_success(archived);
    REQUIRE(archived.standard_error.find("warning:") != std::string::npos);

    // The slice must extract by itself: no entry may name a file that the
    // slice does not hold.
    fs::path const out = temporary.path() / "out";
    fs::create_directory(out);
    require_success(Process::run(
        ProcessOptions{{NEOTAPE_BSDTAR, "-xpf", prefix + "000000.pax", "-C",
                        out.string()}},
        60s));
    REQUIRE_FALSE(fs::exists(out / "a.bin"));
    REQUIRE(fs::exists(out / "b.bin") == !first_link_deleted);
    const char *const first = first_link_deleted ? "c.bin" : "b.bin";
    REQUIRE(neotape::test::read_file(out / first) == content);
    REQUIRE(neotape::test::read_file(out / "d.bin") == content);
    REQUIRE(fs::equivalent(out / first, out / "d.bin"));
    REQUIRE(fs::equivalent(out / "c.bin", out / "d.bin"));
    REQUIRE(neotape::test::read_file(out / "zz_after.txt") == "after intact\n");

    // The entry that replaces the target has the xattr of the target. The
    // check needs a filesystem with user xattrs.
    if (has_xattr) {
        std::optional<std::string> stored;
        bool const found = with_pax_entry(
            prefix + "000000.pax", first, [&](archive_entry *entry) {
                stored = entry_xattr(entry, "user.neotape-test");
            });
        REQUIRE(found);
        REQUIRE(stored == xattr_value);
    }
}

TEST_CASE("planned mt-pax handles source discrepancies with warning vs --strict",
          "[integration][pax][plan]") {
    TemporaryDirectory temporary;
    fs::path const source = temporary.path() / "src";
    fs::create_directory(source);

    auto run_discrepancy = [&](const std::string &case_name, auto mutate_fn,
                               const std::string &expected_after_contents,
                               bool expect_alpha_restored) {
        fs::path const dir = source / case_name;
        fs::create_directory(dir);
        fs::path const target = dir / "target.txt";
        fs::path const after = dir / "zz_after.txt";
        {
            std::ofstream(target) << "1234567890";
            std::ofstream(after) << "after intact\n";
        }
        fs::path const plan = temporary.path() / (case_name + ".plan");
        require_success(Process::run(
            ProcessOptions{{NEOTAPE_PLAN, "-H", "-C", dir.string(), "-o",
                            plan.string(), "target.txt", "zz_after.txt"}},
            30s));

        mutate_fn(target);

        ProcessResult const strict_res = Process::run(
            ProcessOptions{{NEOTAPE_MT_PAX, "--plan", plan.string(),
                            "--slice-output-prefix",
                            (temporary.path() / (case_name + "-strict-")).string(),
                            "--strict", "-j", "2"}},
            30s);
        INFO(strict_res.standard_error);
        REQUIRE(strict_res.exit_code == 1);

        std::string const warn_prefix =
            (temporary.path() / (case_name + "-warn-")).string();
        ProcessResult const warn_res = Process::run(
            ProcessOptions{{NEOTAPE_MT_PAX, "--plan", plan.string(),
                            "--slice-output-prefix", warn_prefix, "-j", "2"}},
            30s);
        require_success(warn_res);
        REQUIRE(warn_res.standard_error.find("warning:") != std::string::npos);

        fs::path const out = temporary.path() / (case_name + "-out");
        fs::create_directory(out);
        require_success(Process::run(
            ProcessOptions{{NEOTAPE_BSDTAR, "-xpf",
                            warn_prefix + "000000.pax", "-C", out.string()}},
            30s));
        REQUIRE(neotape::test::read_file(out / "zz_after.txt") ==
                "after intact\n");
        if (expect_alpha_restored) {
            REQUIRE(neotape::test::read_file(out / "target.txt") ==
                    expected_after_contents);
        } else {
            REQUIRE_FALSE(fs::exists(out / "target.txt"));
        }
    };

    run_discrepancy(
        "shrunk",
        [](const fs::path &p) {
            std::ofstream out(p, std::ios::binary | std::ios::trunc);
            out << "1234";
        },
        std::string("1234\0\0\0\0\0\0", 10), true);
    run_discrepancy(
        "grown",
        [](const fs::path &p) {
            std::ofstream out(p, std::ios::binary | std::ios::trunc);
            out << "1234567890EXTRA";
        },
        "1234567890", true);
    run_discrepancy(
        "hash-mismatch",
        [](const fs::path &p) {
            std::ofstream out(p, std::ios::binary | std::ios::trunc);
            out << "abcdefghij";
        },
        "abcdefghij", true);
    run_discrepancy(
        "deleted", [](const fs::path &p) { fs::remove(p); }, {}, false);
    // The plan says regular file. A path that names something else at
    // archive time must not be read: a symlink would store another file's
    // content under the planned name, and a FIFO would block the open. The
    // symlink target has the planned size, so only the file type differs.
    fs::path const elsewhere = temporary.path() / "elsewhere.txt";
    std::ofstream(elsewhere) << "ELSEWHERE!";
    run_discrepancy(
        "became-symlink",
        [&](const fs::path &p) {
            fs::remove(p);
            fs::create_symlink(elsewhere, p);
        },
        {}, false);
    run_discrepancy(
        "became-fifo",
        [](const fs::path &p) {
            fs::remove(p);
            REQUIRE(::mkfifo(p.c_str(), 0600) == 0);
        },
        {}, false);
}
