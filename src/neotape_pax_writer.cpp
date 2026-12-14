#include "neotape/bounded_buffer.hpp"
#include "neotape/closable_queue.hpp"
#include "neotape/common.hpp"
#include "neotape/pax_writer.hpp"
#include "neotape/plan.hpp"
#include "neotape/progress.hpp"
#include "neotape/result_store.hpp"

#include <archive.h>
#include <archive_entry.h>
#include <blake3.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <cctype>
#include <cerrno>
#include <chrono>
#include <clocale>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <ctime>
#include <fcntl.h>
#include <filesystem>
#include <format>
#include <fstream>
#include <getopt.h>
#include <iostream>
#include <memory>
#include <mutex>
#include <optional>
#include <stdexcept>
#include <string>
#include <string_view>
#include <sys/stat.h>
#include <system_error>
#include <thread>
#include <unistd.h>
#include <unordered_map>
#include <utility>
#include <vector>

namespace neotape {

namespace {

namespace fs = std::filesystem;
using neotape::BoundedBuffer;
using std::format;
using std::size_t;
using std::string;
using std::string_view;
using std::vector;

constexpr size_t SMALL_FILE_THRESHOLD = 4UL * 1024 * 1024;
constexpr size_t PAX_ENTRY_OVERHEAD_RESERVE = 16UL * 1024;
constexpr size_t STREAM_FLUSH_THRESH = 4UL * 1024 * 1024;

// ========================== Types ==========================

using Options = PaxWriterOptions;

struct ArchiveStats {
    std::atomic<uint64_t> input_bytes{0};
    std::atomic<uint64_t> output_bytes{0};
    std::atomic<uint64_t> walked_entries{0};
};

struct EntryHandle {
    archive_entry *ptr = nullptr;

    EntryHandle() = default;
    explicit EntryHandle(archive_entry *entry) : ptr(entry) {}
    ~EntryHandle() { reset(); }

    EntryHandle(const EntryHandle &) = delete;
    EntryHandle &operator=(const EntryHandle &) = delete;

    EntryHandle(EntryHandle &&other) noexcept : ptr(other.ptr) {
        other.ptr = nullptr;
    }

    EntryHandle &operator=(EntryHandle &&other) noexcept {
        if (this != &other) {
            reset();
            ptr = other.ptr;
            other.ptr = nullptr;
        }
        return *this;
    }

    [[nodiscard]] archive_entry *get() const { return ptr; }
    archive_entry *release() {
        archive_entry *entry = ptr;
        ptr = nullptr;
        return entry;
    }
    explicit operator bool() const { return ptr != nullptr; }

    void reset(archive_entry *entry = nullptr) {
        if (ptr != nullptr) {
            archive_entry_free(ptr);
        }
        ptr = entry;
    }
};

struct FileReadPolicy {
    bool planned = false;
    bool strict = false;
    uint64_t expected_size = 0;
    string expected_blake3_hex;
    // The plan gives the file two or more links, so later hardlink entries
    // of the slice can name it.
    bool has_other_links = false;
};

// A planned regular file with other links that is not in the archive: its
// entry and how it was to be read.
struct LeftOutFile {
    EntryHandle entry;
    FileReadPolicy policy;
};

struct Result {
    std::vector<std::byte> bytes; // empty is a valid skipped/warned entry
    // Set when a planned regular file did not get into the archive.
    std::optional<LeftOutFile> left_out;
};

struct PipelineWorkItem {
    uint64_t seq = 0;
    EntryHandle entry;
    FileReadPolicy read_policy;
};

enum class PipelineOrderKind : uint8_t {
    InlineBytes,
    WorkerResult,
    LargeEntry,
    PlannedHardlink
};

struct PipelineOrderItem {
    PipelineOrderKind kind = PipelineOrderKind::InlineBytes;
    uint64_t seq = 0;
    bool count_input = true;
    vector<std::byte> bytes;
    EntryHandle entry;
    FileReadPolicy read_policy;
};

[[noreturn]] void throw_pax_output_errno(const string &context) {
    throw std::runtime_error(format("{}: {}", context, std::strerror(errno)));
}

string pax_slice_name(const string &prefix, uint64_t slice) {
    return format("{}{:06}.pax", prefix, slice);
}

class PaxOutputSession {
  public:
    explicit PaxOutputSession(PaxLocalOutputOptions opts)
        : opts_(std::move(opts)) {}

    ~PaxOutputSession() {
        if (file_ != nullptr && owned_) {
            std::fclose(file_);
        }
    }

    PaxWriterCallbacks callbacks() {
        if (opts_.slice_output_prefix.has_value()) {
            return PaxWriterCallbacks{
                .begin_slice =
                    [&](uint64_t slice) {
                        string path =
                            pax_slice_name(*opts_.slice_output_prefix, slice);
                        file_ = std::fopen(path.c_str(), "wb");
                        if (file_ == nullptr) {
                            throw_pax_output_errno(string("open ") + path);
                        }
                        owned_ = true;
                    },
                .write_chunk = [&](PaxChunk chunk) { write_chunk(chunk); },
                .end_slice =
                    [&](uint64_t) { close_file("close slice output"); },
            };
        }

        if (opts_.output_path == "-") {
            file_ = stdout;
            owned_ = false;
        } else {
            file_ = std::fopen(opts_.output_path.c_str(), "wb");
            if (file_ == nullptr) {
                throw_pax_output_errno(string("open ") + opts_.output_path);
            }
            owned_ = true;
        }

        return PaxWriterCallbacks{
            .write_chunk = [&](PaxChunk chunk) { write_chunk(chunk); },
        };
    }

    void finish() {
        close_file(opts_.slice_output_prefix.has_value() ? "close slice output"
                   : opts_.output_path == "-"            ? "flush stdout"
                                                         : "close output");
    }

    string output_target() const {
        if (opts_.slice_output_prefix.has_value()) {
            return *opts_.slice_output_prefix;
        }
        return opts_.output_path;
    }

  private:
    PaxLocalOutputOptions opts_;
    FILE *file_ = nullptr;
    bool owned_ = false;

    void write_chunk(PaxChunk chunk) {
        if (file_ == nullptr) {
            throw std::runtime_error("output file is not open");
        }
        if (std::fwrite(chunk.bytes.data(), 1, chunk.bytes.size(), file_) !=
            chunk.bytes.size()) {
            if (opts_.slice_output_prefix.has_value()) {
                throw_pax_output_errno("write slice output");
            }
            throw_pax_output_errno("write output");
        }
    }

