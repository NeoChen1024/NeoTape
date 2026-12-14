#include "neotape/volume_server.hpp"

#include "neotape/common.hpp"
#include "neotape/socket_util.hpp"
#include "neotape/tcp_protocol.hpp"
#include "neotape/thread_util.hpp"

#include <algorithm>
#include <cerrno>
#include <cstring>
#include <exception>
#include <format>
#include <iostream>
#include <mutex>
#include <optional>
#include <poll.h>
#include <stdexcept>
#include <string>
#include <sys/eventfd.h>
#include <sys/socket.h>
#include <system_error>
#include <thread>
#include <unistd.h>
#include <utility>

namespace neotape {

namespace {

using neotape::tcp::Message;
using neotape::tcp::MessageType;
using std::format;
using std::string;

bool handle_auth_challenge(int client, const VolumeServerOptions &opts,
                           const std::vector<std::byte> &payload) {
    if (payload.size() != auth_nonce_size) {
        send_error(client, format("auth_challenge payload must be {} bytes",
                                  auth_nonce_size)
                               .c_str());
        return false;
    }
    if (!opts.frame_signer.has_value()) {
        send_error(client, "auth challenge requires configured frame signer");
        return false;
    }

    AuthNonceBytes nonce{};
    std::ranges::transform(payload, nonce.begin(), std::to_integer<uint8_t>);
    DetachedSignatureBytes const signature =
        sign_auth_nonce(*opts.frame_signer, nonce);
    neotape::tcp::write_message(
        client, Message{MessageType::auth_response, bytes_payload(signature)});
    return true;
}

int process_ack_payload(int client, const VolumeServerOptions &opts,
                        VolumeServeState &state,
                        FrameRetentionBuffer &retention, bool &volume_committed,
                        std::optional<uint64_t> archive_end_seq,
                        uint64_t next_send_seq,
                        const std::vector<std::byte> &payload) {
    if (payload.size() != 8) {
        send_error(client, "ack_frame payload must be 8 bytes");
        return -1;
    }

    uint64_t const g = le64_from_bytes(payload);
    uint64_t const expected = state.next_unacked_global_frame();
    if (g != expected || g >= next_send_seq) {
        send_error(
            client,
            format("ack {} out of order; expected {}", g, expected).c_str());
        return -1;
    }

    if (!volume_committed) {
        volume_committed = true;
        NEOTAPE_DEBUG("{}: volume {} committed\n", opts.log_label,
                      state.next_volume_seq_num);
    }

    NEOTAPE_DEBUG("{}: ack frame global_seq={}\n", opts.log_label, g);
    state.last_acked_global_frame = g;
    state.has_acked_any_frame = true;
    retention.ack(g);
    if (opts.on_ack)
        opts.on_ack(g, state.next_volume_seq_num);
    if (archive_end_seq.has_value() && g >= *archive_end_seq) {
        NEOTAPE_DEBUG("{}: archive end acked\n", opts.log_label);
        return 1;
    }
    return 0;
}

} // namespace

VolumeRecordQueue::VolumeRecordQueue(std::size_t max_size)
    : queue_(max_size), changed_(::eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK)) {
    if (changed_.fd < 0) {
        throw std::system_error(errno, std::generic_category(), "eventfd");
    }
}

void VolumeRecordQueue::signal() {
    // The counter cannot reach its limit, and a full counter is readable
    // too, so a failed write loses nothing.
    uint64_t const one = 1;
    while (::write(changed_.fd, &one, sizeof one) < 0 && errno == EINTR) {
    }
}

bool VolumeRecordQueue::push(VolumeRecord record) {
    if (!queue_.push(std::move(record))) {
        return false;
    }
    signal();
    return true;
}

std::optional<VolumeRecord> VolumeRecordQueue::pop() { return queue_.pop(); }

void VolumeRecordQueue::close() {
    queue_.close();
    signal();
}

bool VolumeRecordQueue::wait_ready(int fd) {
    for (;;) {
        // Clear the signal before the look at the queue. A change after the
        // look sets the signal again, so the poll below does not miss it.
        uint64_t count = 0;
        while (::read(changed_.fd, &count, sizeof count) < 0 &&
               errno == EINTR) {
        }
        if (queue_.ready()) {
            return true;
        }
        pollfd fds[2] = {{fd, POLLIN, 0}, {changed_.fd, POLLIN, 0}};
        if (::poll(fds, 2, -1) < 0) {
            if (errno == EINTR) {
                continue;
            }
            throw std::system_error(errno, std::generic_category(), "poll");
        }
        if (fds[0].revents != 0) {
            return false;
        }
    }
}

