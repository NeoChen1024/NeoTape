#include "neotape/frame_builder.hpp"

#include "support/checks.hpp"
#include "support/process.hpp"
#include "support/temp_directory.hpp"

#include <catch2/catch_test_macros.hpp>
#include <catch2/generators/catch_generators.hpp>

#include <algorithm>
#include <chrono>
#include <cstdint>
#include <filesystem>
#include <format>
#include <fstream>
#include <initializer_list>
#include <iterator>
#include <map>
#include <sstream>
#include <string>
#include <sys/stat.h>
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

using neotape::test::read_file;

void extract_pax(const fs::path &archive, const fs::path &destination) {
    fs::create_directory(destination);
    require_success(
        Process::run(ProcessOptions{{NEOTAPE_BSDTAR, "-xpf", archive.string(),
                                     "-C", destination.string()}},
                     30s));
}

using neotape::test::write_pattern;

void write_spool_from_archiver(const fs::path &socket, const fs::path &spool,
                               const fs::path &input) {
    Process archiver(ProcessOptions{{NEOTAPE_ARCHIVER, "--listen",
                                     "unix://" + socket.string(),
                                     "--archive-name", "restore-test", "-C",
                                     input.string(), "hello.txt", "bar.txt"}});
    REQUIRE(wait_for_unix_socket(socket, archiver, 5s));
    require_success(Process::run(
        ProcessOptions{{NEOTAPE_WRITE, "--source", "unix://" + socket.string(),
                        "--target", "spool:" + spool.string(), "--erase"}},
        30s));
    require_success(archiver.wait(30s));
}

void restore_spool(const fs::path &socket, const fs::path &spool,
                   const fs::path &output, const fs::path &metadata = {}) {
    std::vector<std::string> command{NEOTAPE_EXTRACTOR, "--listen",
                                     "unix://" + socket.string(), "-o",
                                     output.string()};
    if (!metadata.empty()) {
        command.emplace_back("--metadata-output");
        command.push_back(metadata.string());
    }
    Process extractor(ProcessOptions{command});
    REQUIRE(wait_for_unix_socket(socket, extractor, 5s));
    require_success(Process::run(
        ProcessOptions{{NEOTAPE_READ, "--source", "spool:" + spool.string(),
                        "--connect", "unix://" + socket.string()}},
        30s));
    require_success(extractor.wait(30s));
}

// Checks the hardlink rules of docs/spec/09-plan-metadata.md on the plan
// bytes, without the plan reader of the implementation: the target of each
// `h` record is the path of an earlier record of the same slice that is
// neither `h` nor `d`, and that record has a link count of 2 or more.
// Returns the number of `h` records.
size_t require_hardlinks_within_slice(const std::string &plan) {
    std::vector<std::string> records;
    for (size_t start = 0; start < plan.size();) {
        size_t const end = plan.find(std::string("\0\n", 2), start);
        REQUIRE(end != std::string::npos);
        records.push_back(plan.substr(start, end - start));
        start = end + 2;
    }
    size_t index = 0;
    if (!records.empty() && records.front().starts_with("/chdir/"))
        ++index;
    // Path to link count; the count is 1 for a record without `/nlink/`.
    std::map<std::string, uint64_t> linkable;
    std::string slice;
    size_t links = 0;
    while (index < records.size()) {
        // /<slice>/<file_num>/<kind>/<ext>/ and ten more fields, then the
        // path, which can contain '/'.
        const std::string &record = records[index];
        std::vector<std::string> fields;
        size_t at = 1;
        for (int field = 0; field < 14; ++field) {
            size_t const next = record.find('/', at);
            REQUIRE(next != std::string::npos);
            fields.push_back(record.substr(at, next - at));
            at = next + 1;
        }
        std::string const path = record.substr(at);
        if (fields[0] != slice) {
            slice = fields[0];
            linkable.clear();
        }
        std::string target;
        uint64_t link_count = 1;
        for (char const sub : fields[3]) {
            ++index;
            REQUIRE(index < records.size());
            if (sub == 'l') {
                REQUIRE(records[index].starts_with("/link/"));
                target = records[index].substr(6);
            } else if (sub == 'k') {
                REQUIRE(records[index].starts_with("/nlink/"));
                link_count = std::stoull(records[index].substr(7));
            }
        }
        if (fields[2] == "h") {
            CAPTURE(path, target, slice);
            REQUIRE(linkable.contains(target));
            REQUIRE(linkable[target] >= 2);
            ++links;
        } else if (fields[2] != "d") {
            linkable[path] = link_count;
        }
        ++index;
    }
    return links;
}

} // namespace

TEST_CASE("archiver spool restores the original pax contents",
          "[integration][restore][socket]") {
    TemporaryDirectory temporary;
    fs::path const input = temporary.path() / "input";
    fs::path const extracted = temporary.path() / "extracted.pax";
    fs::path const spool = temporary.path() / "spool";
    fs::create_directory(input);
    std::ofstream(input / "hello.txt") << "hello world\n";
    std::ofstream(input / "bar.txt") << "another file\n";

    write_spool_from_archiver(temporary.path() / "archiver.sock", spool, input);
    restore_spool(temporary.path() / "extractor.sock", spool, extracted);

    fs::path const extracted_output = temporary.path() / "extracted-output";
    extract_pax(extracted, extracted_output);
    REQUIRE(read_file(input / "hello.txt") ==
            read_file(extracted_output / "hello.txt"));
    REQUIRE(read_file(input / "bar.txt") ==
            read_file(extracted_output / "bar.txt"));
}

TEST_CASE("planner preserves hardlinks in generated pax slices",
          "[integration][plan][hardlink]") {
    TemporaryDirectory temporary;
    fs::path const source = temporary.path() / "source";
    fs::path const plan = temporary.path() / "plan";
    fs::path const prefix = temporary.path() / "planned-";
    fs::create_directory(source);
    std::ofstream(source / "a.txt") << "hello hardlink\n";
    fs::create_hard_link(source / "a.txt", source / "b.txt");

    require_success(
        Process::run(ProcessOptions{{NEOTAPE_PLAN, "-C", source.string(), "-o",
                                     plan.string(), "a.txt", "b.txt"}},
                     30s));

    require_success(
        Process::run(ProcessOptions{{NEOTAPE_MT_PAX, "--plan", plan.string(),
                                     "--slice-output-prefix", prefix.string(),
                                     "--io-thread", "4"}},
                     60s));
    fs::path const output = temporary.path() / "output";
    extract_pax(temporary.path() / "planned-000000.pax", output);
    REQUIRE(read_file(source / "a.txt") == read_file(output / "a.txt"));
    REQUIRE(read_file(source / "b.txt") == read_file(output / "b.txt"));
    REQUIRE(fs::equivalent(output / "a.txt", output / "b.txt"));
}