    // Close an owned file or flush stdout; either way the file is released
    // before an error is reported.
    void close_file(const string &context) {
        if (file_ == nullptr) {
            return;
        }
        FILE *const file = std::exchange(file_, nullptr);
        bool const owned = std::exchange(owned_, false);
        if ((owned ? std::fclose(file) : std::fflush(file)) != 0) {
            throw_pax_output_errno(context);
        }
    }
};

// ── BBSink: streaming accumulator to BoundedBuffer ──

struct BBSink {
    BoundedBuffer *dest;
    ArchiveStats *stats;
    std::vector<std::byte> accum;
    bool drop_mode = false;
};

// Returns false when the destination buffer has been closed.
bool flush_sink(BBSink &sink) {
    size_t const chunk_size = sink.accum.size();
    if (!sink.dest->push(std::move(sink.accum))) {
        return false;
    }
    sink.stats->input_bytes.fetch_add(chunk_size, std::memory_order_relaxed);
    sink.accum = {};
    sink.accum.reserve(STREAM_FLUSH_THRESH);
    return true;
}

la_ssize_t bb_sink_write(archive * /*unused*/, void *client, const void *data,
                         size_t len) {
    auto *sink = static_cast<BBSink *>(client);
    if (sink->drop_mode) {
        return static_cast<la_ssize_t>(len);
    }

    const auto *bytes = static_cast<const std::byte *>(data);
    sink->accum.insert(sink->accum.end(), bytes, bytes + len);
    if (sink->accum.size() >= STREAM_FLUSH_THRESH && !flush_sink(*sink)) {
        return -1;
    }
    return static_cast<la_ssize_t>(len);
}

int bb_sink_close(archive * /*unused*/, void * /*unused*/) {
    return ARCHIVE_OK;
}

string stat_rate(uint64_t bytes_per_second) {
    return neotape::humanize_number(static_cast<size_t>(bytes_per_second));
}

void print_pax_progress(uint64_t in_rate, uint64_t out_rate, uint64_t file_rate,
                        uint64_t current_slice, uint64_t current_out,
                        size_t buffer_percent) {
    write_progress(
        format("in @ {:>6}/s, out @ {:>6}/s, files @ {:>6}/s, "
               "slice {:>6}, {:>6} total, buffer {:3}% full  ",
               stat_rate(in_rate), stat_rate(out_rate), count_rate(file_rate),
               current_slice,
               neotape::humanize_number(static_cast<size_t>(current_out)),
               buffer_percent));
}

// ====================== Diagnostics ==========================

string archive_message(const char *context, archive *a) {
    const char *msg = archive_error_string(a);
    return msg != nullptr ? format("{}: {}", context, msg) : string(context);
}

[[noreturn]] void throw_archive(const char *context, archive *a) {
    throw std::runtime_error("pax: " + archive_message(context, a));
}

[[noreturn]] void throw_errno(const string &context) {
    throw std::runtime_error(
        format("pax: {}: {}", context, std::strerror(errno)));
}

void warn_archive(const char *context, archive *a) {
    write_diagnostic("pax: warning: " + archive_message(context, a));
}

void check_archive_throw(int r, archive *a, const char *context) {
    if (r == ARCHIVE_OK) {
        return;
    }
    if (r == ARCHIVE_WARN) {
        warn_archive(context, a);
        return;
    }
    throw_archive(context, a);
}

// ====================== Entry Formatting =====================

void copy_pathname(archive_entry *entry, const string &path) {
    archive_entry_copy_pathname(entry, path.c_str());
}

string entry_owner_name(archive_entry *entry) {
    if (const char *n = archive_entry_uname(entry); n != nullptr) {
        return n;
    }
    return std::to_string(archive_entry_uid(entry));
}

string entry_group_name(archive_entry *entry) {
    if (const char *n = archive_entry_gname(entry); n != nullptr) {
        return n;
    }
    return std::to_string(archive_entry_gid(entry));
}

string entry_timestamp(archive_entry *entry) {
    if (!archive_entry_mtime_is_set(entry)) {
        return "unspecified";
    }
    return format_utc_iso8601(archive_entry_mtime(entry));
}

string entry_display_path(archive_entry *entry) {
    string p = archive_entry_pathname(entry) != nullptr
                   ? archive_entry_pathname(entry)
                   : "";
    if (archive_entry_filetype(entry) == AE_IFDIR && !p.empty() &&
        p.back() != '/') {
        p += '/';
    }
    return escape_bytes_for_diagnostic(p);
}

string entry_size_display(archive_entry *entry) {
    la_int64_t const sz = archive_entry_size(entry);
    if (sz < 0) {
        return "?";
    }
    return neotape::humanize_number(static_cast<size_t>(sz));
}

string verbose_line(archive_entry *entry) {
    string mode = archive_entry_strmode(entry);
    if (mode.size() > 10) {
        mode.resize(10);
    }
    if (archive_entry_hardlink(entry) != nullptr && !mode.empty()) {
        mode[0] = 'h';
    }
    return format("{} {:3} {:>10} {:>10} {:>6} [{}] {}", mode,
                  archive_entry_nlink(entry), entry_owner_name(entry),
                  entry_group_name(entry), entry_size_display(entry),
                  entry_timestamp(entry), entry_display_path(entry));
}

// Opens the source of a regular-file entry for reading, or returns -1 after a
// warning (an exception in strict mode).
//
// The entry kind comes from the plan or from an earlier lstat, so the path
// can name something else by now. Only a regular file is accepted: a symlink
// would store the content of another file under this entry's name, a FIFO
// would block the open, and a device would never reach end of file.
int open_entry_file(archive_entry *entry, const FileReadPolicy &policy) {
    const char *src = archive_entry_sourcepath(entry);
    if (src == nullptr) {
        src = archive_entry_pathname(entry);
    }
    if (src == nullptr) {
        if (policy.strict) {
            throw std::runtime_error("pax: planned entry has no source path");
        }
        return -1;
    }
    auto reject = [&](const char *reason) {
        string const msg =
            format("open {}: {}", escape_bytes_for_diagnostic(src), reason);
        if (policy.strict) {
            throw std::runtime_error("pax: " + msg);
        }
        write_diagnostic("pax: warning: " + msg);
        return -1;
    };

    int const flags = O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NOCTTY;
    // O_NONBLOCK keeps a FIFO or a device from blocking the open. It has no
    // effect on reads from a regular file.
    int fd = open(src, flags | O_NONBLOCK);
    if (fd < 0 && errno == EWOULDBLOCK) {
        // A lease on a regular file makes a non-blocking open fail instead
        // of waiting for the holder. Wait for it, but only for a path that
        // lstat reports as a regular file.
        struct stat st {};
        if (lstat(src, &st) == 0 && S_ISREG(st.st_mode)) {
            fd = open(src, flags);
        } else {
            errno = EWOULDBLOCK;
        }
    }
    if (fd < 0) {
        return reject(std::strerror(errno));
    }
    struct stat st {};
    if (fstat(fd, &st) != 0) {
        int const saved = errno;
        close(fd);
        return reject(std::strerror(saved));
    }
    if (!S_ISREG(st.st_mode)) {
        close(fd);
        return reject("not a regular file");
    }
    return fd;
}

EntryHandle entry_from_plan(const PlannedEntry &plan) {
    EntryHandle entry(archive_entry_new());
    if (!entry) {
        throw std::runtime_error("cannot allocate entry");
    }
    archive_entry *ae = entry.get();
    copy_pathname(ae, plan.path);
    if (plan.kind == 'f') {
        archive_entry_copy_sourcepath(ae, plan.path.c_str());
    }

    switch (plan.kind) {
    case 'f':
        archive_entry_set_filetype(ae, AE_IFREG);
        archive_entry_set_size(ae, static_cast<la_int64_t>(plan.size));
        break;
    case 'h':
        archive_entry_set_filetype(ae, AE_IFREG);
        archive_entry_set_size(ae, 0);
        archive_entry_copy_hardlink(ae, plan.link_target.c_str());
        break;
    case 'd':
        archive_entry_set_filetype(ae, AE_IFDIR);
        archive_entry_unset_size(ae);
        break;
    case 'l':
        archive_entry_set_filetype(ae, AE_IFLNK);
        archive_entry_set_size(ae, 0);
        archive_entry_copy_symlink(ae, plan.link_target.c_str());
        break;
    case 'c':
        archive_entry_set_filetype(ae, AE_IFCHR);
        archive_entry_set_size(ae, 0);
        archive_entry_set_rdevmajor(ae, plan.rdev->major);
        archive_entry_set_rdevminor(ae, plan.rdev->minor);
        break;
    case 'b':
        archive_entry_set_filetype(ae, AE_IFBLK);
        archive_entry_set_size(ae, 0);
        archive_entry_set_rdevmajor(ae, plan.rdev->major);
        archive_entry_set_rdevminor(ae, plan.rdev->minor);
        break;
    case 'p':
        archive_entry_set_filetype(ae, AE_IFIFO);
        archive_entry_set_size(ae, 0);
        break;
    case 's':
        archive_entry_set_filetype(ae, AE_IFSOCK);
        archive_entry_set_size(ae, 0);
        break;
    default:
        throw std::runtime_error(
            format("pax: unsupported plan entry kind '{}'", plan.kind));
    }

    archive_entry_set_perm(ae, plan.mode);
    if (plan.mtime) {
        archive_entry_set_mtime(ae, plan.mtime->sec,
                                static_cast<long>(plan.mtime->nsec));
    } else {
        archive_entry_unset_mtime(ae);
    }
    if (plan.atime) {
        archive_entry_set_atime(ae, plan.atime->sec,
                                static_cast<long>(plan.atime->nsec));
    } else {
        archive_entry_unset_atime(ae);
    }
    archive_entry_unset_ctime(ae);
    archive_entry_unset_birthtime(ae);

    if (plan.uid) {
        archive_entry_set_uid(ae, *plan.uid);
    }
    if (!plan.uname.empty()) {
        archive_entry_copy_uname(ae, plan.uname.c_str());
    }
    if (plan.gid) {
        archive_entry_set_gid(ae, *plan.gid);
    }
    if (!plan.gname.empty()) {
        archive_entry_copy_gname(ae, plan.gname.c_str());
    }
    if (!plan.fflags_text.empty()) {
        if (const char *bad = archive_entry_copy_fflags_text(
                ae, plan.fflags_text.c_str());
            bad != nullptr) {
            throw std::runtime_error(
                format("pax: invalid plan fflags '{}' on {}", bad,
                       escape_bytes_for_diagnostic(plan.path)));
        }
    }
    auto apply_acl = [&](const string &text, int type, string_view label) {
        if (text.empty()) {
            return;
        }
        int const rc = archive_entry_acl_from_text(ae, text.c_str(), type);
        if (rc < ARCHIVE_OK) {
            throw std::runtime_error(
                format("pax: invalid plan {} ACL on {}", label,
                       escape_bytes_for_diagnostic(plan.path)));
        }
    };
    if (!plan.acl_nfs4_text.empty()) {
        apply_acl(plan.acl_nfs4_text, ARCHIVE_ENTRY_ACL_TYPE_NFS4, "nfsv4");
    } else {
        apply_acl(plan.acl_access_text, ARCHIVE_ENTRY_ACL_TYPE_ACCESS,
                  "access");
        apply_acl(plan.acl_default_text, ARCHIVE_ENTRY_ACL_TYPE_DEFAULT,
                  "default");
    }
    // libarchive prepends xattrs to an internal list; adding in reverse order
    // preserves sorted ascending order when pax headers are emitted.
    for (auto it = plan.xattrs.rbegin(); it != plan.xattrs.rend(); ++it) {
        archive_entry_xattr_add_entry(ae, it->name.c_str(), it->value.data(),
                                      it->value.size());
    }
    return entry;
}

// ====================== Data Copying =========================

void write_all_archive_data(archive *writer, const char *src, const char *data,
                            size_t len) {
    ssize_t const w = archive_write_data(writer, data, len);
    if (w < 0) {
        throw_archive("write file data", writer);
    }
    if (static_cast<size_t>(w) != len) {
        throw std::runtime_error(
            format("pax: short archive write for {}", src));
    }
}

void warn_or_throw_source_issue(bool strict, const string &message) {
    if (strict) {
        throw std::runtime_error("pax: " + message);
    }
    write_diagnostic("pax: warning: " + message);
}

void pad_planned_remainder(archive *writer, const char *src,
                           uint64_t remaining) {
    thread_local vector<char> zeroes;
    if (zeroes.empty()) {
        zeroes.assign(SMALL_FILE_THRESHOLD, '\0');
    }
    while (remaining > 0) {
        size_t const chunk =
            static_cast<size_t>(std::min<uint64_t>(zeroes.size(), remaining));
        write_all_archive_data(writer, src, zeroes.data(), chunk);
        remaining -= chunk;
    }
}

void copy_file_data(archive *writer, archive_entry *entry, int fd,
                    const FileReadPolicy &policy) {
    const char *src = archive_entry_sourcepath(entry);
    if (src == nullptr) {
        src = archive_entry_pathname(entry);
    }
    if (src == nullptr) {
        throw_archive("entry has no source path", writer);
    }

    thread_local vector<char> buf;
    if (buf.empty()) {
        buf.resize(SMALL_FILE_THRESHOLD);
    }

    if (!policy.planned) {
        for (;;) {
            ssize_t n = 0;
            do {
                n = read(fd, buf.data(), buf.size());
            } while (n < 0 && errno == EINTR);
            if (n < 0) {
                throw_errno(string("read ") + src);
            }
            if (n == 0) {
                break;
            }
            write_all_archive_data(writer, src, buf.data(),
                                   static_cast<size_t>(n));
        }
        return;
    }

    string const display_src = escape_bytes_for_diagnostic(src);
    bool const use_hash = !policy.expected_blake3_hex.empty();
    blake3_hasher hasher;
    if (use_hash) {
        blake3_hasher_init(&hasher);
    }

    uint64_t total_read = 0;
    bool read_error = false;
    while (total_read < policy.expected_size) {
        size_t const wanted = static_cast<size_t>(std::min<uint64_t>(
            buf.size(), policy.expected_size - total_read));
        ssize_t n = 0;
        do {
            n = read(fd, buf.data(), wanted);
        } while (n < 0 && errno == EINTR);
        if (n < 0) {
            warn_or_throw_source_issue(
                policy.strict,
                format("read {}: {}; zero-padding remaining {} bytes",
                       display_src, std::strerror(errno),
                       policy.expected_size - total_read));
            pad_planned_remainder(writer, src,
                                  policy.expected_size - total_read);
            read_error = true;
            break;
        }
        if (n == 0) {
            warn_or_throw_source_issue(
                policy.strict,
                format("{} shorter than planned size ({} < {}); zero-padding",
                       display_src, total_read, policy.expected_size));
            pad_planned_remainder(writer, src,
                                  policy.expected_size - total_read);
            break;
        }
        if (use_hash) {
            blake3_hasher_update(&hasher, buf.data(), static_cast<size_t>(n));
        }
        write_all_archive_data(writer, src, buf.data(), static_cast<size_t>(n));
        total_read += static_cast<uint64_t>(n);
    }

    if (!read_error && total_read == policy.expected_size) {
        char extra = 0;
        ssize_t probe = 0;
        do {
            probe = read(fd, &extra, 1);
        } while (probe < 0 && errno == EINTR);
        if (probe > 0) {
            warn_or_throw_source_issue(
                policy.strict,
                format("{} grew beyond planned size {}; truncating",
                       display_src, policy.expected_size));
        } else if (probe < 0) {
            warn_or_throw_source_issue(
                policy.strict,
                format("read {}: {}", display_src, std::strerror(errno)));
            read_error = true;
        }
    }

    if (use_hash && !read_error) {
        std::array<uint8_t, BLAKE3_OUT_LEN> digest{};
        blake3_hasher_finalize(&hasher, digest.data(), digest.size());
        string const actual_hex = hex_encode(digest);
        if (actual_hex != policy.expected_blake3_hex) {
            warn_or_throw_source_issue(
                policy.strict,
                format("blake3 mismatch on {}: expected {}, got {}",
                       display_src, policy.expected_blake3_hex, actual_hex));
        }
    }
}

// ====================== Drop-Mode Writer Helpers ============

struct BufCtx {
    vector<std::byte> buf;
    bool drop = false;
};

int drop_open(archive * /*unused*/, void * /*unused*/) { return ARCHIVE_OK; }

la_ssize_t drop_write(archive * /*unused*/, void *client, const void *data,
                      size_t len) {
    auto *ctx = static_cast<BufCtx *>(client);
    if (ctx->drop) {
        return static_cast<la_ssize_t>(len);
    }
    const auto *bytes = static_cast<const std::byte *>(data);
    ctx->buf.insert(ctx->buf.end(), bytes, bytes + len);
    return static_cast<la_ssize_t>(len);
}

int drop_close(archive * /*unused*/, void * /*unused*/) { return ARCHIVE_OK; }

using ArchiveWriteHandle =
    std::unique_ptr<archive, decltype(&archive_write_free)>;

ArchiveWriteHandle make_pax_writer() {
    ArchiveWriteHandle writer(archive_write_new(), archive_write_free);
    archive *a = writer.get();
    if (a == nullptr) {
        throw std::runtime_error("pax: cannot allocate archive writer");
    }
    check_archive_throw(archive_write_add_filter_none(a), a,
                        "set uncompressed");
    check_archive_throw(archive_write_set_format_pax(a), a, "set pax format");
    check_archive_throw(
        archive_write_set_options(a, "xattrheader=ALL,hdrcharset=BINARY"), a,
        "set options");
    check_archive_throw(archive_write_set_bytes_per_block(a, 512), a,
                        "set block size");
    check_archive_throw(archive_write_set_bytes_in_last_block(a, 1), a,
                        "set last block");
    return writer;
}

// Returns false when libarchive rejected the header with a warning; the
// entry is then skipped rather than failing the archive.
bool write_entry(archive *a, archive_entry *entry, int fd,
                 const FileReadPolicy &policy) {
    int const r = archive_write_header(a, entry);
    if (r == ARCHIVE_FATAL) {
        throw_archive("write header", a);
    }
    if (r < ARCHIVE_OK) {
        warn_archive("write header", a);
        return false;
    }
    if (fd >= 0) {
        copy_file_data(a, entry, fd, policy);
    }
    check_archive_throw(archive_write_finish_entry(a), a, "finish entry");
    return true;
}

vector<std::byte> serialize_entry(archive_entry *entry, int fd,
                                  const FileReadPolicy &policy = {}) {
    auto const writer = make_pax_writer();
    archive *a = writer.get();

    BufCtx ctx;
    la_int64_t const entry_size = archive_entry_size(entry);
    if (fd >= 0 && entry_size > 0) {
        size_t reserve_size =
            static_cast<size_t>(entry_size) + PAX_ENTRY_OVERHEAD_RESERVE;
        ctx.buf.reserve(reserve_size);
    } else {
        ctx.buf.reserve(PAX_ENTRY_OVERHEAD_RESERVE);
    }
    check_archive_throw(
        archive_write_open(a, &ctx, drop_open, drop_write, drop_close), a,
        "open per-entry writer");

    bool const written = write_entry(a, entry, fd, policy);
    ctx.drop = true;
    if (!written) {
        archive_write_close(a);
        return {};
    }
    check_archive_throw(archive_write_close(a), a, "close writer");
    return std::move(ctx.buf);
}

// ====================== Streaming to BB1 ====================

// Returns false when libarchive rejected the header with a warning; the
// entry is then not in the archive.
bool stream_large_entry(BBSink &sink, archive_entry *entry, int fd,
                        const FileReadPolicy &policy) {
    sink.drop_mode = false;
    auto const writer = make_pax_writer();
    archive *a = writer.get();
    check_archive_throw(
        archive_write_open(a, &sink, drop_open, bb_sink_write, bb_sink_close),
        a, "open streaming writer");

    if (!write_entry(a, entry, fd, policy)) {
        sink.drop_mode = true;
        sink.accum.clear();
        archive_write_close(a);
        return false;
    }
    if (!sink.accum.empty() && !flush_sink(sink)) {
        throw std::runtime_error("pax: streaming output buffer closed");
    }

    sink.drop_mode = true;
    archive_write_close(a);
    return true;
}

// ====================== Worker Main ==========================

struct PipelineCancel {
    std::mutex mtx;
    std::exception_ptr error;
    std::atomic<bool> requested{false};

