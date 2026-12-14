#include "neotape/common.hpp"
#include "neotape/pax_writer.hpp"
#include "neotape/resume.hpp"
#include "neotape/signature.hpp"
#include "neotape/tcp_server.hpp"

#include <algorithm>
#include <csignal>
#include <cstdlib>
#include <format>
#include <getopt.h>
#include <iostream>
#include <memory>
#include <optional>
#include <stdexcept>
#include <string>
#include <string_view>
#include <vector>

namespace {

using neotape::fail;
using neotape::usage_error;

using std::format;
using std::string;

struct Options {
    string listen_address;
    std::optional<uint32_t> volume_block_size;
    std::optional<string> archive_name;
    std::optional<int64_t> created_utc;
    uint64_t retention_frame_count = 256;
    neotape::PaxWriterOptions pax;
    std::optional<bool> write_plan_catalog;
    std::optional<string> resume_file;
    std::optional<string> sign_secret_key_file;
    std::optional<string> sign_passphrase_file;
    bool debug = false;
};

bool parse_plan_write_mode(std::string_view text) {
    if (text == "no")
        return false;
    if (text == "slice0")
        return true;
    throw std::runtime_error(
        format("invalid plan write mode '{}': expected no or slice0", text));
}

void usage(const char *prog) {
    std::cerr << format(
        "usage:\n"
        "  {} -l|--listen <tcp://host:port|unix://path>\n"
        "       [-b|--volume-block-size <SIZE>] [-n|--archive-name <name>]\n"
        "       [-T|--created-utc <EPOCH|YYYY-MM-DDTHH:MM:SSZ|none>]\n"
        "       [-C <dir>] [-P <percent>] [-j|--io-thread <N>]\n"
        "       [-B|--output-buffer-size <SIZE>] [-p|--plan <file>]\n"
        "       [-w|--plan-write-mode no|slice0] [-E|--strict]\n"
        "       [-m|--metadata-buffer-size <SIZE>]\n"
        "       [-f|--resume-file <file>]\n"
        "       [-r|--retention-frame-count <N>]\n"
        "       [-k|--sign-secret-key <file.sec>]\n"
        "       [-K|--sign-passphrase-file <path>] [-v|-vv] [-x] [-d|--debug]\n"
        "       <path> [path...]\n"
        "SIZE accepts K, M, G, or T binary suffixes (for example 4M or 16G).\n",
        prog);
}

Options parse_args(int argc, char **argv) {
    static const struct option long_opts[] = {
        {"listen", required_argument, nullptr, 'l'},
        {"volume-block-size", required_argument, nullptr, 'b'},
        {"archive-name", required_argument, nullptr, 'n'},
        {"created-utc", required_argument, nullptr, 'T'},
        {"directory", required_argument, nullptr, 'C'},
        {"buffer-percent", required_argument, nullptr, 'P'},
        {"io-thread", required_argument, nullptr, 'j'},
        {"output-buffer-size", required_argument, nullptr, 'B'},
        {"metadata-buffer-size", required_argument, nullptr, 'm'},
        {"plan", required_argument, nullptr, 'p'},
        {"retention-frame-count", required_argument, nullptr, 'r'},
        {"strict", no_argument, nullptr, 'E'},
        {"verbose", no_argument, nullptr, 'v'},
        {"plan-write-mode", required_argument, nullptr, 'w'},
        {"resume-file", required_argument, nullptr, 'f'},
        {"one-file-system", no_argument, nullptr, 'x'},
        {"debug", no_argument, nullptr, 'd'},
        {"sign-secret-key", required_argument, nullptr, 'k'},
        {"sign-passphrase-file", required_argument, nullptr, 'K'},
        {"help", no_argument, nullptr, 'h'},
        {nullptr, 0, nullptr, 0}};

    Options opts;
    int c = 0;
    while ((c = getopt_long(argc, argv, "l:b:n:T:C:P:j:B:p:m:w:f:r:dk:K:Evxh",
                            long_opts, nullptr)) != -1) {
        try {
            switch (c) {
            case 'l':
                opts.listen_address = optarg;
                break;
            case 'b':
                opts.volume_block_size = static_cast<uint32_t>(
                    neotape::parse_size(optarg, "volume block size",
                                        std::numeric_limits<uint32_t>::max()));
                break;
            case 'n':
                opts.archive_name = optarg;
                break;
            case 'T':
                opts.created_utc = neotape::parse_created_utc_arg(optarg);
                break;
            case 'C':
                opts.pax.chdir_dir = optarg;
                break;
            case 'P':
                opts.pax.buffer_percent = static_cast<unsigned>(
                    neotape::parse_uint(optarg, "buffer percent", 0, 100));
                break;
            case 'v':
                opts.pax.verbose = std::min(opts.pax.verbose + 1, 2);
                break;
            case 'x':
                opts.pax.one_file_system = true;
                break;
            case 'E':
                opts.pax.strict = true;
                break;
            case 'B':
                opts.pax.output_buf_size = static_cast<size_t>(
                    neotape::parse_size(optarg, "output buffer size",
                                        std::numeric_limits<size_t>::max()));
                break;
            case 'j':
                opts.pax.io_thread = static_cast<unsigned>(
                    neotape::parse_uint(optarg, "I/O threads", 0,
                                        std::numeric_limits<unsigned>::max()));
                break;
            case 'p':
                opts.pax.plan_path = optarg;
                break;
            case 'm':
                opts.pax.plan_metadata_buffer_size =
                    neotape::parse_size(optarg, "metadata buffer size");
                break;
            case 'w':
                opts.write_plan_catalog = parse_plan_write_mode(optarg);
                break;
            case 'f':
                opts.resume_file = optarg;
                break;
            case 'r':
                opts.retention_frame_count =
                    static_cast<uint64_t>(neotape::parse_uint(
                        optarg, "retention frame count", 1,
                        neotape::max_replay_window));
                break;
            case 'd':
                opts.debug = true;
                break;
            case 'k':
                opts.sign_secret_key_file = optarg;
                break;
            case 'K':
                opts.sign_passphrase_file = optarg;
                break;
            case 'h':
                usage(argv[0]);
                std::exit(0);
            case '?':
                std::exit(2);
            }
        } catch (const std::exception &e) {
            std::cerr << format("neotape-archiver: {}\n", e.what());
            std::exit(2);
        }
    }

    while (optind < argc) {
        opts.pax.sources.emplace_back(argv[optind++]);
    }

    if (opts.listen_address.empty()) {
        fail("--listen is required");
    }
    if (opts.archive_name &&
        opts.archive_name->size() >= neotape::archive_label_size) {
        usage_error(format("--archive-name is longer than {} bytes",
                           neotape::archive_label_size - 1));
    }
    if (opts.sign_passphrase_file.has_value() &&
        !opts.sign_secret_key_file.has_value()) {
        fail("--sign-passphrase-file requires --sign-secret-key");
    }
    bool const has_plan = opts.pax.plan_path.has_value();
    bool const has_sources = !opts.pax.sources.empty();
    if (has_plan && has_sources) {
        fail("positional sources cannot be used with --plan");
    }
    if (!has_plan && opts.write_plan_catalog.has_value()) {
        fail("--plan-write-mode requires --plan");
    }
    if (!has_plan && opts.resume_file.has_value()) {
        fail("--resume-file requires --plan");
    }
    if (!has_plan && opts.pax.strict) {
        fail("--strict requires --plan");
    }
    if (!has_plan && !has_sources) {
        usage(argv[0]);
        std::exit(2);
    }

    return opts;
}

// Apply --resume-file: start a new resume file, or, when the file exists,
// continue the archive it describes from the last recorded slice start.
std::unique_ptr<neotape::ResumeLog>
setup_resume(const Options &opts, neotape::TcpArchiverOptions &server_opts) {
    using neotape::ResumeHeader;
    neotape::VolumeServerOptions &server = server_opts.server;
    const string &path = *opts.resume_file;
    string const key_id = server.frame_signer
                              ? neotape::hex_encode(server.frame_signer->key_id)
                              : string{};
    string const plan_hash = neotape::blake3_file_hex(*opts.pax.plan_path);

    if (!std::filesystem::exists(path)) {
        server.archive_uuid = neotape::make_uuid_v4();
        return std::make_unique<neotape::ResumeLog>(
            path, ResumeHeader{
                      .archive_uuid = *server.archive_uuid,
                      .block_size_kib = server.volume_block_size / 1024,
                      .created_utc = server_opts.created_utc,
                      .sign_key_id = key_id,
                      .plan_blake3 = plan_hash,
                      .archive_name = server_opts.archive_name,
                  });
    }

    neotape::ResumeState const state = neotape::read_resume_file(path);
    const ResumeHeader &header = state.header;
    if (state.archive_end)
        throw std::runtime_error(
            format("resume file {} belongs to a completed archive; use a new "
                   "file to archive again",
                   path));
    // No recorded slice start: slice 1 was never reached, so the archive
    // starts over under the same identity.
    std::optional<neotape::ResumePoint> const point =
        state.points.empty() ? std::nullopt
                             : std::optional(state.points.back());

    if (opts.volume_block_size &&
        *opts.volume_block_size / 1024 != header.block_size_kib)
        throw std::runtime_error(
            format("--volume-block-size differs from the resumed archive "
                   "({} KiB)",
                   header.block_size_kib));
    if (opts.archive_name && *opts.archive_name != header.archive_name)
        throw std::runtime_error(
            format("--archive-name differs from the resumed archive (\"{}\")",
                   neotape::escape_bytes_for_diagnostic(header.archive_name)));
    if (opts.created_utc && *opts.created_utc != header.created_utc)
        throw std::runtime_error(format(
            "--created-utc differs from the resumed archive ({})",
            neotape::format_created_utc(header.created_utc)));
    if (key_id != header.sign_key_id)
        throw std::runtime_error(format(
            "signing key differs from the resumed archive (was {})",
            header.sign_key_id.empty() ? "unsigned" : header.sign_key_id));
    if (header.plan_blake3.empty()) {
        neotape::write_diagnostic(
            format("neotape-archiver: warning: resume file {} has no plan "
                   "hash; cannot check that {} is the original plan",
                   path, opts.pax.plan_path->string()));
    } else if (header.plan_blake3 != plan_hash) {
        throw std::runtime_error(
            format("plan {} is not the plan the archive was started with",
                   opts.pax.plan_path->string()));
    }

    server.archive_uuid = header.archive_uuid;
    server_opts.archive_name = header.archive_name;
    server_opts.created_utc = header.created_utc;
    server.volume_block_size = header.block_size_kib * 1024;
    if (point) {
        server.first_global_seq = point->global_seq;
        server.initial_volume_seq_num = point->volume;
        server_opts.initial_content_bytes = point->content_bytes;
        server_opts.initial_archive_digest = point->archive_digest;
        server_opts.pax.first_slice = point->slice;
    }
    neotape::write_diagnostic(
        point ? format("neotape-archiver: resuming archive {} from slice {} "
                       "at global_seq={} on volume {}",
                       header.archive_uuid, point->slice, point->global_seq,
                       point->volume)
              : format("neotape-archiver: restarting archive {} from slice 0",
                       header.archive_uuid));
    return std::make_unique<neotape::ResumeLog>(path, state, point);
}

} // namespace