TEST_CASE("planner accepts an absolute source only with the base directory /",
          "[integration][plan]") {
    TemporaryDirectory temporary;
    fs::path const source = temporary.path() / "source";
    fs::path const other_base = temporary.path() / "base";
    fs::path const plan = temporary.path() / "plan";
    fs::create_directory(source);
    std::ofstream(source / "a.txt") << "the scanned file\n";
    REQUIRE(source.is_absolute());

    // The planner strips the leading '/' of the source. From `other_base`
    // that path names this decoy, not the scanned file.
    fs::path const decoy = other_base / source.relative_path() / "a.txt";
    fs::create_directories(decoy.parent_path());
    std::ofstream(decoy) << "another file\n";

    SECTION("without -C, the planner rejects the source") {
        auto const result = Process::run(
            ProcessOptions{{NEOTAPE_PLAN, "-o", plan.string(), source.string()}},
            30s);
        REQUIRE_FALSE(result.timed_out);
        REQUIRE(result.exit_code != 0);
    }
    SECTION("with another base directory, the planner rejects the source") {
        auto const result = Process::run(
            ProcessOptions{{NEOTAPE_PLAN, "-C", other_base.string(), "-o",
                            plan.string(), source.string()}},
            30s);
        REQUIRE_FALSE(result.timed_out);
        REQUIRE(result.exit_code != 0);
    }
    SECTION("with -C /, the pax slice holds the scanned file") {
        require_success(Process::run(
            ProcessOptions{{NEOTAPE_PLAN, "-C", "/", "-o", plan.string(),
                            source.string()}},
            30s));
        fs::path const prefix = temporary.path() / "planned-";
        // The working directory of the writer differs from the base
        // directory, so the /chdir/ record must select the files.
        ProcessOptions writer{{NEOTAPE_MT_PAX, "--plan", plan.string(),
                               "--slice-output-prefix", prefix.string()}};
        writer.working_directory = other_base;
        require_success(Process::run(std::move(writer), 60s));
        fs::path const output = temporary.path() / "output";
        extract_pax(temporary.path() / "planned-000000.pax", output);
        REQUIRE(read_file(output / source.relative_path() / "a.txt") ==
                "the scanned file\n");
    }
}

TEST_CASE("plan readers apply the metadata buffer limit to hardlink targets",
          "[integration][plan][hardlink]") {
    TemporaryDirectory temporary;
    fs::path const input = temporary.path() / "input";
    fs::path const plan = temporary.path() / "plan";
    fs::create_directory(input);
    // 40 files with two names each: 40 hardlink targets.
    constexpr int files = 40;
    for (int i = 0; i < files; ++i) {
        fs::path const first = input / std::format("f{:02}-a", i);
        std::ofstream(first) << "content of file " << i << '\n';
        fs::create_hard_link(first, input / std::format("f{:02}-b", i));
    }

    SECTION("a plan is readable with the limit of its planner") {
        // 8 KiB of planner metadata holds only some of the 80 entries, so
        // the planner cuts the slices by this limit.
        require_success(Process::run(
            ProcessOptions{{NEOTAPE_PLAN, "-C", input.string(), "-o",
                            plan.string(), "-m", "8K", "."}},
            30s));
        REQUIRE(read_file(plan).find("/1/0/") != std::string::npos);
        fs::path const prefix = temporary.path() / "slice-";
        require_success(Process::run(
            ProcessOptions{{NEOTAPE_MT_PAX, "--plan", plan.string(),
                            "--slice-output-prefix", prefix.string(), "-m",
                            "8K"}},
            30s));
        fs::path const output = temporary.path() / "output";
        for (int slice = 0;; ++slice) {
            fs::path const pax =
                temporary.path() / std::format("slice-{:06}.pax", slice);
            if (!fs::exists(pax))
                break;
            extract_pax(pax, output);
        }
        for (const char *suffix : {"a", "b"})
            for (int i = 0; i < files; ++i) {
                std::string const name = std::format("f{:02}-{}", i, suffix);
                CAPTURE(name);
                REQUIRE(read_file(output / name) == read_file(input / name));
            }
    }
    SECTION("a limit below the targets of a slice") {
        // The default planner limit keeps the 40 targets in one slice.
        require_success(Process::run(
            ProcessOptions{{NEOTAPE_PLAN, "-C", input.string(), "-o",
                            plan.string(), "."}},
            30s));
        // The pax writer refuses the plan.
        fs::path const prefix = temporary.path() / "slice-";
        auto const writer = Process::run(
            ProcessOptions{{NEOTAPE_MT_PAX, "--plan", plan.string(),
                            "--slice-output-prefix", prefix.string(), "-m",
                            "1K"}},
            30s);
        REQUIRE_FALSE(writer.timed_out);
        REQUIRE(writer.exit_code != 0);
        // The archiver refuses the plan too, and does not wait for
        // another writer.
        fs::path const socket = temporary.path() / "archiver.sock";
        Process archiver(ProcessOptions{
            {NEOTAPE_ARCHIVER, "--listen", "unix://" + socket.string(),
             "--volume-block-size", "4096", "--plan", plan.string(), "-m",
             "1K"}});
        REQUIRE(wait_for_unix_socket(socket, archiver, 5s));
        auto const volume_writer = Process::run(
            ProcessOptions{{NEOTAPE_WRITE, "--source",
                            "unix://" + socket.string(), "--target",
                            "spool:" + (temporary.path() / "volume").string()}},
            30s);
        REQUIRE_FALSE(volume_writer.timed_out);
        REQUIRE(volume_writer.exit_code != 0);
        ProcessResult const archiver_end = archiver.wait(30s);
        REQUIRE_FALSE(archiver_end.timed_out);
        REQUIRE(archiver_end.exit_code == 1);
        // The listing shows all 81 entries and warns.
        auto const listing = Process::run(
            ProcessOptions{{NEOTAPE_CATALOG, "--plan", plan.string(), "--list",
                            "-m", "1K"}},
            30s);
        REQUIRE(listing.exit_code == 0);
        REQUIRE(std::ranges::count(listing.standard_output, '\n') ==
                2 * files + 1);
        REQUIRE(listing.standard_error.find("warning") != std::string::npos);
        // Without the limit the listing has no warning.
        auto const plain = Process::run(
            ProcessOptions{
                {NEOTAPE_CATALOG, "--plan", plan.string(), "--list"}},
            30s);
        REQUIRE(plain.exit_code == 0);
        REQUIRE(plain.standard_output == listing.standard_output);
        REQUIRE(plain.standard_error.find("warning") == std::string::npos);
    }
}