    void request(std::exception_ptr e) {
        std::scoped_lock const lock(mtx);
        if (requested.load(std::memory_order_relaxed)) {
            return;
        }
        error = std::move(e);
        requested.store(true, std::memory_order_release);
    }

    void rethrow_if_set() {
        std::exception_ptr saved;
        {
            std::scoped_lock const lock(mtx);
            saved = error;
        }
        if (saved) {
            std::rethrow_exception(saved);
        }
    }
};

void pipeline_worker_main(ClosableQueue<PipelineWorkItem> &work_queue,
                          ClosableQueue<PipelineOrderItem> &order_queue,
                          ResultStore<Result> &results, BoundedBuffer &bb1,
                          PipelineCancel &cancel) {
    for (;;) {
        auto item = work_queue.pop();
        if (!item.has_value()) {
            return;
        }
        try {
            int const fd = open_entry_file(item->entry.get(), item->read_policy);
            vector<std::byte> bytes;
            if (fd >= 0) {
                bytes =
                    serialize_entry(item->entry.get(), fd, item->read_policy);
                close(fd);
            }
            Result result{std::move(bytes), {}};
            if (result.bytes.empty() && item->read_policy.has_other_links) {
                result.left_out = LeftOutFile{std::move(item->entry),
                                              std::move(item->read_policy)};
            }
            if (!results.put(item->seq, std::move(result))) {
                return;
            }
        } catch (...) {
            cancel.request(std::current_exception());
            work_queue.close();
            order_queue.close();
            results.close();
            bb1.close();
            return;
        }
    }
}

bool emit_bytes_to_bb1(BBSink &sink, vector<std::byte> bytes,
                       bool count_input) {
    if (bytes.empty()) {
        return true;
    }
    size_t chunk_size = bytes.size();
    if (!sink.dest->push(std::move(bytes))) {
        return false;
    }
    if (count_input) {
        sink.stats->input_bytes.fetch_add(chunk_size,
                                          std::memory_order_relaxed);
    }
    return true;
}

// The planned regular files of one slice that have other links and are not
// in the archive, by archive path. `replacement` is the path of the entry
// that took the place of the file; it is empty until an entry did.
struct AbsentFile {
    EntryHandle entry;
    FileReadPolicy policy;
    string replacement;
};
using AbsentFiles = std::unordered_map<string, AbsentFile>;

void record_absent(AbsentFiles &absent, EntryHandle entry,
                   FileReadPolicy policy) {
    string path = archive_entry_pathname(entry.get());
    absent.try_emplace(std::move(path),
                       AbsentFile{std::move(entry), std::move(policy), {}});
}

// Writes a planned hardlink entry. Returns false if the output is closed.
//
// The target of a planned hardlink entry is an earlier regular file of the
// same slice. If that file is not in the archive, an extraction of the slice
// cannot make the link. The first such entry that can be read is then stored
// as a regular file. It is the same file on disk as the target, so it gets
// the planned metadata, size and hash of the target: a hardlink record of a
// plan has no xattrs, ACLs or file flags of its own. The later entries name
// that entry as their target.
bool emit_planned_hardlink(BBSink &sink, PipelineOrderItem &item,
                           AbsentFiles &absent) {
    archive_entry *link = item.entry.get();
    auto const found = absent.find(archive_entry_hardlink(link));
    if (found == absent.end()) {
        return emit_bytes_to_bb1(sink, serialize_entry(link, -1), true);
    }
    AbsentFile &target = found->second;
    if (!target.replacement.empty()) {
        archive_entry_copy_hardlink(link, target.replacement.c_str());
        return emit_bytes_to_bb1(sink, serialize_entry(link, -1), true);
    }

    archive_entry *file = target.entry.get();
    string const link_path = archive_entry_pathname(link);
    copy_pathname(file, link_path);
    archive_entry_copy_sourcepath(file, link_path.c_str());
    int const fd = open_entry_file(file, target.policy);
    if (fd < 0) {
        return true;
    }
    bool const written = stream_large_entry(sink, file, fd, target.policy);
    close(fd);
    if (written) {
        target.replacement = link_path;
        target.entry.reset();
        write_diagnostic(
            format("pax: warning: {} is stored as a regular file because its "
                   "hardlink target {} is not in the archive",
                   escape_bytes_for_diagnostic(target.replacement),
                   escape_bytes_for_diagnostic(found->first)));
    }
    return true;
}

void pipeline_serializer_main(ClosableQueue<PipelineWorkItem> &work_queue,
                              ClosableQueue<PipelineOrderItem> &order_queue,
                              ResultStore<Result> &results, BBSink &bb1_sink,
                              PipelineCancel &cancel) {
    AbsentFiles absent;
    for (;;) {
        auto item = order_queue.pop();
        if (!item.has_value()) {
            return;
        }
        try {
            bool keep_running = true;
            switch (item->kind) {
            case PipelineOrderKind::InlineBytes:
                keep_running = emit_bytes_to_bb1(
                    bb1_sink, std::move(item->bytes), item->count_input);
                break;
            case PipelineOrderKind::WorkerResult: {
                auto result = results.take(item->seq);
                if (!result.has_value()) {
                    keep_running = false;
                    break;
                }
                if (result->left_out) {
                    record_absent(absent, std::move(result->left_out->entry),
                                  std::move(result->left_out->policy));
                }
                keep_running =
                    emit_bytes_to_bb1(bb1_sink, std::move(result->bytes), true);
                break;
            }
            case PipelineOrderKind::LargeEntry: {
                int const fd =
                    open_entry_file(item->entry.get(), item->read_policy);
                bool written = false;
                if (fd >= 0) {
                    written = stream_large_entry(bb1_sink, item->entry.get(),
                                                 fd, item->read_policy);
                    close(fd);
                }
                if (!written && item->read_policy.has_other_links) {
                    record_absent(absent, std::move(item->entry),
                                  std::move(item->read_policy));
                }
                break;
            }
            case PipelineOrderKind::PlannedHardlink:
                keep_running = emit_planned_hardlink(bb1_sink, *item, absent);
                break;
            }
            if (!keep_running) {
                return;
            }
        } catch (...) {
            cancel.request(std::current_exception());
            work_queue.close();
            order_queue.close();
            results.close();
            bb1_sink.dest->close();
            return;
        }
    }
}

size_t pipeline_worker_count(const Options &opts) {
    return opts.io_thread > 0 ? opts.io_thread - 1 : 0;
}

size_t pipeline_order_queue_capacity(const Options &opts) {
    return std::max<size_t>(64, opts.io_thread * 8);
}

size_t pipeline_work_queue_capacity(const Options &opts) {
    return std::max<size_t>(1, opts.io_thread * 4);
}

size_t pipeline_result_capacity(const Options &opts) {
    return pipeline_order_queue_capacity(opts) + pipeline_worker_count(opts);
}

class PaxPipeline {
  public:
    PaxPipeline(const Options &opts, PaxWriterCallbacks &callbacks,
                ArchiveStats &stats, blake3_hasher &hasher,
                uint64_t output_slice)
        : opts_(opts), callbacks_(callbacks), stats_(stats), hasher_(hasher),
          bb1_(opts.output_buf_size),
          order_queue_(pipeline_order_queue_capacity(opts)),
          work_queue_(pipeline_work_queue_capacity(opts)),
          results_(pipeline_result_capacity(opts)),
          bb1_sink_{&bb1_, &stats_, {}, false}, output_slice_(output_slice) {}

