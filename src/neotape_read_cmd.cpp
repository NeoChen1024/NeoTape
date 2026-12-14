#include "neotape/common.hpp"
#include "neotape/format.hpp"
#include "neotape/media.hpp"
#include "neotape/socket_util.hpp"
#include "neotape/tape.hpp"
#include "neotape/tcp_protocol.hpp"

#include <cerrno>
#include <csignal>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <fcntl.h>
#include <filesystem>
#include <format>
#include <getopt.h>
#include <iostream>
#include <memory>
#include <optional>
#include <unistd.h>
#include <vector>

namespace {

using neotape::fail;
using neotape::usage_error;

using neotape::connect_to_server;
using neotape::FdGuard;
using neotape::socket_readable;
using neotape::tcp::Message;
using neotape::tcp::MessageType;
using std::format;
using std::string;
using std::vector;

using SourceLocator = neotape::MediaLocator;
using neotape::parse_media;

struct Options {
    SourceLocator source;
    string connect_address;
};

void usage(const char *prog) {
    std::cerr << format(
        "usage: {} -s|--source <tape:/dev/nst0|spool:./dir>\n"
        "       -c|--connect <tcp://host:port|unix://path> [-h]\n",
        prog);
}

Options parse_args(int argc, char **argv) {
    static const struct option long_opts[] = {
        {"source", required_argument, nullptr, 's'},
        {"connect", required_argument, nullptr, 'c'},
        {"help", no_argument, nullptr, 'h'},
        {nullptr, 0, nullptr, 0}};

    Options opts;
    int c = 0;
    while ((c = getopt_long(argc, argv, "s:c:h", long_opts, nullptr)) != -1) {
        switch (c) {
        case 's':
            opts.source = parse_media(optarg);
            break;
        case 'c':
            opts.connect_address = optarg;
            break;
        case 'h':
            usage(argv[0]);
            std::exit(0);
        case '?':
            std::exit(2);
        }
    }

    if (opts.source.kind == SourceLocator::none) {
        usage_error("--source is required");
    }
    if (opts.connect_address.empty()) {
        usage_error("--connect is required");
    }

    return opts;
}

} // namespace

int main(int argc, char **argv) {
    neotape::program_name = "neotape-read";
    std::signal(SIGPIPE, SIG_IGN);

    try {
        Options opts = parse_args(argc, argv);

        neotape::RecordReader reader(opts.source);

        FdGuard const fd_guard(connect_to_server(opts.connect_address));
        int const fd = fd_guard.fd;

        uint64_t record_count = 0;
        uint64_t filemark_count = 0;
        uint64_t skipped_prefix_records = 0;
        uint64_t credits = 0;
        std::deque<uint64_t> pending_acks;
        bool saw_neotape_frame = false;
        bool stop_reading_media = false;
        bool sent_archive_end = false;

        // Tell the extractor why the connection ends. The extractor can
        // already be gone, so a failed send does not change the outcome.
        auto reject = [&](const string &text) {
            try {
                neotape::send_error(fd, text.c_str());
            } catch (const std::exception &) {
            }
            fail(text);
        };

        auto handle_message = [&](const Message &msg) {
            switch (msg.type) {
            case MessageType::next_frame: {
                auto const credit =
                    neotape::tcp::parse_next_frame_credit(msg.payload);
                if (!credit.has_value())
                    reject("invalid next_frame credit payload");
                if (!stop_reading_media) {
                    if (*credit > UINT64_MAX - credits)
                        reject("next_frame credit overflow");
                    credits += *credit;
                }
                break;
            }
            case MessageType::ack_frame: {
                if (msg.payload.size() != 8 || pending_acks.empty() ||
                    neotape::le64_from_bytes(msg.payload) !=
                        pending_acks.front()) {
                    reject("ack_frame does not match the sent record");
                }
                pending_acks.pop_front();
                break;
            }
            case MessageType::error:
                fail(neotape::error_payload_text(msg.payload,
                                                 "extractor reported error"));
            default:
                reject(format("unexpected message type {}",
                              static_cast<int>(msg.type)));
            }
        };

        auto fail_on_disconnect = [&] {
            if (!pending_acks.empty())
                fail("unexpected disconnect after frame_record");
            fail("unexpected disconnect before archive_end acknowledgement");
        };

        for (;;) {
            bool finished = false;
            while (socket_readable(fd)) {
                auto msg = neotape::tcp::read_message(fd);
                if (!msg) {
                    if ((sent_archive_end || stop_reading_media) &&
                        pending_acks.empty()) {
                        finished = true;
                        break;
                    }
                    fail_on_disconnect();
                }
                handle_message(*msg);
                if (stop_reading_media && !sent_archive_end &&
                    pending_acks.empty()) {
                    finished = true;
                    break;
                }
            }
            if (finished)
                break;

            if (stop_reading_media) {
                if (!sent_archive_end && pending_acks.empty())
                    break;
                auto msg = neotape::tcp::read_message(fd);
                if (!msg) {
                    if (sent_archive_end && pending_acks.empty())
                        break;
                    fail_on_disconnect();
                }
                handle_message(*msg);
                continue;
            }

            if (credits == 0 ||
                pending_acks.size() >= neotape::max_replay_window) {
                auto msg = neotape::tcp::read_message(fd);
                if (!msg)
                    fail_on_disconnect();
                handle_message(*msg);
                continue;
            }

            neotape::MediaRecord event;
            neotape::FrameHeader sent_header;
            for (;;) {
                event = reader.next();
                if (event.event == neotape::RecordEvent::end)
                    break;
                if (event.event == neotape::RecordEvent::filemark) {
                    ++filemark_count;
                    continue;
                }
                if (!saw_neotape_frame &&
                    !neotape::has_frame_magic(event.record.data(),
                                              event.record.size())) {
                    ++skipped_prefix_records;
                    continue;
                }
                // The first frame must parse; later unreadable records
                // are skipped and the extractor decides about the gap.
                try {
                    sent_header = neotape::parse_fixed_header(
                        reinterpret_cast<const uint8_t *>(event.record.data()),
                        event.record.size());
                } catch (const std::exception &error) {
                    if (!saw_neotape_frame)
                        throw;
                    std::cerr << format("neotape-read: unavailable record: {}\n",
                                        error.what());
                    continue;
                }
                saw_neotape_frame = true;
                break;
            }

            if (event.event == neotape::RecordEvent::end) {
                stop_reading_media = true;
                credits = 0;
                neotape::tcp::write_message(fd,
                                            Message{MessageType::tape_eof, {}});
                continue;
            }

            if (skipped_prefix_records != 0 && record_count == 0) {
                std::cerr << format(
                    "neotape-read: skipped {} non-NeoTape BOT records\n",
                    skipped_prefix_records);
            }

            --credits;
            pending_acks.push_back(sent_header.global_frame_seq_num);
            // Stop reading the medium immediately on archive_end so pipelined
            // credits cannot advance past a trailing filemark into a second
            // archive on the same tape.
            if (sent_header.channel_type == neotape::ChannelType::ARCHIVE_END) {
                sent_archive_end = true;
                stop_reading_media = true;
                credits = 0;
            }

            neotape::tcp::write_message(
                fd, Message{MessageType::frame_record, std::move(event.record)});
            ++record_count;
        }

        std::cerr << format(
            "neotape-read: volume complete: forwarded_frames={} "
            "filemarks={}\n",
            record_count, filemark_count);
        return 0;
    } catch (const std::exception &e) {
        fail(e.what());
    }
}