TEST_CASE("two volumes restore one continuous archive",
          "[integration][restore][multi-volume][socket]") {
    TemporaryDirectory temporary;
    fs::path const source = temporary.path() / "source";
    fs::path const restored = temporary.path() / "restored.pax";
    fs::path const spool_one = temporary.path() / "volume-one";
    fs::path const spool_two = temporary.path() / "volume-two";
    fs::path const archiver_socket = temporary.path() / "archiver.sock";
    fs::path const extractor_socket = temporary.path() / "extractor.sock";
    fs::create_directory(source);
    write_pattern(source / "blob.bin", 5 * 1024 * 1024);

    Process archiver(ProcessOptions{
        {NEOTAPE_ARCHIVER, "--listen", "unix://" + archiver_socket.string(),
         "--volume-block-size", "4096", "--archive-name", "multi-restore",
         "--retention-frame-count", "1", "-C", source.string(), "blob.bin"}});
    REQUIRE(wait_for_unix_socket(archiver_socket, archiver, 5s));

    ProcessResult const first_writer = Process::run(
        ProcessOptions{{NEOTAPE_WRITE, "--source",
                        "unix://" + archiver_socket.string(), "--target",
                        "spool:" + spool_one.string(), "--output-buffer-size",
                        "8388608", "--max-volume-bytes", "32768"}},
        30s);
    INFO(first_writer.standard_error);
    REQUIRE_FALSE(first_writer.timed_out);
    REQUIRE(first_writer.exit_code == 3);
    require_success(
        Process::run(ProcessOptions{{NEOTAPE_WRITE, "--source",
                                     "unix://" + archiver_socket.string(),
                                     "--target", "spool:" + spool_two.string(),
                                     "--output-buffer-size", "8388608"}},
                     60s));
    require_success(archiver.wait(60s));

    ProcessResult const first_inspect =
        Process::run(ProcessOptions{{NEOTAPE_INSPECT, "--source",
                                     "spool:" + spool_one.string()}},
                     30s);
    require_success(first_inspect);
    REQUIRE((first_inspect.standard_output + first_inspect.standard_error)
                .find("Compliance: PASS") != std::string::npos);
    REQUIRE((first_inspect.standard_output + first_inspect.standard_error)
                .find("Archive_end:      0") != std::string::npos);
    ProcessResult const second_inspect =
        Process::run(ProcessOptions{{NEOTAPE_INSPECT, "--source",
                                     "spool:" + spool_two.string()}},
                     30s);
    require_success(second_inspect);
    REQUIRE((second_inspect.standard_output + second_inspect.standard_error)
                .find("Compliance: PASS") != std::string::npos);

    Process extractor(ProcessOptions{{NEOTAPE_EXTRACTOR, "--listen",
                                      "unix://" + extractor_socket.string(),
                                      "-o", restored.string()}});
    REQUIRE(wait_for_unix_socket(extractor_socket, extractor, 5s));
    require_success(Process::run(
        ProcessOptions{{NEOTAPE_READ, "--source", "spool:" + spool_one.string(),
                        "--connect", "unix://" + extractor_socket.string()}},
        30s));
    REQUIRE(extractor.running());
    require_success(Process::run(
        ProcessOptions{{NEOTAPE_READ, "--source", "spool:" + spool_two.string(),
                        "--connect", "unix://" + extractor_socket.string()}},
        60s));
    require_success(extractor.wait(60s));

    fs::path const restored_output = temporary.path() / "restored-output";
    extract_pax(restored, restored_output);
    REQUIRE(fs::file_size(source / "blob.bin") == 5 * 1024 * 1024);
    REQUIRE(read_file(source / "blob.bin") ==
            read_file(restored_output / "blob.bin"));
}

TEST_CASE("plan-driven archiver restores the planned slice",
          "[integration][plan][restore][socket]") {
    bool const write_catalog = GENERATE(true, false);
    CAPTURE(write_catalog);
    TemporaryDirectory temporary;
    fs::path const input = temporary.path() / "input";
    fs::path const plan = temporary.path() / "plan";
    fs::path const spool = temporary.path() / "spool";
    fs::path const restored = temporary.path() / "restored.pax";
    fs::path const archiver_socket = temporary.path() / "archiver.sock";
    fs::path const extractor_socket = temporary.path() / "extractor.sock";
    fs::create_directory(input);
    std::ofstream(input / "hello.txt") << "hello plan mode\n";
    write_pattern(input / "blob.bin", 6 * 1024 * 1024);

    require_success(
        Process::run(ProcessOptions{{NEOTAPE_PLAN, "-C", input.string(), "-o",
                                     plan.string(), "hello.txt", "blob.bin"}},
                     60s));

    Process archiver(ProcessOptions{
        {NEOTAPE_ARCHIVER, "--listen", "unix://" + archiver_socket.string(),
         "--archive-name", "plan-restore", "--io-thread", "4", "--plan",
         plan.string(), "--output-buffer-size", "1M", "-P", "80",
         "--volume-block-size", "64K", "--plan-write-mode",
         write_catalog ? "slice0" : "no"}});
    REQUIRE(wait_for_unix_socket(archiver_socket, archiver, 5s));
    require_success(Process::run(
        ProcessOptions{{NEOTAPE_WRITE, "--source",
                        "unix://" + archiver_socket.string(), "--target",
                        "spool:" + spool.string(), "--erase"}},
        60s));
    require_success(archiver.wait(60s));
    fs::path const catalog = temporary.path() / "catalog";
    restore_spool(extractor_socket, spool, restored, catalog);

    // The catalog is the plan file itself, /chdir/ record included.
    REQUIRE(fs::file_size(plan) > 0);
    REQUIRE(read_file(catalog) ==
            (write_catalog ? read_file(plan) : std::string{}));

    ProcessResult const preview =
        Process::run(ProcessOptions{{NEOTAPE_CATALOG, "--source",
                                     "spool:" + spool.string()}},
                     30s);
    ProcessResult const listing =
        Process::run(ProcessOptions{{NEOTAPE_CATALOG, "--source",
                                     "spool:" + spool.string(), "--list"}},
                     30s);
    if (write_catalog) {
        require_success(preview);
        REQUIRE(preview.standard_output == read_file(plan));
        require_success(listing);
        // One line per planned entry; the /chdir/ record is not listed.
        REQUIRE(std::ranges::count(listing.standard_output, '\n') == 2);
        REQUIRE(listing.standard_output.find("hello.txt") != std::string::npos);
        REQUIRE(listing.standard_output.find("blob.bin") != std::string::npos);
        REQUIRE(listing.standard_output.find(input.string()) ==
                std::string::npos);
    } else {
        INFO(preview.standard_error);
        REQUIRE(preview.exit_code == 1);
        REQUIRE(preview.standard_output.empty());
        REQUIRE(listing.exit_code == 1);
    }

    fs::path const restored_output = temporary.path() / "restored-output";
    extract_pax(restored, restored_output);
    REQUIRE(read_file(input / "hello.txt") ==
            read_file(restored_output / "hello.txt"));
    REQUIRE(read_file(input / "blob.bin") ==
            read_file(restored_output / "blob.bin"));
}