    ~PaxPipeline() noexcept {
        if (!started_ || joined_) {
            return;
        }
        try {
            request_cancel(std::make_exception_ptr(
                std::runtime_error("pax pipeline destroyed before join")));
            join_threads(false);
        } catch (...) {
        }
    }

    void start() {
        if (started_) {
            throw std::runtime_error("pax pipeline already started");
        }
        started_ = true;
        try {
            output_thread_ = std::thread([this] { output_main(); });
            auto const nworkers =
                static_cast<unsigned>(pipeline_worker_count(opts_));
            for (unsigned i = 0; i < nworkers; ++i) {
                workers_.emplace_back(
                    pipeline_worker_main, std::ref(work_queue_),
                    std::ref(order_queue_), std::ref(results_), std::ref(bb1_),
                    std::ref(cancel_));
            }
            serializer_thread_ =
                std::thread(pipeline_serializer_main, std::ref(work_queue_),
                            std::ref(order_queue_), std::ref(results_),
                            std::ref(bb1_sink_), std::ref(cancel_));
        } catch (...) {
            request_cancel(std::current_exception());
            join_threads(false);
            throw;
        }
    }

    bool enqueue_inline(uint64_t seq, vector<std::byte> bytes,
                        bool count_input = true) {
        PipelineOrderItem item;
        item.kind = PipelineOrderKind::InlineBytes;
        item.seq = seq;
        item.count_input = count_input;
        item.bytes = std::move(bytes);
        return order_queue_.push(std::move(item));
    }

