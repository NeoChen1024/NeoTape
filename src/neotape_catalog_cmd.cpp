#include "neotape/catalog.hpp"
#include "neotape/common.hpp"
#include "neotape/format.hpp"
#include "neotape/media.hpp"
#include "neotape/plan.hpp"
#include "neotape/signature.hpp"

#include <cstdlib>
#include <format>
#include <fstream>
#include <getopt.h>
#include <iostream>
#include <optional>
#include <string>
#include <vector>

namespace {

using neotape::fail;
using neotape::usage_error;

using neotape::MediaLocator;
using std::format;
using std::string;
using std::vector;

enum class OutputMode { raw, list, summary };

struct Options {
    vector<MediaLocator> sources;
    std::optional<string> plan_path;
    OutputMode mode = OutputMode::raw;
    std::optional<string> output_path;
    bool require_signed = false;
    vector<string> verify_pubkey_paths;
    vector<neotape::SignifyPublicKey> verify_keys;
    uint64_t metadata_buffer_size = neotape::default_plan_metadata_buffer_size;
};

void usage(const char *prog) {
    std::cerr << format(
        "usage: {} (-s|--source <spool:./dir|tape:/dev/nst0>)... | "
        "-p|--plan <file>\n"
        "       [-l|--list | -u|--summary] [-o|--output <file>]\n"
        "       [-m|--metadata-buffer-size <SIZE>]\n"
        "       [-k|--verify-pubkey <file.pub>]... [-S|--require-signed]\n"
        "       [-h|--help]\n"
        "Prints the archive catalog (the plan file) unchanged unless --list\n"
        "or --summary is given. Repeat --source in volume order when the\n"
        "catalog spans multiple volumes. A tape source is read from its\n"
        "current position and is not rewound.\n",
        prog);
}

Options parse_args(int argc, char **argv) {
    static const struct option long_opts[] = {
        {"source", required_argument, nullptr, 's'},
        {"plan", required_argument, nullptr, 'p'},
        {"list", no_argument, nullptr, 'l'},
        {"summary", no_argument, nullptr, 'u'},
        {"output", required_argument, nullptr, 'o'},
        {"metadata-buffer-size", required_argument, nullptr, 'm'},
        {"verify-pubkey", required_argument, nullptr, 'k'},
        {"require-signed", no_argument, nullptr, 'S'},
        {"help", no_argument, nullptr, 'h'},
        {nullptr, 0, nullptr, 0}};

    Options opts;
    bool list = false;
    bool summary = false;
    int c = 0;
    while ((c = getopt_long(argc, argv, "s:p:luo:m:k:Sh", long_opts, nullptr)) !=
           -1) {
        switch (c) {
        case 's':
            opts.sources.push_back(neotape::parse_media(optarg));
            break;
        case 'p':
            opts.plan_path = optarg;
            break;
        case 'l':
            list = true;
            break;
        case 'u':
            summary = true;
            break;
        case 'o':
            opts.output_path = optarg;
            break;
        case 'm':
            try {
                opts.metadata_buffer_size =
                    neotape::parse_size(optarg, "metadata buffer size");
            } catch (const std::exception &error) {
                usage_error(error.what());
            }
            break;
        case 'k':
            opts.verify_pubkey_paths.emplace_back(optarg);
            break;
        case 'S':
            opts.require_signed = true;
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

    bool const has_source = !opts.sources.empty();
    if (has_source == opts.plan_path.has_value())
        usage_error("exactly one of --source and --plan is required");
    if (list && summary)
        usage_error("--list and --summary are mutually exclusive");
    if (!has_source &&
        (opts.require_signed || !opts.verify_pubkey_paths.empty()))
        usage_error("signature options require --source");
    if (opts.require_signed && opts.verify_pubkey_paths.empty())
        usage_error("--require-signed requires at least one --verify-pubkey");
    if (optind != argc)
        usage_error("unexpected positional arguments");
    opts.mode = list      ? OutputMode::list
                : summary ? OutputMode::summary
                          : OutputMode::raw;
    return opts;
}

string format_mtime(const std::optional<neotape::PlanTimestamp> &mtime) {
    return mtime ? neotape::format_utc_iso8601(mtime->sec) : "unspecified";
}

string owner_name(const string &name, std::optional<uint32_t> id) {
    if (!name.empty()) {
        return neotape::escape_bytes_for_diagnostic(name);
    }
    return id ? std::to_string(*id) : "-";
}

void print_list(neotape::PlanReader &records, std::ostream &output) {
    while (auto record = records.next()) {
        if (!record->entry)
            continue;
        const auto &e = *record->entry;
        output << format("{:>6} {} {:>14} {} {}/{} {}\n", e.slice, e.kind,
                         e.size, format_mtime(e.mtime),
                         owner_name(e.uname, e.uid), owner_name(e.gname, e.gid),
                         neotape::escape_bytes_for_diagnostic(e.path));
    }
}

// Slices are contiguous in a plan, so one running total is enough.
void print_summary(neotape::PlanReader &records, std::ostream &output) {
    uint64_t slices = 0, total_entries = 0, total_bytes = 0;
    uint64_t slice = 0, entries = 0, bytes = 0;
    auto const flush_slice = [&] {
        if (entries == 0)
            return;
        output << format("{:>6} {:>12} {:>16}\n", slice, entries, bytes);
        ++slices;
        total_entries += entries;
        total_bytes += bytes;
    };
    output << format("{:>6} {:>12} {:>16}\n", "slice", "entries", "bytes");
    while (auto record = records.next()) {
        if (!record->entry)
            continue;
        const auto &e = *record->entry;
        if (e.slice != slice) {
            flush_slice();
            slice = e.slice;
            entries = bytes = 0;
        }
        ++entries;
        bytes += e.size;
    }
    flush_slice();
    output << format("total: slices={} entries={} bytes={}\n", slices,
                     total_entries, total_bytes);
}

// A listing reads no source file, so a slice with more hardlink targets than
// the limit is shown with a warning and is not an error.
neotape::PlanReaderOptions reader_options(const Options &opts) {
    return {.metadata_buffer_size = opts.metadata_buffer_size,
            .on_unchecked_slice = [limit = opts.metadata_buffer_size](
                                      uint64_t slice) {
                neotape::write_diagnostic(format(
                    "neotape-catalog: warning: slice {} has more hardlink "
                    "targets than the metadata buffer of {} bytes can hold; "
                    "the hardlink records of such slices are not checked",
                    slice, limit));
            }};
}

void run(const Options &opts, std::istream &input, const string &input_name,
         std::ostream &output) {
    switch (opts.mode) {
    case OutputMode::raw: {
        vector<char> buffer(1024UL * 1024UL);
        while (input.read(buffer.data(),
                          static_cast<std::streamsize>(buffer.size())) ||
               input.gcount() > 0)
            output.write(buffer.data(), input.gcount());
        if (input.bad())
            throw std::runtime_error("read " + input_name + " failed");
        break;
    }
    case OutputMode::list: {
        neotape::PlanReader records(input, input_name, reader_options(opts));
        print_list(records, output);
        break;
    }
    case OutputMode::summary: {
        neotape::PlanReader records(input, input_name, reader_options(opts));
        print_summary(records, output);
        break;
    }
    }
    output.flush();
    if (!output)
        throw std::runtime_error("write output failed");
}

} // namespace

int main(int argc, char **argv) {
    neotape::program_name = "neotape-catalog";
    try {
        neotape::ensure_utf8_ctype_locale();
        Options opts = parse_args(argc, argv);
        for (const string &path : opts.verify_pubkey_paths)
            opts.verify_keys.push_back(neotape::load_signify_public_key(path));

        std::ofstream output_file;
        if (opts.output_path) {
            output_file.open(*opts.output_path, std::ios::binary);
            if (!output_file)
                fail(format("open {}: cannot write", *opts.output_path));
        }
        std::ostream &output = opts.output_path ? output_file : std::cout;

        if (opts.plan_path) {
            std::ifstream plan(*opts.plan_path, std::ios::binary);
            if (!plan)
                fail(format("open {}: cannot read", *opts.plan_path));
            run(opts, plan, *opts.plan_path, output);
        } else {
            neotape::CatalogStreambuf buffer(
                opts.sources.size(),
                [&](std::size_t index) {
                    return neotape::RecordReader(opts.sources[index]);
                },
                opts.verify_keys, opts.require_signed);
            std::istream catalog(&buffer);
            // Frame errors must reach the catch below, not turn into EOF.
            catalog.exceptions(std::ios::badbit);
            run(opts, catalog, "catalog", output);
        }
        return 0;
    } catch (const std::exception &e) {
        fail(e.what());
    }
}