TEST_CASE("an interrupted plan-driven archive resumes from a slice start",
          "[integration][plan][resume][socket]") {
    // The resume file is either the archiver's own or one rebuilt from media.
    bool const rebuilt_from_media = GENERATE(false, true);
    CAPTURE(rebuilt_from_media);
    TemporaryDirectory temporary;
    fs::path const input = temporary.path() / "input";
    fs::path const plan = temporary.path() / "plan";
    fs::path const spool = temporary.path() / "spool";
    fs::path const resume = temporary.path() / "resume";
    fs::path const rebuilt = temporary.path() / "rebuilt";
    fs::path const restored = temporary.path() / "restored.pax";
    fs::path const archiver_socket = temporary.path() / "archiver.sock";
    fs::path const extractor_socket = temporary.path() / "extractor.sock";
    fs::create_directory(input);
    std::vector<std::string> names;
    for (int i = 0; i < 6; ++i) {
        names.push_back("file" + std::to_string(i) + ".bin");
        write_pattern(input / names.back(), 1024 * 1024 + 4096 * i);
    }
    // Planned last; with default metadata buffering the planner groups it
    // back into slice 0 alongside file0.bin so slices remain self-contained.
    fs::create_hard_link(input / "file0.bin", input / "link.bin");
    names.emplace_back("link.bin");

    std::vector<std::string> plan_command{
        NEOTAPE_PLAN,   "-C", input.string(), "-o", plan.string(),
        "--slice-size", "1M"};
    plan_command.insert(plan_command.end(), names.begin(), names.end());
    require_success(Process::run(ProcessOptions{plan_command}, 60s));

    std::vector<std::string> const archive_command{NEOTAPE_ARCHIVER,
                                                   "--listen",
                                                   "unix://" +
                                                       archiver_socket.string(),
                                                   "--plan",
                                                   plan.string(),
                                                   "--volume-block-size",
                                                   "64K",
                                                   "--archive-name",
                                                   "resume/test",
                                                   "--resume-file"};
    {
        auto command = archive_command;
        command.push_back(resume.string());
        Process archiver{ProcessOptions{command}};
        REQUIRE(wait_for_unix_socket(archiver_socket, archiver, 5s));
        // The capacity limit stands in for the failure: it stops the writer
        // inside a slice well before the archive ends.
        ProcessResult const writer =
            Process::run(ProcessOptions{{NEOTAPE_WRITE, "--source",
                                         "unix://" + archiver_socket.string(),
                                         "--target", "spool:" + spool.string(),
                                         "--max-volume-bytes", "3600K"}},
                         60s);
        INFO(writer.standard_error);
        REQUIRE(writer.exit_code == 3);
        archiver.terminate();
    }
    fs::remove(archiver_socket);

    require_success(Process::run(
        ProcessOptions{{NEOTAPE_SCAN, "--source", "spool:" + spool.string(),
                        "--resume-output", rebuilt.string()}},
        30s));
    // Both sources must agree on where every slice starts.
    std::string const recorded = read_file(resume);
    std::string const scanned = read_file(rebuilt);
    size_t const recorded_slices = recorded.find("/slice/");
    size_t const scanned_slices = scanned.find("/slice/");
    REQUIRE(recorded_slices != std::string::npos);
    REQUIRE(scanned_slices != std::string::npos);
    REQUIRE(recorded.substr(recorded_slices) == scanned.substr(scanned_slices));

    // A different plan may place slice boundaries elsewhere; it must not
    // continue this archive.
    {
        fs::path const other_plan = temporary.path() / "other-plan";
        auto replan = plan_command;
        replan[4] = other_plan.string();
        replan[6] = "2M";
        require_success(Process::run(ProcessOptions{replan}, 60s));
        auto command = archive_command;
        command[4] = other_plan.string();
        command.push_back(resume.string());
        ProcessResult const refused =
            Process::run(ProcessOptions{command}, 30s);
        INFO(refused.standard_error);
        REQUIRE(refused.exit_code == 1);
        REQUIRE(read_file(resume) == recorded);
    }

    // Position guard: attempting --resume-mode while the interrupted slice
    // files are still in the spool must fail before writing anything.
    {
        std::vector<fs::path> const files_before =
            neotape::test::spool_files(spool);
        auto command = archive_command;
        command.push_back(resume.string());
        Process archiver{ProcessOptions{command}};
        REQUIRE(wait_for_unix_socket(archiver_socket, archiver, 5s));
        ProcessResult const guard_rejected = Process::run(
            ProcessOptions{{NEOTAPE_WRITE, "--source",
                            "unix://" + archiver_socket.string(), "--target",
                            "spool:" + spool.string(), "--resume-mode"}},
            30s);
        REQUIRE(guard_rejected.exit_code == 1);
        REQUIRE(guard_rejected.standard_error.find("--force") !=
                std::string::npos);
        REQUIRE(neotape::test::spool_files(spool) == files_before);
        archiver.terminate();
    }
    fs::remove(archiver_socket);

    // Position the medium: drop the slice that was being written.
    std::string const last_record =
        recorded.substr(recorded.rfind("/slice/") + 7);
    uint64_t const resume_slice =
        std::stoull(last_record.substr(0, last_record.find('/')));
    REQUIRE(resume_slice >= 2);
    REQUIRE(resume_slice < 6);
    size_t removed = 0;
    for (const auto &path : neotape::test::spool_files(spool)) {
        if (neotape::test::first_slice_seq_num(path) == resume_slice) {
            fs::remove(path);
            ++removed;
        }
    }
    REQUIRE(removed == 1);

    {
        auto command = archive_command;
        command.push_back((rebuilt_from_media ? rebuilt : resume).string());
        Process archiver{ProcessOptions{command}};
        REQUIRE(wait_for_unix_socket(archiver_socket, archiver, 5s));
        require_success(Process::run(
            ProcessOptions{{NEOTAPE_WRITE, "--source",
                            "unix://" + archiver_socket.string(), "--target",
                            "spool:" + spool.string(), "--resume-mode"}},
            60s));
        require_success(archiver.wait(60s));
    }

    ProcessResult const inspect =
        Process::run(ProcessOptions{{NEOTAPE_INSPECT, "--source",
                                     "spool:" + spool.string()}},
                     30s);
    require_success(inspect);
    REQUIRE((inspect.standard_output + inspect.standard_error)
                .find("Compliance: PASS") != std::string::npos);

    restore_spool(extractor_socket, spool, restored);
    fs::path const output = temporary.path() / "restored-output";
    extract_pax(restored, output);
    for (const std::string &name : names) {
        CAPTURE(name);
        REQUIRE(read_file(input / name) == read_file(output / name));
    }
    REQUIRE(fs::equivalent(output / "file0.bin", output / "link.bin"));
}