    bool enqueue_small(uint64_t seq, EntryHandle entry,
                       FileReadPolicy read_policy = {}) {
        if (!work_queue_.push(
                PipelineWorkItem{seq, std::move(entry), std::move(read_policy)})) {
            return false;
        }
        PipelineOrderItem order_item;
        order_item.kind = PipelineOrderKind::WorkerResult;
        order_item.seq = seq;
        if (!order_queue_.push(std::move(order_item))) {
            request_cancel(std::make_exception_ptr(std::runtime_error(
                "pax pipeline cancelled before ordered work publish")));
            return false;
        }
        return true;
    }

    bool enqueue_large(uint64_t seq, EntryHandle entry,
                       FileReadPolicy read_policy = {}) {
        PipelineOrderItem item;
        item.kind = PipelineOrderKind::LargeEntry;
        item.seq = seq;
        item.entry = std::move(entry);
        item.read_policy = std::move(read_policy);
        return order_queue_.push(std::move(item));
    }

    // A planned hardlink entry is serialized in archive order, because what
    // it becomes depends on whether its target got into the archive.
    bool enqueue_hardlink(uint64_t seq, EntryHandle entry) {
        PipelineOrderItem item;
        item.kind = PipelineOrderKind::PlannedHardlink;
        item.seq = seq;
        item.entry = std::move(entry);
        return order_queue_.push(std::move(item));
    }