void push_record(VolumeRecordQueue &queue, VolumeRecord record) {
    if (!queue.push(std::move(record))) {
        throw std::runtime_error("frame consumer disconnected");
    }
}

void push_frames(VolumeRecordQueue &queue, std::vector<BuiltFrame> frames) {
    for (auto &frame : frames) {
        push_record(queue, VolumeRecord{.record = std::move(frame.record),
                                        .global_seq_num = frame.global_seq_num,
                                        .tape_eof = false,
                                        .done = false});
    }
}

VolumeServeResult
serve_volume_client(int client, const VolumeServerOptions &opts,
                    const string &archive_uuid, VolumeServeState &state,
                    FrameRetentionBuffer &retention,
                    VolumeRecordQueue &frame_queue,
                    const std::function<string()> &get_error_text) {
    bool volume_committed = false;
    uint64_t frames_served = 0;
    uint64_t next_send_seq = state.next_unacked_global_frame();
    uint64_t peer_credits = 0;
    std::optional<uint64_t> archive_end_seq;
    bool pending_replay_tape_eof = false;
    auto disconnected = [&](std::string reason = {}) {
        return VolumeServeResult{false, volume_committed, frames_served,
                                 std::move(reason)};
    };
    auto completed = [&] {
        return VolumeServeResult{true, volume_committed, frames_served, {}};
    };

    auto outstanding_frames = [&]() -> uint64_t {
        uint64_t const acked_count = state.next_unacked_global_frame();
        return next_send_seq - acked_count;
    };

    // Process one client control message: -1 = error/disconnect, 0 = continue,
    // 1 = archive_end acknowledged.
    auto handle_request = [&](const Message &req) -> int {
        if (archive_end_seq.has_value() &&
            req.type != MessageType::ack_frame &&
            req.type != MessageType::next_frame) {
            send_error(client, "unexpected request after archive end");
            return -1;
        }
        switch (req.type) {
        case MessageType::next_frame: {
            auto const credit =
                neotape::tcp::parse_next_frame_credit(req.payload);
            if (!credit.has_value()) {
                send_error(client,
                           "next_frame payload must be 4-byte non-zero credit");
                return -1;
            }
            if (archive_end_seq.has_value()) {
                return 0;
            }
            if (*credit > UINT64_MAX - peer_credits) {
                send_error(client, "next_frame credit overflow");
                return -1;
            }
            peer_credits += *credit;
            return 0;
        }
        case MessageType::ack_frame:
            return process_ack_payload(client, opts, state, retention,
                                       volume_committed, archive_end_seq,
                                       next_send_seq, req.payload);
        case MessageType::tape_eof:
            send_error(client, "unexpected tape_eof request");
            return -1;
        case MessageType::auth_challenge:
            send_error(client, "auth_challenge must be the first request");
            return -1;
        case MessageType::auth_response:
            send_error(client, "unexpected auth_response request");
            return -1;
        default:
            send_error(client, "unexpected request type");
            return -1;
        }
    };

    // Accepts the ACKs that are in the receive queue after a send failed.
    // A writer that fills its volume sends its last ACK and stops reading,
    // possibly while a frame is in flight to it. Without those ACKs the next
    // volume starts with records that the previous volume holds. Returns true
    // if the ACK for archive_end is among them.
    auto accept_received_acks = [&]() -> bool {
        try {
            while (socket_readable(client)) {
                auto req = neotape::tcp::read_message(client);
                if (!req.has_value())
                    return false;
                if (req->type != MessageType::ack_frame)
                    continue;
                int const status = process_ack_payload(
                    client, opts, state, retention, volume_committed,
                    archive_end_seq, next_send_seq, req->payload);
                if (status != 0)
                    return status > 0;
            }
        } catch (const neotape::tcp::ConnectionError &) {
            // The connection is gone; what arrived before is accepted.
        }
        return false;
    };

    try {
        std::optional<Message> first_request =
            neotape::tcp::read_message(client);
        if (!first_request.has_value()) {
            return disconnected();
        }
        if (first_request->type == MessageType::auth_challenge) {
            if (!handle_auth_challenge(client, opts, first_request->payload)) {
                return disconnected();
            }
        } else {
            int const status = handle_request(*first_request);
            if (status < 0)
                return disconnected();
            if (status > 0)
                return completed();
        }

        for (;;) {
            while (socket_readable(client)) {
                auto req = neotape::tcp::read_message(client);
                if (!req.has_value()) {
                    return disconnected();
                }
                int const status = handle_request(*req);
                if (status < 0)
                    return disconnected();
                if (status > 0)
                    return completed();
            }

            if (archive_end_seq.has_value() || peer_credits == 0 ||
                outstanding_frames() >= opts.retention_frame_count) {
                auto req = neotape::tcp::read_message(client);
                if (!req.has_value()) {
                    return disconnected();
                }
                int const status = handle_request(*req);
                if (status < 0)
                    return disconnected();
                if (status > 0)
                    return completed();
                continue;
            }

            if (pending_replay_tape_eof) {
                pending_replay_tape_eof = false;
                --peer_credits;
                NEOTAPE_DEBUG("{}: replaying tape_eof\n", opts.log_label);
                neotape::tcp::write_message(client,
                                            Message{MessageType::tape_eof, {}});
                continue;
            }

            const RetainedFrame *retained = retention.find(next_send_seq);
            uint64_t seq = 0;
            std::vector<std::byte> record;
            if (retained != nullptr) {
                record = retained->record;
                seq = next_send_seq;
                FrameHeader const hdr = parse_fixed_header(
                    reinterpret_cast<const uint8_t *>(record.data()),
                    record.size());
                if (hdr.channel_type == ChannelType::ARCHIVE_END) {
                    archive_end_seq = seq;
                    peer_credits = 0;
                } else {
                    --peer_credits;
                    if (retained->trailing_tape_eof) {
                        pending_replay_tape_eof = true;
                    }
                }
            } else {
                // A writer that filled its volume closes its sending
                // direction and waits for this side to close. Without a
                // record to send, only the read at the top of the loop
                // sees that.
                if (!frame_queue.wait_ready(client))
                    continue;
                auto next = frame_queue.pop();
                if (!next.has_value()) {
                    string reason = get_error_text();
                    if (reason.empty()) {
                        reason = "frame queue closed";
                    }
                    send_error(client, reason.c_str());
                    return disconnected();
                }
                if (next->tape_eof) {
                    if (next_send_seq > state.first_global_seq) {
                        retention.mark_trailing_tape_eof(next_send_seq - 1);
                    }
                    --peer_credits;
                    NEOTAPE_DEBUG("{}: sending tape_eof\n", opts.log_label);
                    neotape::tcp::write_message(
                        client, Message{MessageType::tape_eof, {}});
                    continue;
                }
                if (next->done) {
                    uint64_t const ae_seq = next->global_seq_num;
                    auto ae_record = build_archive_end_record(
                        opts.volume_block_size, state.next_volume_seq_num,
                        archive_uuid, opts.archive_name, opts.created_utc,
                        opts.payload_kind, ae_seq, next->end_summary,
                        opts.frame_signer ? &*opts.frame_signer : nullptr);
                    retention.add(ae_seq, ae_record);
                    archive_end_seq = ae_seq;
                    peer_credits = 0;
                    neotape::tcp::write_message(
                        client, Message{MessageType::frame_record,
                                        std::move(ae_record)});
                    ++frames_served;
                    ++next_send_seq;
                    continue;
                }

                seq = next->global_seq_num;
                if (seq != next_send_seq) {
                    send_error(client, "requested frame is no longer retained");
                    return disconnected();
                }
                --peer_credits;
                record = std::move(next->record);
                retention.add(seq, record);
            }

            if (record.size() != opts.volume_block_size) {
                send_error(client, "frame size mismatch");
                return disconnected();
            }
            patch_volume_seq_num(
                record, state.next_volume_seq_num,
                opts.frame_signer ? &*opts.frame_signer : nullptr);
            NEOTAPE_DEBUG("{}: sending frame global_seq={}\n", opts.log_label,
                          seq);
            neotape::tcp::write_message(
                client, Message{MessageType::frame_record, std::move(record)});
            ++frames_served;
            ++next_send_seq;
        }
    } catch (const neotape::tcp::ConnectionError &e) {
        NEOTAPE_DEBUG("{}: client connection failed: {}\n", opts.log_label,
                      e.what());
        if (accept_received_acks())
            return completed();
        return disconnected(e.what());
    }

    return disconnected();
}