TEST_CASE("a resume file rebuilt from two volumes continues the archive",
          "[integration][plan][resume][multi-volume][socket]") {
    TemporaryDirectory temporary;
    fs::path const input = temporary.path() / "input";
    fs::path const plan = temporary.path() / "plan";
    fs::path const volume_one = temporary.path() / "volume-one";
    fs::path const volume_two = temporary.path() / "volume-two";
    fs::path const resume = temporary.path() / "resume";
    fs::path const rebuilt = temporary.path() / "rebuilt";
    fs::path const restored = temporary.path() / "restored.pax";
    fs::path const archiver_socket = temporary.path() / "archiver.sock";
    fs::path const extractor_socket = temporary.path() / "extractor.sock";
    fs::create_directory(input);
    std::vector<std::string> names;
    for (int i = 0; i < 6; ++i) {
        names.push_back("file" + std::to_string(i) + ".bin");
        write_pattern(input / names.back(), 1024 * 1024 + 4096 * i);
    }

    std::vector<std::string> plan_command{
        NEOTAPE_PLAN,   "-C", input.string(), "-o", plan.string(),
        "--slice-size", "1M"};
    plan_command.insert(plan_command.end(), names.begin(), names.end());
    require_success(Process::run(ProcessOptions{plan_command}, 60s));

    std::vector<std::string> const archive_command{
        NEOTAPE_ARCHIVER,
        "--listen",
        "unix://" + archiver_socket.string(),
        "--plan",
        plan.string(),
        "--volume-block-size",
        "64K",
        "--archive-name",
        "resume-volumes",
        "--resume-file"};
    auto write_to = [&](const fs::path &spool,
                        std::vector<std::string> extra) {
        std::vector<std::string> command{
            NEOTAPE_WRITE, "--source", "unix://" + archiver_socket.string(),
            "--target", "spool:" + spool.string()};
        command.insert(command.end(), extra.begin(), extra.end());
        return Process::run(ProcessOptions{command}, 60s);
    };
    {
        auto command = archive_command;
        command.push_back(resume.string());
        Process archiver{ProcessOptions{command}};
        REQUIRE(wait_for_unix_socket(archiver_socket, archiver, 5s));
        // Each volume holds about two slices. The second capacity limit
        // stands in for the failure: it stops the writer inside a slice.
        for (const fs::path &spool : {volume_one, volume_two}) {
            ProcessResult const writer =
                write_to(spool, {"--max-volume-bytes", "2200K"});
            INFO(writer.standard_error);
            REQUIRE(writer.exit_code == 3);
        }
        archiver.terminate();
    }
    fs::remove(archiver_socket);

    // A resume point holds totals from the start of the archive. A later
    // volume alone cannot supply them.
    ProcessResult const partial = Process::run(
        ProcessOptions{{NEOTAPE_SCAN, "--source",
                        "spool:" + volume_two.string(), "--resume-output",
                        rebuilt.string()}},
        30s);
    INFO(partial.standard_error);
    REQUIRE(partial.exit_code == 1);
    REQUIRE_FALSE(fs::exists(rebuilt));

    require_success(Process::run(
        ProcessOptions{{NEOTAPE_SCAN, "--source",
                        "spool:" + volume_one.string(), "--source",
                        "spool:" + volume_two.string(), "--resume-output",
                        rebuilt.string()}},
        30s));
    // The archiver recorded these records while it built the archive.
    std::string const recorded = read_file(resume);
    std::string const scanned = read_file(rebuilt);
    size_t const recorded_slices = recorded.find("/slice/");
    size_t const scanned_slices = scanned.find("/slice/");
    REQUIRE(recorded_slices != std::string::npos);
    REQUIRE(scanned_slices != std::string::npos);
    REQUIRE(recorded.substr(recorded_slices) == scanned.substr(scanned_slices));

    // /slice/<slice>/<global_seq>/<volume>/...: the interrupted slice
    // starts on the second volume, after slices that both volumes hold.
    std::string const last_record =
        recorded.substr(recorded.rfind("/slice/") + 7);
    size_t const slice_end = last_record.find('/');
    size_t const seq_end = last_record.find('/', slice_end + 1);
    size_t const volume_end = last_record.find('/', seq_end + 1);
    uint64_t const resume_slice = std::stoull(last_record.substr(0, slice_end));
    REQUIRE(last_record.substr(seq_end + 1, volume_end - seq_end - 1) == "2");
    REQUIRE(resume_slice >= 3);

    // Position the medium: drop the slice that was being written.
    size_t removed = 0;
    for (const auto &path : neotape::test::spool_files(volume_two)) {
        if (neotape::test::first_slice_seq_num(path) == resume_slice) {
            fs::remove(path);
            ++removed;
        }
    }
    REQUIRE(removed == 1);

    {
        auto command = archive_command;
        command.push_back(rebuilt.string());
        Process archiver{ProcessOptions{command}};
        REQUIRE(wait_for_unix_socket(archiver_socket, archiver, 5s));
        require_success(write_to(volume_two, {"--resume-mode"}));
        require_success(archiver.wait(60s));
    }

    Process extractor(ProcessOptions{{NEOTAPE_EXTRACTOR, "--listen",
                                      "unix://" + extractor_socket.string(),
                                      "-o", restored.string()}});
    REQUIRE(wait_for_unix_socket(extractor_socket, extractor, 5s));
    for (const fs::path &spool : {volume_one, volume_two}) {
        require_success(Process::run(
            ProcessOptions{{NEOTAPE_READ, "--source", "spool:" + spool.string(),
                            "--connect",
                            "unix://" + extractor_socket.string()}},
            60s));
    }
    require_success(extractor.wait(60s));

    fs::path const output = temporary.path() / "restored-output";
    extract_pax(restored, output);
    for (const std::string &name : names) {
        CAPTURE(name);
        REQUIRE(read_file(input / name) == read_file(output / name));
    }
}