    void finish_input() {
        work_queue_.close();
        order_queue_.close();
    }

    void request_cancel(std::exception_ptr e) {
        cancel_.request(std::move(e));
        work_queue_.close();
        order_queue_.close();
        results_.close();
        bb1_.close();
    }

    void join() { join_threads(true); }

    void rethrow_if_failed() { cancel_.rethrow_if_set(); }

    size_t buffered_bytes() const { return bb1_.size_bytes(); }
    size_t buffer_capacity() const { return bb1_.capacity_bytes(); }

  private:
    void join_threads(bool rethrow_error) {
        if (joined_) {
            return;
        }
        if (!started_) {
            joined_ = true;
            return;
        }
        finish_input();
        for (auto &worker : workers_) {
            if (worker.joinable()) {
                worker.join();
            }
        }
        results_.close();
        if (serializer_thread_.joinable()) {
            serializer_thread_.join();
        }
        bb1_.close();
        if (output_thread_.joinable()) {
            output_thread_.join();
        }
        joined_ = true;
        if (rethrow_error) {
            cancel_.rethrow_if_set();
        }
    }

    void output_main() {
        size_t output_restart_bytes =
            opts_.output_buf_size * opts_.buffer_percent / 100;
        bool wait_for_waterline = output_restart_bytes > 0;
        try {
            for (;;) {
                auto chunk = wait_for_waterline
                                 ? bb1_.pop_after_fill(output_restart_bytes)
                                 : bb1_.pop();
                if (chunk.empty()) {
                    break;
                }
                callbacks_.write_chunk(PaxChunk{
                    .slice = output_slice_,
                    .bytes =
                        std::span<const std::byte>(chunk.data(), chunk.size()),
                });
                blake3_hasher_update(&hasher_, chunk.data(), chunk.size());
                stats_.output_bytes.fetch_add(chunk.size(),
                                              std::memory_order_relaxed);
                wait_for_waterline =
                    output_restart_bytes > 0 && bb1_.size_bytes() == 0;
            }
        } catch (...) {
            request_cancel(std::current_exception());
        }
    }

