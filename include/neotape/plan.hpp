#pragma once

#include <cstdint>
#include <cstdio>
#include <filesystem>
#include <fstream>
#include <functional>
#include <istream>
#include <optional>
#include <string>
#include <unordered_set>
#include <vector>

namespace neotape {
struct PlanTimestamp {
    int64_t sec = 0;
    uint32_t nsec = 0;
    bool operator==(const PlanTimestamp &) const = default;
};

struct PlanDeviceNumber {
    uint32_t major = 0;
    uint32_t minor = 0;
    bool operator==(const PlanDeviceNumber &) const = default;
};

struct PlanXattr {
    std::string name;
    std::string value;
    bool operator==(const PlanXattr &) const = default;
};

// The order of xattr names in a plan record: unsigned byte order.
bool plan_xattr_name_less(std::string_view a, std::string_view b);

struct PlannedEntry {
    uint64_t slice = 0, file_num = 0;
    char kind = '?';
    uint16_t mode = 0;
    uint64_t size = 0;
    std::optional<PlanTimestamp> mtime;
    std::optional<PlanTimestamp> atime;
    std::optional<uint32_t> uid;
    std::string uname;
    std::optional<uint32_t> gid;
    std::string gname;
    std::optional<PlanDeviceNumber> rdev;
    std::string blake3_hex;
    std::string path;
    std::string link_target;
    std::string fflags_text;
    std::string acl_access_text;
    std::string acl_default_text;
    std::string acl_nfs4_text;
    std::vector<PlanXattr> xattrs;
    // The link count of the file when the planner read it, if that count is
    // 2 or more. Later hardlink records of the slice can then name the entry.
    uint64_t nlink = 1;
};
struct PlanRecord {
    std::optional<std::string> chdir_dir;
    std::optional<PlannedEntry> entry;
};

// Outcome of reading one NUL LF terminated record.
enum class NulLfRecord {
    record,    // `text` holds the record without its terminator
    end,       // clean end of input
    truncated, // input ended inside a record or its terminator
    malformed, // NUL not followed by LF
};
// Shared record framing of plan and resume files. The caller checks the
// stream for I/O errors when the result is not `record`.
NulLfRecord read_nul_lf_record(std::istream &input, std::string &text);

// A record ends in NUL LF. Pathnames are bytes, including embedded LF and '/'.
// The default limit for the plan metadata of one slice that a planner or a
// plan reader keeps in memory.
inline constexpr uint64_t default_plan_metadata_buffer_size =
    256ULL * 1024 * 1024;
// The bytes that a plan reader counts for one hardlink target, in addition
// to its path. A planner counts more than this for each entry, so a reader
// with the limit of the planner can read each plan of that planner.
inline constexpr uint64_t plan_link_target_overhead = 128;

struct PlanReaderOptions {
    // Limit for the hardlink targets of one slice. A slice is over the limit
    // if the reader already holds this many bytes when one more target
    // arrives, so one target always fits.
    uint64_t metadata_buffer_size = default_plan_metadata_buffer_size;
    // If empty, the reader rejects a slice that is over the limit. If set,
    // the reader does not check the hardlink records of the rest of such a
    // slice, and calls this for the first such slice.
    std::function<void(uint64_t slice)> on_unchecked_slice;
};

class PlanReader {
  public:
    explicit PlanReader(const std::filesystem::path &path,
                        PlanReaderOptions options = {});
    // Read from a caller-owned stream; `name` labels it in error messages.
    PlanReader(std::istream &input, std::filesystem::path name,
               PlanReaderOptions options = {});
    std::optional<PlanRecord> next();

  private:
    std::ifstream file_;
    std::istream &input_;
    void note_link_target(const PlannedEntry &entry);

    std::filesystem::path path_;
    PlanReaderOptions options_;
    uint64_t record_num_ = 0;
    std::optional<PlannedEntry> previous_;
    // Paths of the entries of the current slice that have a link count.
    // Only these entries can be the target of a hardlink record.
    std::unordered_set<std::string> slice_link_targets_;
    uint64_t slice_link_target_bytes_ = 0;
    // The current slice is over the limit and its hardlinks are not checked.
    bool slice_unchecked_ = false;
    bool reported_unchecked_ = false;
};
void write_plan_record(FILE *output, const PlanRecord &record);
} // namespace neotape