TEST_CASE("scan --resume-output reports the volume of the last copy of a "
          "slice start",
          "[integration][resume][multi-volume]") {
    // A writer can commit the first frame of a slice at the end of a volume
    // while its ACK does not reach the archiver. The archiver then sends
    // the frame again for the next volume and records that volume when the
    // ACK arrives. The volumes here have that layout.
    TemporaryDirectory temporary;
    fs::path const volume_one = temporary.path() / "volume-one";
    fs::path const volume_two = temporary.path() / "volume-two";
    neotape::FrameBuilder builder(4096, "00000000-0000-4000-8000-000000000321",
                                  "replayed-start");
    // Two frames for each slice.
    std::vector<std::byte> const payload(builder.payload_capacity() + 16,
                                         std::byte{0x5a});
    auto frames_of = [&](uint64_t slice) {
        builder.begin_channel(slice);
        auto frames = builder.feed(payload);
        for (auto &frame : builder.flush())
            frames.push_back(std::move(frame));
        REQUIRE(frames.size() == 2);
        return frames;
    };
    auto const slice0 = frames_of(0);
    auto const slice1 = frames_of(1);
    auto write_tape_file =
        [](const fs::path &spool, unsigned number, uint64_t volume,
           std::initializer_list<const neotape::BuiltFrame *> frames) {
            fs::create_directories(spool);
            std::ofstream out(spool / std::format("NT{:06}.NTS", number),
                              std::ios::binary);
            for (const neotape::BuiltFrame *frame : frames) {
                auto record = frame->record;
                neotape::patch_volume_seq_num(record, volume);
                out.write(reinterpret_cast<const char *>(record.data()),
                          static_cast<std::streamsize>(record.size()));
            }
            REQUIRE(out.good());
        };
    write_tape_file(volume_one, 0, 1, {&slice0[0], &slice0[1]});
    write_tape_file(volume_one, 1, 1, {&slice1[0]});
    write_tape_file(volume_two, 0, 2, {&slice1[0], &slice1[1]});

    // The fields of the only /slice/ record:
    // /slice/<slice>/<global_seq>/<volume>/<content_bytes>/<chain_blake3>
    auto slice_record = [&](std::vector<std::string> sources) {
        fs::path const output = temporary.path() / "rebuilt";
        std::vector<std::string> command{NEOTAPE_SCAN, "--resume-output",
                                         output.string()};
        for (const std::string &source : sources) {
            command.emplace_back("--source");
            command.push_back("spool:" + source);
        }
        require_success(Process::run(ProcessOptions{command}, 30s));
        std::string const text = read_file(output);
        size_t const start = text.find("/slice/");
        REQUIRE(start != std::string::npos);
        REQUIRE(text.find("/slice/", start + 1) == std::string::npos);
        std::string const record =
            text.substr(start + 7, text.find('\0', start) - start - 7);
        std::vector<std::string> fields;
        std::istringstream stream(record);
        for (std::string field; std::getline(stream, field, '/');)
            fields.push_back(field);
        REQUIRE(fields.size() == 5);
        return fields;
    };
    auto const first_copy = slice_record({volume_one.string()});
    auto const both = slice_record({volume_one.string(), volume_two.string()});

    // Slice 1 starts at global frame 2, after the payload of slice 0.
    REQUIRE(first_copy[0] == "1");
    REQUIRE(first_copy[1] == "2");
    REQUIRE(first_copy[2] == "1");
    REQUIRE(first_copy[3] == std::to_string(payload.size()));
    REQUIRE(both[2] == "2");
    // The repeated frame changes the volume only.
    REQUIRE(both[0] == first_copy[0]);
    REQUIRE(both[1] == first_copy[1]);
    REQUIRE(both[3] == first_copy[3]);
    REQUIRE(both[4] == first_copy[4]);
}

TEST_CASE("a resume file without slice records restarts the same archive",
          "[integration][plan][resume][socket]") {
    TemporaryDirectory temporary;
    fs::path const input = temporary.path() / "input";
    fs::path const plan = temporary.path() / "plan";
    fs::path const resume = temporary.path() / "resume";
    fs::path const socket = temporary.path() / "archiver.sock";
    fs::create_directory(input);
    write_pattern(input / "blob.bin", 1024 * 1024);
    require_success(
        Process::run(ProcessOptions{{NEOTAPE_PLAN, "-C", input.string(), "-o",
                                     plan.string(), "blob.bin"}},
                     60s));
    std::vector<std::string> const archive_command{NEOTAPE_ARCHIVER,
                                                   "--listen",
                                                   "unix://" + socket.string(),
                                                   "--plan",
                                                   plan.string(),
                                                   "--volume-block-size",
                                                   "64K",
                                                   "--resume-file",
                                                   resume.string()};

    // Returns the writer's exit status and the UUID found on the spool.
    auto write_spool = [&](const fs::path &spool, bool interrupt) {
        Process archiver{ProcessOptions{archive_command}};
        REQUIRE(wait_for_unix_socket(socket, archiver, 5s));
        std::vector<std::string> writer{NEOTAPE_WRITE, "--source",
                                        "unix://" + socket.string(), "--target",
                                        "spool:" + spool.string()};
        if (interrupt)
            writer.insert(writer.end(), {"--max-volume-bytes", "300K"});
        ProcessResult const written = Process::run(ProcessOptions{writer}, 30s);
        INFO(written.standard_error);
        REQUIRE(written.exit_code == (interrupt ? 3 : 0));
        if (interrupt)
            archiver.terminate();
        else
            require_success(archiver.wait(30s));
        fs::remove(socket);
        ProcessResult const scan =
            Process::run(ProcessOptions{{NEOTAPE_SCAN, "--source",
                                         "spool:" + spool.string()}},
                         30s);
        require_success(scan);
        size_t const at = scan.standard_output.find("archive_uuid=");
        REQUIRE(at != std::string::npos);
        return scan.standard_output.substr(at + 13, 36);
    };

    std::string const first = write_spool(temporary.path() / "one", true);
    std::string const header = read_file(resume);
    // The run stopped inside slice 0, before any slice start was recorded.
    REQUIRE(header.find("/slice/") == std::string::npos);
    REQUIRE(header.find("/archive_uuid/" + first) != std::string::npos);

    REQUIRE(write_spool(temporary.path() / "two", false) == first);
    std::string const completed = read_file(resume);
    REQUIRE(completed.starts_with(header));
    REQUIRE(completed.find("/archive_end/", header.size()) == header.size());

    // A completed archive is not written a second time.
    ProcessResult const refused =
        Process::run(ProcessOptions{archive_command}, 30s);
    INFO(refused.standard_error);
    REQUIRE(refused.exit_code == 1);
    REQUIRE(read_file(resume) == completed);
}