    const Options &opts_;
    PaxWriterCallbacks &callbacks_;
    ArchiveStats &stats_;
    blake3_hasher &hasher_;
    BoundedBuffer bb1_;
    ClosableQueue<PipelineOrderItem> order_queue_;
    ClosableQueue<PipelineWorkItem> work_queue_;
    ResultStore<Result> results_;
    PipelineCancel cancel_;
    BBSink bb1_sink_;
    uint64_t output_slice_ = 0;
    vector<std::thread> workers_;
    std::thread serializer_thread_;
    std::thread output_thread_;
    bool started_ = false;
    bool joined_ = false;
};

void dispatch_entry_to_pipeline(const Options &opts, ArchiveStats &stats,
                                PaxPipeline &pipeline, uint64_t &next_seq,
                                EntryHandle entry,
                                FileReadPolicy read_policy = {}) {
    if (!entry) {
        return;
    }
    stats.walked_entries.fetch_add(1, std::memory_order_relaxed);

    bool const is_reg = (archive_entry_filetype(entry.get()) == AE_IFREG &&
                         archive_entry_hardlink(entry.get()) == nullptr);
    la_int64_t const size = archive_entry_size(entry.get());
    bool const needs_open = is_reg && (size > 0 || read_policy.planned);

    if (opts.verbose > 1) {
        write_diagnostic(verbose_line(entry.get()));
    } else if (opts.verbose > 0) {
        write_diagnostic(format("a {}", entry_display_path(entry.get())));
    }

    if (read_policy.planned && archive_entry_hardlink(entry.get()) != nullptr) {
        if (!pipeline.enqueue_hardlink(next_seq++, std::move(entry))) {
            pipeline.rethrow_if_failed();
            throw std::runtime_error(
                "pax pipeline closed while enqueueing hardlink entry");
        }
        return;
    }

    if (!needs_open) {
        uint64_t const seq = next_seq++;
        vector<std::byte> bytes = serialize_entry(entry.get(), -1);
        entry.reset();
        if (!pipeline.enqueue_inline(seq, std::move(bytes))) {
            pipeline.rethrow_if_failed();
            throw std::runtime_error(
                "pax pipeline closed while enqueueing metadata entry");
        }
        return;
    }

    uint64_t const seq = next_seq++;
    bool queued = false;
    if (pipeline_worker_count(opts) == 0 ||
        std::cmp_greater(size, SMALL_FILE_THRESHOLD)) {
        queued = pipeline.enqueue_large(seq, std::move(entry),
                                        std::move(read_policy));
    } else {
        queued = pipeline.enqueue_small(seq, std::move(entry),
                                        std::move(read_policy));
    }
    if (!queued) {
        pipeline.rethrow_if_failed();
        throw std::runtime_error(
            "pax pipeline closed while enqueueing file entry");
    }
}

class SlicePipeline {
  public:
    SlicePipeline(const Options &opts, PaxWriterCallbacks &callbacks,
                  ArchiveStats &stats, blake3_hasher &hasher)
        : opts_(opts), callbacks_(callbacks), stats_(stats), hasher_(hasher) {}

    ~SlicePipeline() { abort(); }

    // Make `slice` the active slice, finishing the previous one first.
    void ensure_slice(uint64_t slice) {
        if (active_slice_ == slice) {
            return;
        }
        finish_slice();
        callbacks_.begin_slice(slice);
        active_slice_ = slice;
        ++slice_count_;
        next_seq_ = 0;
        {
            std::scoped_lock lock(pipeline_mtx_);
            pipeline_ = std::make_unique<PaxPipeline>(opts_, callbacks_, stats_,
                                                      hasher_, slice);
        }
        try {
            pipeline_->start();
        } catch (...) {
            std::scoped_lock lock(pipeline_mtx_);
            pipeline_.reset();
            active_slice_.reset();
            throw;
        }
    }

    [[nodiscard]] bool active() const { return active_slice_.has_value(); }
    [[nodiscard]] uint64_t slice_count() const { return slice_count_; }

    void emit_entry(EntryHandle entry, FileReadPolicy read_policy = {}) {
        if (!active_slice_.has_value()) {
            throw std::runtime_error("slice pipeline is not active");
        }
        dispatch_entry_to_pipeline(opts_, stats_, *pipeline_, next_seq_,
                                   std::move(entry), std::move(read_policy));
    }

    void emit_eoa() {
        if (!active_slice_.has_value()) {
            throw std::runtime_error("slice pipeline is not active");
        }
        if (!pipeline_->enqueue_inline(
                next_seq_++, vector<std::byte>(1024, std::byte{0}), false)) {
            pipeline_->rethrow_if_failed();
            throw std::runtime_error(
                "pax pipeline closed while enqueueing end-of-archive marker");
        }
    }

    void finish_slice() {
        if (!active_slice_.has_value()) {
            return;
        }
        pipeline_->finish_input();
        pipeline_->join();

        uint64_t const slice = *active_slice_;
        {
            std::scoped_lock lock(pipeline_mtx_);
            pipeline_.reset();
        }
        active_slice_.reset();
        next_seq_ = 0;
        callbacks_.end_slice(slice);
    }

    // Drop the active slice. Destroying the pipeline cancels its threads
    // and joins them without reporting their failure.
    void abort() {
        std::unique_ptr<PaxPipeline> pipeline;
        {
            std::scoped_lock lock(pipeline_mtx_);
            pipeline = std::move(pipeline_);
        }
        pipeline.reset();
        active_slice_.reset();
        next_seq_ = 0;
    }

    size_t buffered_bytes() const {
        std::scoped_lock lock(pipeline_mtx_);
        if (pipeline_ == nullptr) {
            return 0;
        }
        return pipeline_->buffered_bytes();
    }

    size_t buffer_capacity() const {
        std::scoped_lock lock(pipeline_mtx_);
        if (pipeline_ == nullptr) {
            return 0;
        }
        return pipeline_->buffer_capacity();
    }

