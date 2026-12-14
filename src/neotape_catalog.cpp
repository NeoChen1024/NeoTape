#include "neotape/catalog.hpp"

#include "neotape/format.hpp"

#include <format>
#include <iostream>
#include <stdexcept>
#include <utility>

namespace neotape {

CatalogStreambuf::CatalogStreambuf(std::size_t volume_count,
                                   OpenVolume open_volume,
                                   std::vector<SignifyPublicKey> verify_keys,
                                   bool require_signed)
    : volume_count_(volume_count), open_volume_(std::move(open_volume)),
      verify_keys_(std::move(verify_keys)), require_signed_(require_signed),
      reader_(std::in_place, open_volume_(0)) {}

CatalogStreambuf::int_type CatalogStreambuf::underflow() {
    while (!ended_) {
        load_frame();
        if (gptr() != egptr())
            return traits_type::to_int_type(*gptr());
    }
    return traits_type::eof();
}

void CatalogStreambuf::load_frame() {
    bool saw_filemark_after_frame = false;
    for (;;) {
        auto media = reader_->next();
        if (media.event == RecordEvent::filemark) {
            if (saw_frame_on_volume_)
                saw_filemark_after_frame = true;
            continue;
        }
        if (media.event == RecordEvent::end) {
            if (!saw_frame_)
                throw std::runtime_error("no NeoTape frame found");
            if (volume_index_ + 1 >= volume_count_) {
                throw std::runtime_error(
                    "catalog ends before its END frame; pass subsequent "
                    "--source volumes in order");
            }
            saw_filemark_after_frame = false;
            saw_frame_on_volume_ = false;
            validator_.begin_connection();
            reader_.emplace(open_volume_(++volume_index_));
            continue;
        }
        if (saw_filemark_after_frame) {
            throw std::runtime_error(
                "catalog ends at filemark before its END frame");
        }
        record_ = std::move(media.record);
        auto const *data = reinterpret_cast<const uint8_t *>(record_.data());
        if (!saw_frame_on_volume_ && !has_frame_magic(data, record_.size())) {
            // Recovery bundle or other foreign tape file ahead of the
            // frames. Each volume can have one.
            reader_->skip_file();
            continue;
        }
        saw_frame_on_volume_ = true;

        CheckedFrame const frame = check_frame(data, record_.size());
        FrameHeader const &header = frame.header;
        if (!saw_frame_) {
            if (header.global_frame_seq_num != 0)
                throw std::runtime_error(
                    std::format("this is not the start of an archive (global "
                                "frame {}); the catalog is at the start of the "
                                "first volume",
                                header.global_frame_seq_num));
            if (header.channel_type != ChannelType::CH_METADATA)
                throw std::runtime_error("archive has no catalog");
            saw_frame_ = true;
        } else if (header.channel_type != ChannelType::CH_METADATA) {
            throw std::runtime_error("catalog ends before its END frame");
        }
        if (auto error = validator_.validate(frame, data))
            throw std::runtime_error(*error);
        if (validator_.last_was_replay) {
            continue;
        }
        auto const signature =
            validate_frame_signature(header, verify_keys_, require_signed_);
        if (signature.error)
            throw std::runtime_error(*signature.error);
        if (signature.status == FrameSignatureStatus::signed_unverified &&
            !warned_unverified_) {
            std::cerr << "neotape-catalog: warning: signed frames are not "
                         "authenticated because no public key is "
                         "configured\n";
            warned_unverified_ = true;
        }

        ended_ = has_frame_flag_end(header.flags);
        char *const payload =
            reinterpret_cast<char *>(record_.data()) + fixed_header_size;
        setg(payload, payload, payload + header.frame_payload_size);
        return;
    }
}

} // namespace neotape