TEST_CASE("planner keeps each hardlink record in the slice of its target",
          "[integration][plan][hardlink]") {
    TemporaryDirectory temporary;
    fs::path const input = temporary.path() / "input";
    fs::path const plan = temporary.path() / "plan";
    fs::create_directory(input);
    // Three targets of 96 KiB with 128 KiB slices: the targets cannot share
    // one slice, and every link is listed after all targets.
    std::vector<std::string> names;
    for (const char *name : {"a", "b", "c"}) {
        names.push_back(std::string(name) + ".bin");
        write_pattern(input / names.back(), 96 * 1024);
    }
    for (const char *name : {"a", "b", "c"}) {
        names.push_back(std::string(name) + "-link.bin");
        fs::create_hard_link(input / (std::string(name) + ".bin"),
                             input / names.back());
    }
    std::vector<std::string> command{NEOTAPE_PLAN, "-C", input.string(), "-o",
                                     plan.string(), "-s",  "128K"};
    command.insert(command.end(), names.begin(), names.end());
    require_success(Process::run(ProcessOptions{command}, 30s));

    // The default metadata buffer holds this tree, so no link becomes a
    // standalone entry.
    std::string const plan_bytes = read_file(plan);
    REQUIRE(require_hardlinks_within_slice(plan_bytes) == 3);
    // Each of the three targets has two names, and no other record has a
    // link count.
    size_t counts = 0, counts_of_two = 0;
    for (size_t at = plan_bytes.find("/nlink/"); at != std::string::npos;
         at = plan_bytes.find("/nlink/", at + 1)) {
        ++counts;
        counts_of_two +=
            plan_bytes.compare(at, 10, std::string("/nlink/2\0\n", 10)) == 0;
    }
    REQUIRE(counts == 3);
    REQUIRE(counts_of_two == 3);
}

TEST_CASE("planner emits self-contained standalone entries when eviction splits "
          "hardlinks across slices",
          "[integration][plan][hardlink]") {
    TemporaryDirectory temporary;
    fs::path const input = temporary.path() / "input";
    fs::path const plan = temporary.path() / "plan";
    fs::create_directory(input);
    write_pattern(input / "first.bin", 128 * 1024);
    write_pattern(input / "middle.bin", 128 * 1024);
    fs::create_hard_link(input / "first.bin", input / "split-link.bin");

    // Tiny metadata buffer (-m 1) forces immediate eviction of sealed slice 0
    // before split-link.bin is scanned, preventing any cross-slice hardlink.
    require_success(Process::run(
        ProcessOptions{{NEOTAPE_PLAN, "-C", input.string(), "-o", plan.string(),
                        "-s", "64K", "-m", "1", "first.bin", "middle.bin",
                        "split-link.bin"}},
        30s));

    std::string const plan_bytes = read_file(plan);
    REQUIRE(plan_bytes.find("/h/") == std::string::npos);

    fs::path const prefix = temporary.path() / "slice-";
    require_success(Process::run(
        ProcessOptions{{NEOTAPE_MT_PAX, "--plan", plan.string(),
                        "--slice-output-prefix", prefix.string()}},
        30s));

    fs::path const out_last = temporary.path() / "out-last";
    extract_pax(temporary.path() / "slice-000002.pax", out_last);
    REQUIRE(read_file(out_last / "split-link.bin") ==
            read_file(input / "first.bin"));
}

