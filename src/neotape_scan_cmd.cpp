#include "neotape/common.hpp"
#include "neotape/format.hpp"
#include "neotape/media.hpp"
#include "neotape/resume.hpp"
#include "neotape/tape.hpp"
#include "neotape/validate.hpp"

#include <algorithm>
#include <cerrno>
#include <cstdlib>
#include <cstring>
#include <fcntl.h>
#include <filesystem>
#include <format>
#include <fstream>
#include <getopt.h>
#include <iostream>
#include <memory>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <unistd.h>
#include <vector>

namespace {

using neotape::fail;
using neotape::usage_error;

using neotape::FrameHeader;
using std::format;
using std::string;
using std::string_view;
using std::vector;

namespace fs = std::filesystem;

using SourceLocator = neotape::MediaLocator;
using neotape::parse_media;

string source_display(const SourceLocator &source) {
    switch (source.kind) {
    case SourceLocator::tape:
        return format("tape:{}", source.path);
    case SourceLocator::spool:
        return format("spool:{}", source.path);
    case SourceLocator::null_sink:
    case SourceLocator::none:
        break;
    }
    return source.path;
}

struct Options {
    SourceLocator source;
    bool verbose = false;
    std::optional<fs::path> resume_output;
};

struct FirstFrame {
    uint64_t tapefile_num = 0;
    FrameHeader header;
};

struct ArchiveEntry {
    string archive_uuid;
    string archive_label;
    uint64_t first_tapefile_num = 0;
};

void usage(const char *prog) {
    std::cerr << format("usage: {} -s|--source <spool:./dir|tape:/dev/nst0>\n"
                        "       [-r|--resume-output <file>] [-v|--verbose] "
                        "[-h|--help]\n",
                        prog);
}

Options parse_args(int argc, char **argv) {
    static const struct option long_opts[] = {
        {"source", required_argument, nullptr, 's'},
        {"resume-output", required_argument, nullptr, 'r'},
        {"verbose", no_argument, nullptr, 'v'},
        {"help", no_argument, nullptr, 'h'},
        {nullptr, 0, nullptr, 0}};

    Options opts;
    int c = 0;
    while ((c = getopt_long(argc, argv, "s:r:vh", long_opts, nullptr)) != -1) {
        switch (c) {
        case 's':
            opts.source = parse_media(optarg);
            break;
        case 'r':
            opts.resume_output = optarg;
            break;
        case 'v':
            opts.verbose = true;
            break;
        case 'h':
            usage(argv[0]);
            std::exit(0);
        case '?':
            std::exit(2);
        default:
            usage_error(format("unexpected option code {}", c));
        }
    }

    if (opts.source.kind == SourceLocator::none) {
        usage_error("--source is required");
    }
    if (optind != argc) {
        usage_error("unexpected positional arguments");
    }
    return opts;
}

template <typename Handler>
void record_first_frame(vector<string> &issues, uint64_t tapefile_num,
                        const uint8_t *data, std::size_t size,
                        string_view source_name, Handler &&handle) {
    try {
        FrameHeader const header = neotape::parse_fixed_header(data, size);
        handle(FirstFrame{tapefile_num, header});
    } catch (const std::exception &e) {
        issues.push_back(format("tapefile #{} ({}): {}", tapefile_num,
                                source_name, e.what()));
    }
}

template <typename Handler>
vector<string> scan_spool_source(const fs::path &root, Handler &&handle) {
    vector<string> issues;
    for (const auto &file : neotape::scan_spool_files(root)) {
        uint64_t const file_num = *neotape::spool_file_number(file);
        try {
            FrameHeader const header = neotape::read_spool_file_header(file);
            handle(FirstFrame{file_num, header});
        } catch (const std::exception &e) {
            issues.push_back(format("tapefile #{} ({}): {}", file_num,
                                    file.filename().string(), e.what()));
        }
    }
    return issues;
}

template <typename Handler>
vector<string> scan_tape_source(const string &path, bool verbose,
                                Handler &&handle) {
    vector<string> issues;
    neotape::RecordReader reader({SourceLocator::tape, path});
    bool saw_frame = false;
    for (;;) {
        auto record = reader.next();
        if (record.event == neotape::RecordEvent::end)
            break;
        if (record.event == neotape::RecordEvent::filemark)
            continue;
        if (!saw_frame && !neotape::has_frame_magic(record.record.data(),
                                                    record.record.size())) {
            if (verbose)
                std::cout << format("Tapefile #{}: non-NeoTape prefix\n",
                                    record.file_num);
            reader.skip_file();
            continue;
        }
        saw_frame = true;
        record_first_frame(
            issues, record.file_num,
            reinterpret_cast<const uint8_t *>(record.record.data()),
            record.record.size(), record.source_name, handle);
        reader.skip_file();
    }
    return issues;
}

// Full-record scan used only when rebuilding a resume file, so cumulative
// content bytes and the linear archive_digest chain at each slice boundary
// match what the archiver recorded.
template <typename Handler>
vector<string>
scan_for_resume(const SourceLocator &source, bool verbose,
                std::optional<FrameHeader> &resume_first,
                vector<neotape::ResumePoint> &resume_points,
                std::optional<uint64_t> &resume_archive_end, Handler &&handle) {
    vector<string> issues;
    neotape::RecordReader reader(source);
    neotape::FrameValidator validator;
    bool saw_frame = false;
    bool first_in_file = true;
    std::optional<uint64_t> last_slice;
    for (;;) {
        auto record = reader.next();
        if (record.event == neotape::RecordEvent::end)
            break;
        if (record.event == neotape::RecordEvent::filemark) {
            first_in_file = true;
            continue;
        }
        const auto *data =
            reinterpret_cast<const uint8_t *>(record.record.data());
        if (!saw_frame && !neotape::has_frame_magic(data, record.record.size())) {
            if (verbose && first_in_file)
                std::cout << format("Tapefile #{}: non-NeoTape prefix\n",
                                    record.file_num);
            reader.skip_file();
            first_in_file = true;
            continue;
        }
        neotape::CheckedFrame checked;
        try {
            checked = neotape::check_frame(data, record.record.size());
        } catch (const std::exception &e) {
            issues.push_back(format("tapefile #{} ({}): {}", record.file_num,
                                    record.source_name, e.what()));
            first_in_file = false;
            continue;
        }
        if (!saw_frame) {
            validator.seed_for_stream_start(checked.header);
            saw_frame = true;
        }
        if (first_in_file) {
            handle(FirstFrame{record.file_num, checked.header});
            first_in_file = false;
        }

        uint64_t const content_before = validator.observed_content_bytes;
        neotape::Hash const digest_before = validator.observed_archive_digest;
        if (auto err = validator.validate(checked, data)) {
            issues.push_back(format("tapefile #{} ({}): {}", record.file_num,
                                    record.source_name, *err));
            continue;
        }
        if (validator.last_was_replay)
            continue;

        const FrameHeader &header = checked.header;
        if (!resume_first)
            resume_first = header;
        if (header.channel_type == neotape::ChannelType::ARCHIVE_END) {
            resume_archive_end = header.global_frame_seq_num;
        } else {
            if (header.slice_seq_num > 0 &&
                (!last_slice || header.slice_seq_num != *last_slice)) {
                resume_points.push_back({
                    .slice = header.slice_seq_num,
                    .global_seq = header.global_frame_seq_num,
                    .volume = header.volume_seq_num,
                    .content_bytes = content_before,
                    .archive_digest = digest_before,
                });
            }
            last_slice = header.slice_seq_num;
        }
    }
    return issues;
}

ArchiveEntry *find_archive(vector<ArchiveEntry> &archives,
                           const FrameHeader &header) {
    auto it = std::ranges::find_if(archives, [&](const ArchiveEntry &entry) {
        return entry.archive_uuid == header.archive_uuid &&
               entry.archive_label == header.archive_label;
    });
    if (it == archives.end()) {
        return nullptr;
    }
    return &*it;
}

void print_new_archive(const FirstFrame &frame) {
    std::cout << format(
        "Archive first seen at tapefile #{}: archive_uuid={} "
        "archive_label=\"{}\" payload_kind={} created_utc={}\n",
        frame.tapefile_num, frame.header.archive_uuid,
        frame.header.archive_label,
        neotape::payload_kind_name(frame.header.payload_kind),
        neotape::format_created_utc(frame.header.created_utc));
}

void print_verbose_first_frame(const FirstFrame &frame, bool is_new_archive) {
    std::cout << format(
        "Tapefile #{}: channel={} global_frame_seq_num={} "
        "slice_seq_num={} channel_frame_seq_num={} archive_uuid={} "
        "archive_label=\"{}\" payload_kind={} created_utc={} new_archive={}\n",
        frame.tapefile_num,
        neotape::channel_type_name(frame.header.channel_type),
        frame.header.global_frame_seq_num, frame.header.slice_seq_num,
        frame.header.channel_frame_seq_num, frame.header.archive_uuid,
        frame.header.archive_label,
        neotape::payload_kind_name(frame.header.payload_kind),
        neotape::format_created_utc(frame.header.created_utc),
        is_new_archive ? "yes" : "no");
}

// Rebuild a resume file from the archive frames on the source. The plan hash
// is not stored separately from the slice 0 catalog, so it is left empty.
void write_resume_output(const fs::path &path,
                         const std::optional<FrameHeader> &first,
                         const vector<neotape::ResumePoint> &points,
                         std::optional<uint64_t> archive_end,
                         size_t archive_count) {
    if (archive_count != 1 || !first)
        throw std::runtime_error(
            format("--resume-output needs exactly one archive on the source; "
                   "found {}",
                   archive_count));
    string const key_id = neotape::has_frame_flag_signed(first->flags)
                              ? neotape::hex_encode(std::span<const uint8_t>(
                                    first->signature.data(), 8))
                              : string{};
    string text = neotape::encode_resume_header({
        .archive_uuid = first->archive_uuid,
        .block_size_kib = first->volume_block_size_kib,
        .created_utc = first->created_utc,
        .sign_key_id = key_id,
        .plan_blake3 = {},
        .archive_name = first->archive_label,
    });
    for (const auto &point : points)
        text += neotape::encode_resume_point(point);
    if (archive_end)
        text += neotape::encode_resume_archive_end(*archive_end);
    std::ofstream output(path, std::ios::binary | std::ios::trunc);
    output.write(text.data(), static_cast<std::streamsize>(text.size()));
    output.flush();
    if (!output)
        throw std::runtime_error("write " + path.string());
}

int do_scan(const Options &opts) {
    vector<ArchiveEntry> archives;
    uint64_t tapefiles_scanned = 0;
    std::optional<FrameHeader> resume_first;
    vector<neotape::ResumePoint> resume_points;
    std::optional<uint64_t> resume_archive_end;

    auto handle_first_frame = [&](const FirstFrame &frame) {
        ++tapefiles_scanned;
        bool const is_new_archive =
            find_archive(archives, frame.header) == nullptr;
        if (is_new_archive) {
            archives.push_back({frame.header.archive_uuid,
                                frame.header.archive_label,
                                frame.tapefile_num});
        }

        if (opts.verbose) {
            print_verbose_first_frame(frame, is_new_archive);
            return;
        }
        if (is_new_archive) {
            print_new_archive(frame);
        }
    };

    vector<string> issues;

    std::cout << format("Source: {}\n", source_display(opts.source));
    if (opts.resume_output) {
        issues = scan_for_resume(opts.source, opts.verbose, resume_first,
                                 resume_points, resume_archive_end,
                                 handle_first_frame);
    } else if (opts.source.kind == SourceLocator::spool) {
        issues =
            scan_spool_source(fs::path(opts.source.path), handle_first_frame);
    } else {
        issues = scan_tape_source(opts.source.path, opts.verbose,
                                  handle_first_frame);
    }

    if (opts.resume_output && issues.empty())
        write_resume_output(*opts.resume_output, resume_first, resume_points,
                            resume_archive_end, archives.size());

    std::cout << format("Unique archives found: {}\n", archives.size());
    std::cout << format("Tapefiles scanned: {}\n", tapefiles_scanned);

    if (issues.empty()) {
        return 0;
    }

    std::cerr << format("neotape-scan: {} issue{}\n", issues.size(),
                        issues.size() == 1 ? "" : "s");
    for (const string &issue : issues) {
        std::cerr << format("  - {}\n", issue);
    }
    return 1;
}

} // namespace

int main(int argc, char **argv) {
    neotape::program_name = "neotape-scan";
    try {
        Options const opts = parse_args(argc, argv);
        return do_scan(opts);
    } catch (const std::exception &e) {
        fail(e.what());
    }
}
