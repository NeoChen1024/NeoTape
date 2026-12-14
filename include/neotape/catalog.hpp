#pragma once

#include "neotape/media.hpp"
#include "neotape/signature.hpp"
#include "neotape/validate.hpp"

#include <cstddef>
#include <functional>
#include <optional>
#include <streambuf>
#include <vector>

namespace neotape {

// Presents the leading ch_metadata stream of an archive as a byte stream.
// Reading stops at the stream's END frame, leaving a tape positioned right
// after it; nothing beyond the catalog is read.
class CatalogStreambuf : public std::streambuf {
  public:
    // Opens the volume with the given index. The catalog reader calls it for
    // index 0 at construction and for a later index only when the catalog
    // continues on that volume.
    using OpenVolume = std::function<RecordReader(std::size_t index)>;

    CatalogStreambuf(std::size_t volume_count, OpenVolume open_volume,
                     std::vector<SignifyPublicKey> verify_keys,
                     bool require_signed);

  protected:
    int_type underflow() override;

  private:
    void load_frame();

    std::size_t volume_count_;
    OpenVolume open_volume_;
    std::vector<SignifyPublicKey> verify_keys_;
    bool require_signed_;
    std::size_t volume_index_ = 0;
    std::optional<RecordReader> reader_;
    FrameValidator validator_;
    std::vector<std::byte> record_;
    bool saw_frame_ = false;
    // Reset for each volume: a foreign tape file can precede the frames on
    // every volume.
    bool saw_frame_on_volume_ = false;
    bool ended_ = false;
    bool warned_unverified_ = false;
};

} // namespace neotape