TEST_CASE("catalog spanning multiple volumes is reconstructed in volume order "
          "and archive digest is reproducible",
          "[integration][plan][catalog][socket]") {
    TemporaryDirectory temporary;
    fs::path const input = temporary.path() / "input";
    fs::path const plan = temporary.path() / "plan";
    fs::path const seed_resume = temporary.path() / "seed.resume";
    fs::path const vol1 = temporary.path() / "vol1";
    fs::path const vol2 = temporary.path() / "vol2";
    fs::path const sock1 = temporary.path() / "arch1.sock";
    fs::path const sock2 = temporary.path() / "arch2.sock";
    fs::create_directory(input);

    std::vector<std::string> plan_args{NEOTAPE_PLAN, "-H", "-C",
                                       input.string(), "-o", plan.string()};
    for (int i = 0; i < 80; ++i) {
        std::string const name =
            std::format("entry-{:02}-with-a-reasonably-long-name.txt", i);
        std::ofstream(input / name) << "catalog spanning test " << i << '\n';
        plan_args.push_back(name);
    }
    require_success(Process::run(ProcessOptions{plan_args}, 30s));
    REQUIRE(fs::file_size(plan) > 10000);

    // Seed a shared header-only resume file so both runs share archive_uuid
    // and can be compared directly via archive_digest as well as pax bytes.
    {
        fs::path const seed_sock = temporary.path() / "seed.sock";
        Process seed_archiver(ProcessOptions{
            {NEOTAPE_ARCHIVER, "--listen", "unix://" + seed_sock.string(),
             "--volume-block-size", "4096", "--created-utc", "none", "--plan",
             plan.string(), "--resume-file", seed_resume.string()}});
        REQUIRE(wait_for_unix_socket(seed_sock, seed_archiver, 5s));
        ProcessResult const stop_early = Process::run(
            ProcessOptions{{NEOTAPE_WRITE, "--source",
                            "unix://" + seed_sock.string(), "--target", "null",
                            "--max-volume-bytes", "4096"}},
            30s);
        REQUIRE(stop_early.exit_code == 3);
        seed_archiver.terminate();
    }

    auto run_archive = [&](const fs::path &sock, const fs::path &resume_copy,
                           const fs::path &v1, const fs::path &v2) {
        fs::copy_file(seed_resume, resume_copy,
                      fs::copy_options::overwrite_existing);
        Process archiver(ProcessOptions{
            {NEOTAPE_ARCHIVER, "--listen", "unix://" + sock.string(),
             "--volume-block-size", "4096", "--created-utc", "none", "--plan",
             plan.string(), "--resume-file", resume_copy.string()}});
        REQUIRE(wait_for_unix_socket(sock, archiver, 5s));
        ProcessResult const w1 = Process::run(
            ProcessOptions{{NEOTAPE_WRITE, "--source",
                            "unix://" + sock.string(), "--target",
                            "spool:" + v1.string(), "--output-buffer-size",
                            "8M", "--max-volume-bytes", "8192"}},
            30s);
        INFO(w1.standard_error);
        REQUIRE(w1.exit_code == 3);
        require_success(Process::run(
            ProcessOptions{{NEOTAPE_WRITE, "--source",
                            "unix://" + sock.string(), "--target",
                            "spool:" + v2.string(), "--output-buffer-size",
                            "8M"}},
            30s));
        require_success(archiver.wait(30s));
    };

    run_archive(sock1, temporary.path() / "resume1", vol1, vol2);

    ProcessResult const incomplete_catalog = Process::run(
        ProcessOptions{{NEOTAPE_CATALOG, "--source", "spool:" + vol1.string()}},
        30s);
    REQUIRE(incomplete_catalog.exit_code == 1);

    ProcessResult const multi_catalog = Process::run(
        ProcessOptions{{NEOTAPE_CATALOG, "--source", "spool:" + vol1.string(),
                        "--source", "spool:" + vol2.string()}},
        30s);
    require_success(multi_catalog);
    REQUIRE(multi_catalog.standard_output == read_file(plan));

    // Mutate file permissions on disk and re-archive the same plan: both the
    // end-to-end archive_digest and the restored ch_content pax stream must
    // match bit-for-bit.
    ::chmod((input / "entry-00-with-a-reasonably-long-name.txt").c_str(), 0600);
    fs::path const v1_again = temporary.path() / "vol1-again";
    fs::path const v2_again = temporary.path() / "vol2-again";
    run_archive(sock2, temporary.path() / "resume2", v1_again, v2_again);

    auto inspect_digest = [](const fs::path &spool) {
        ProcessResult const res = Process::run(
            ProcessOptions{{NEOTAPE_INSPECT, "--source",
                            "spool:" + spool.string()}},
            30s);
        require_success(res);
        std::string const combined = res.standard_output + res.standard_error;
        size_t const pos = combined.find("Archive digest:");
        REQUIRE(pos != std::string::npos);
        size_t const eol = combined.find('\n', pos);
        return combined.substr(pos, eol - pos);
    };
    REQUIRE(inspect_digest(vol2) == inspect_digest(v2_again));

    auto restore_two_volumes = [&](const fs::path &ext_sock,
                                   const fs::path &v1, const fs::path &v2,
                                   const fs::path &pax_out) {
        Process extractor(ProcessOptions{
            {NEOTAPE_EXTRACTOR, "--listen", "unix://" + ext_sock.string(), "-o",
             pax_out.string()}});
        REQUIRE(wait_for_unix_socket(ext_sock, extractor, 5s));
        require_success(Process::run(
            ProcessOptions{{NEOTAPE_READ, "--source", "spool:" + v1.string(),
                            "--connect", "unix://" + ext_sock.string()}},
            30s));
        require_success(Process::run(
            ProcessOptions{{NEOTAPE_READ, "--source", "spool:" + v2.string(),
                            "--connect", "unix://" + ext_sock.string()}},
            30s));
        require_success(extractor.wait(30s));
    };
    fs::path const restored1 = temporary.path() / "restored1.pax";
    fs::path const restored2 = temporary.path() / "restored2.pax";
    restore_two_volumes(temporary.path() / "ext1.sock", vol1, vol2, restored1);
    restore_two_volumes(temporary.path() / "ext2.sock", v1_again, v2_again,
                        restored2);
    REQUIRE(read_file(restored1) == read_file(restored2));
}

TEST_CASE("resume-mode --force overrides position guard on request",
          "[integration][plan][resume][socket]") {
    TemporaryDirectory temporary;
    fs::path const input = temporary.path() / "input";
    fs::path const plan = temporary.path() / "plan";
    fs::path const spool = temporary.path() / "spool";
    fs::path const resume = temporary.path() / "resume";
    fs::path const sock = temporary.path() / "arch.sock";
    fs::create_directory(input);
    for (int i = 0; i < 3; ++i) {
        write_pattern(input / ("f" + std::to_string(i) + ".bin"), 1024 * 1024);
    }
    require_success(Process::run(
        ProcessOptions{{NEOTAPE_PLAN, "-C", input.string(), "-o", plan.string(),
                        "--slice-size", "1M", "f0.bin", "f1.bin", "f2.bin"}},
        30s));

    std::vector<std::string> const arch_cmd{
        NEOTAPE_ARCHIVER, "--listen", "unix://" + sock.string(), "--plan",
        plan.string(),    "--volume-block-size", "64K", "--resume-file",
        resume.string()};
    {
        Process archiver{ProcessOptions{arch_cmd}};
        REQUIRE(wait_for_unix_socket(sock, archiver, 5s));
        ProcessResult const w = Process::run(
            ProcessOptions{{NEOTAPE_WRITE, "--source", "unix://" + sock.string(),
                            "--target", "spool:" + spool.string(),
                            "--max-volume-bytes", "2200K"}},
            30s);
        REQUIRE(w.exit_code == 3);
        archiver.terminate();
    }
    fs::remove(sock);

    // Without removing the interrupted slice file, --resume-mode --force
    // bypasses the guard and completes the write.
    Process archiver{ProcessOptions{arch_cmd}};
    REQUIRE(wait_for_unix_socket(sock, archiver, 5s));
    require_success(Process::run(
        ProcessOptions{{NEOTAPE_WRITE, "--source", "unix://" + sock.string(),
                        "--target", "spool:" + spool.string(), "--resume-mode",
                        "--force"}},
        30s));
    require_success(archiver.wait(30s));
}