int main(int argc, char **argv) {
    neotape::program_name = "neotape-archiver";
    try {
        neotape::ensure_utf8_ctype_locale();
        Options opts = parse_args(argc, argv);
        neotape::g_debug = opts.debug;

        if (std::signal(SIGPIPE, SIG_IGN) == SIG_ERR) {
            fail("failed to ignore SIGPIPE");
        }

        neotape::TcpArchiverOptions server_opts;
        server_opts.server.listen_address = opts.listen_address;
        if (opts.volume_block_size)
            server_opts.server.volume_block_size = *opts.volume_block_size;
        server_opts.archive_name = opts.archive_name.value_or("archive");
        server_opts.created_utc =
            opts.created_utc.value_or(neotape::current_utc_seconds());
        server_opts.server.retention_frame_count = opts.retention_frame_count;
        server_opts.pax = opts.pax;
        if (opts.write_plan_catalog)
            server_opts.write_plan_catalog = *opts.write_plan_catalog;
        if (opts.sign_secret_key_file.has_value()) {
            server_opts.server.frame_signer = neotape::load_signify_secret_key(
                *opts.sign_secret_key_file,
                opts.sign_passphrase_file.has_value()
                    ? std::optional<string>(
                          neotape::read_signify_passphrase_file(
                              *opts.sign_passphrase_file))
                    : std::nullopt);
        }

        std::unique_ptr<neotape::ResumeLog> resume_log;
        if (opts.resume_file) {
            resume_log = setup_resume(opts, server_opts);
            server_opts.resume_log = resume_log.get();
        }

        neotape::VolumeServerSummary const summary =
            neotape::run_tcp_archiver(server_opts);
        if (resume_log)
            resume_log->archive_completed();
        neotape::write_diagnostic(
            format("neotape-archiver: archive complete: volumes={} "
                   "committed_frames={} frame_transmissions={} connections={} "
                   "uncommitted_disconnects={}",
                   summary.committed_volumes, summary.committed_frames,
                   summary.frame_transmissions, summary.connections,
                   summary.uncommitted_disconnects));
        return 0;
    } catch (const std::exception &e) {
        fail(e.what());
    }
}
