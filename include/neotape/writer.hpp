#pragma once

#include "neotape/signature.hpp"
#include "neotape/tape.hpp"
#include <filesystem>
#include <functional>
#include <optional>
#include <span>

namespace neotape {

// Media is positioned/authenticated by the CLI before entering the session.
// A null device discards records; capacity includes any prewritten bundle.
class RecordSink {
  public:
    RecordSink(mt::TapeDevice *device, std::optional<uint64_t> capacity = {},
               uint64_t used = 0);
    bool write(std::span<const std::byte> record); // true: written, now at EOT
    void filemark();

  private:
    mt::TapeDevice *device_;
    std::optional<uint64_t> capacity_;
    uint64_t used_;
};

enum class WriteStatus { complete, volume_full };
struct WriteResult {
    WriteStatus status;
    uint64_t frames;
    uint64_t final_global_seq;
};

// Inspect preceding media state before committing resumed slice writes.
void verify_tape_resume_position(mt::TapeDevice &device,
                                 const FrameHeader &first_frame);
void verify_spool_resume_position(const std::filesystem::path &spool_root,
                                  const FrameHeader &first_frame);

// Throws on failure. One output thread owns every record write and ACK,
// including archive_end; the receiver owns validation and bounded enqueueing.
// `before_first_write`, if set, runs once after validating the first frame and
// before any record or filemark is queued for writing. A tape_eof that arrives
// before that frame is then discarded: nothing has checked the position, and
// a writer that sets this callback starts at a tape file boundary.
WriteResult
write_volume(int socket, RecordSink &sink,
             const std::vector<SignifyPublicKey> &keys, size_t output_buffer_size,
             std::function<void(const FrameHeader &)> before_first_write = {});

} // namespace neotape