  private:
    const Options &opts_;
    PaxWriterCallbacks &callbacks_;
    ArchiveStats &stats_;
    blake3_hasher &hasher_;
    std::optional<uint64_t> active_slice_;
    uint64_t slice_count_ = 0;
    // Protect lifetime while the stats thread samples the active buffer.
    mutable std::mutex pipeline_mtx_;
    std::unique_ptr<PaxPipeline> pipeline_; // set while a slice is active
    uint64_t next_seq_ = 0;
};

// ====================== Archive Emission =====================

using DiskHandle = std::unique_ptr<archive, decltype(&archive_read_free)>;
using ResolverHandle =
    std::unique_ptr<archive_entry_linkresolver,
                    decltype(&archive_entry_linkresolver_free)>;

DiskHandle open_disk_reader(bool one_file_system) {
    DiskHandle disk(archive_read_disk_new(), archive_read_free);
    if (!disk)
        throw std::runtime_error("cannot allocate disk reader");
    check_archive_throw(archive_read_disk_set_symlink_physical(disk.get()),
                        disk.get(), "set physical symlink");
    check_archive_throw(archive_read_disk_set_standard_lookup(disk.get()),
                        disk.get(), "set uid/gid name lookup");
    if (one_file_system)
        check_archive_throw(
            archive_read_disk_set_behavior(disk.get(),
                                           ARCHIVE_READDISK_NO_TRAVERSE_MOUNTS),
            disk.get(), "set one-file-system");
    return disk;
}

ResolverHandle make_link_resolver() {
    ResolverHandle resolver(archive_entry_linkresolver_new(),
                            archive_entry_linkresolver_free);
    if (!resolver)
        throw std::runtime_error("cannot allocate hardlink resolver");
    ArchiveWriteHandle writer(archive_write_new(), archive_write_free);
    if (!writer.get())
        throw std::runtime_error("cannot allocate archive writer");
    check_archive_throw(archive_write_set_format_pax(writer.get()),
                        writer.get(), "set pax format");
    archive_entry_linkresolver_set_strategy(resolver.get(),
                                            archive_format(writer.get()));
    return resolver;
}

} // namespace

PaxWriteResult write_pax(const PaxWriterOptions &opts,
                         PaxWriterCallbacks callbacks) {
    ensure_utf8_ctype_locale();
    if (!callbacks.write_chunk)
        throw std::invalid_argument("write_pax requires a write_chunk sink");
    if (opts.chdir_dir && chdir(opts.chdir_dir->c_str()) != 0)
        throw_errno(string("chdir ") + *opts.chdir_dir);

    ArchiveStats stats;
    blake3_hasher hasher;
    blake3_hasher_init(&hasher);
    SlicePipeline slices(opts, callbacks, stats, hasher);
    RateSampler rates;
    // slice_count is read by the progress thread while the main thread
    // starts slices; the slice pipeline is read under its own lock.
    std::atomic<uint64_t> slice_count{0};
    PeriodicProgress progress([&] {
        if (callbacks.progress_paused())
            return;
        auto input = stats.input_bytes.load();
        auto output = stats.output_bytes.load();
        auto rate = rates.sample(input, output, stats.walked_entries.load());
        print_pax_progress(
            rate.input, rate.output, rate.items, slice_count.load(), output,
            buffer_percent(slices.buffered_bytes(), slices.buffer_capacity()));
    });

    auto begin_slice = [&](uint64_t number) {
        slices.ensure_slice(number);
        slice_count.store(slices.slice_count());
    };

    try {
        if (opts.plan_path) {
            PlanReader records(
                *opts.plan_path,
                {.metadata_buffer_size = opts.plan_metadata_buffer_size,
                 .on_unchecked_slice = {}});
            while (auto record = records.next()) {
                if (record->chdir_dir) {
                    if (chdir(record->chdir_dir->c_str()) != 0)
                        throw_errno(string("chdir ") + *record->chdir_dir);
                    continue;
                }
                const auto &entry = *record->entry;
                if (entry.slice < opts.first_slice) {
                    continue;
                }
                begin_slice(entry.slice);
                slices.emit_entry(
                    entry_from_plan(entry),
                    FileReadPolicy{.planned = true,
                                   .strict = opts.strict,
                                   .expected_size = entry.size,
                                   .expected_blake3_hex = entry.blake3_hex,
                                   .has_other_links = entry.nlink > 1});
            }
            if (opts.first_slice > 0 && !slices.active())
                throw std::runtime_error(
                    std::format("plan has no slice {}", opts.first_slice));
        } else {
            auto resolver = make_link_resolver();
            auto emit_linked = [&](archive_entry *raw) {
                archive_entry *spare = nullptr;
                archive_entry_linkify(resolver.get(), &raw, &spare);
                EntryHandle entry(raw), other(spare);
                if (entry)
                    slices.emit_entry(std::move(entry));
                if (other)
                    slices.emit_entry(std::move(other));
            };
            begin_slice(0);
            for (const string &source : opts.sources) {
                auto spec = make_source_spec(source);
                auto disk = open_disk_reader(opts.one_file_system);
                check_archive_throw(
                    archive_read_disk_open(disk.get(), spec.open_path.c_str()),
                    disk.get(), "open source path");
                for (;;) {
                    EntryHandle entry(archive_entry_new());
                    if (!entry)
                        throw std::runtime_error("cannot allocate entry");
                    int r = archive_read_next_header2(disk.get(), entry.get());
                    if (r == ARCHIVE_EOF)
                        break;
                    if (r == ARCHIVE_FATAL)
                        throw_archive("read filesystem", disk.get());
                    if (r < ARCHIVE_OK) {
                        warn_archive("read filesystem", disk.get());
                        continue;
                    }
                    if (archive_read_disk_can_descend(disk.get())) {
                        r = archive_read_disk_descend(disk.get());
                        if (r == ARCHIVE_FATAL)
                            throw_archive("descend", disk.get());
                        if (r < ARCHIVE_OK)
                            warn_archive("descend", disk.get());
                    }
                    if (const char *path =
                            archive_entry_sourcepath(entry.get()))
                        copy_pathname(entry.get(),
                                      archive_path_for_source(spec, path));
                    emit_linked(entry.release());
                }
            }
            for (;;) {
                archive_entry *entry = nullptr, *spare = nullptr;
                archive_entry_linkify(resolver.get(), &entry, &spare);
                if (!entry && !spare)
                    break;
                EntryHandle linked(entry), other(spare);
                if (linked)
                    slices.emit_entry(std::move(linked));
                if (other)
                    slices.emit_entry(std::move(other));
            }
        }
        if (slices.active()) {
            slices.emit_eoa();
            slices.finish_slice();
        }
    } catch (...) {
        slices.abort();
        throw;
    }
    progress.stop();
    if (opts.plan_path) {
        print_pax_progress(0, 0, 0, slices.slice_count(),
                           stats.output_bytes.load(), 0);
        finish_progress();
    }
    std::array<uint8_t, BLAKE3_OUT_LEN> hash{};
    blake3_hasher_finalize(&hasher, hash.data(), hash.size());
    return {stats.input_bytes.load(), stats.output_bytes.load(),
            stats.walked_entries.load(), slices.slice_count(),
            hex_encode(hash)};
}

PaxLocalOutputResult
write_pax_to_local_output(const PaxWriterOptions &writer_opts,
                          const PaxLocalOutputOptions &out_opts) {
    PaxOutputSession output(out_opts);
    auto callbacks = output.callbacks();
    PaxWriteResult result = write_pax(writer_opts, std::move(callbacks));
    output.finish();
    return PaxLocalOutputResult{std::move(result), output.output_target()};
}

} // namespace neotape