VolumeServerSummary run_volume_server(const VolumeServerOptions &opts,
                                      VolumeProducer producer) {
    if (!valid_block_size(opts.volume_block_size)) {
        throw std::runtime_error("invalid volume block size");
    }
    if (opts.retention_frame_count == 0 ||
        opts.retention_frame_count > max_replay_window) {
        throw std::runtime_error(format(
            "retention frame count must be from 1 to {}", max_replay_window));
    }

    int const listener = create_listener(opts.listen_address);
    FdGuard const listener_guard(listener);
    write_diagnostic(
        format("{}: listening on {}", opts.log_label, opts.listen_address));

    string const archive_uuid = opts.archive_uuid.value_or(make_uuid_v4());
    VolumeRecordQueue frame_queue(opts.queue_capacity);

    std::exception_ptr producer_error;
    string producer_error_text;
    std::mutex producer_error_mtx;

    auto capture_producer_error = [&](const string &text) {
        std::scoped_lock const lock(producer_error_mtx);
        if (!producer_error) {
            producer_error_text = text;
            producer_error = std::current_exception();
        }
    };

    auto get_error_text = [&]() -> string {
        std::scoped_lock const lock(producer_error_mtx);
        return producer_error_text;
    };

    auto check_producer_error = [&]() {
        std::scoped_lock const lock(producer_error_mtx);
        if (producer_error) {
            std::rethrow_exception(producer_error);
        }
    };

    std::thread producer_thread([&]() {
        try {
            producer(archive_uuid, frame_queue);
        } catch (const std::exception &e) {
            capture_producer_error(e.what());
            frame_queue.close();
        } catch (...) {
            capture_producer_error("unknown producer error");
            frame_queue.close();
        }
    });
    ThreadJoiner const producer_joiner(producer_thread);

    FrameRetentionBuffer retention(opts.retention_frame_count);
    VolumeServeState state{opts.initial_volume_seq_num, 0, false, false,
                           opts.first_global_seq};
    VolumeServerSummary summary;

    try {
        while (!state.archive_complete) {
            int const client = accept(listener, nullptr, nullptr);
            if (client < 0) {
                int const saved_errno = errno;
                throw std::runtime_error(
                    format("accept: {}", std::strerror(saved_errno)));
            }
            FdGuard const client_guard(client);
            ++summary.connections;
            NEOTAPE_DEBUG("{}: accepted connection for volume seq={}\n",
                          opts.log_label, state.next_volume_seq_num);

            uint64_t const committed_before = state.next_unacked_global_frame();
            VolumeServeResult const result =
                serve_volume_client(client, opts, archive_uuid, state,
                                    retention, frame_queue, get_error_text);
            summary.frame_transmissions += result.frame_transmissions;
            uint64_t const committed_after = state.next_unacked_global_frame();
            summary.committed_frames = committed_after - opts.first_global_seq;

            if (result.archive_complete) {
                if (result.volume_committed) {
                    ++summary.committed_volumes;
                }
                state.archive_complete = true;
            } else if (result.volume_committed) {
                ++summary.committed_volumes;
                write_diagnostic(
                    format("{}: volume committed: volume={} frames={} "
                           "committed_through_global_seq={} next_volume={}",
                           opts.log_label, state.next_volume_seq_num,
                           committed_after - committed_before,
                           state.last_acked_global_frame,
                           state.next_volume_seq_num + 1));
                ++state.next_volume_seq_num;
            } else {
                ++summary.uncommitted_disconnects;
                write_diagnostic(
                    format("{}: warning: client disconnected before commit{}; "
                           "retrying volume={}",
                           opts.log_label,
                           result.disconnect_reason.empty()
                               ? string()
                               : " (" + result.disconnect_reason + ")",
                           state.next_volume_seq_num));
            }
        }
    } catch (...) {
        frame_queue.close();
        producer_thread.join();
        check_producer_error();
        throw;
    }

    frame_queue.close();
    producer_thread.join();
    check_producer_error();
    return summary;
}

} // namespace neotape
