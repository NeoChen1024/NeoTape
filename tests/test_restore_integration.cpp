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
#include <iterator>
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
