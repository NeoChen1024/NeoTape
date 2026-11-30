#include "neotape/pax_writer.hpp"
#include "support/checks.hpp"
#include "support/process.hpp"
#include "support/temp_directory.hpp"

#include <archive.h>
#include <archive_entry.h>
#include <memory>
#include <set>
#include <thread>

#include <catch2/catch_test_macros.hpp>

#include <chrono>
#include <filesystem>
#include <fstream>
#include <string>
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
}
