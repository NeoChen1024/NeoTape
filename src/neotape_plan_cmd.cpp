#include "neotape/closable_queue.hpp"
#include "neotape/common.hpp"
#include "neotape/plan.hpp"

#include <archive.h>
#include <archive_entry.h>
#include <blake3.h>

#include <algorithm>
#include <array>
#include <cerrno>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <dirent.h>
#include <exception>
#include <fcntl.h>
#include <filesystem>
#include <format>
#include <getopt.h>
#include <grp.h>
#include <iostream>
#include <limits>
#include <map>
#include <memory>
#include <optional>
#include <pwd.h>
#include <stdexcept>
#include <string>
#include <string_view>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/types.h>
#include <thread>
#include <unistd.h>
#include <unordered_map>
#include <utility>
#include <vector>

namespace {

using neotape::fail;

// ====================== Planner State ============================

namespace fs = std::filesystem;
using std::format;
using std::string;
using std::string_view;
using std::vector;

using ArchiveReadHandle = std::unique_ptr<archive, decltype(&archive_read_free)>;
using ArchiveEntryHandle =
    std::unique_ptr<archive_entry, decltype(&archive_entry_free)>;

struct Options {
    uint64_t slice_size = 64ULL * 1024 * 1024 * 1024;
    uint64_t metadata_buffer_size = neotape::default_plan_metadata_buffer_size;
    bool one_file_system = false;
    bool hash_files = false;
    bool verbose = false;
    string output_path = "-";
    FILE *meta_out = nullptr;
    string chdir_dir;
    vector<fs::path> sources;
    unsigned io_threads = 1;
};

struct EntryMeta {
    fs::path source_path;
    string archive_path;
    char kind = '?';
    uint16_t mode = 0;
    uint64_t disk_bytes = 0;
    uint64_t apparent_bytes = 0;
    dev_t device = 0;
    ino_t inode = 0;
    nlink_t nlink = 1;
    std::optional<neotape::PlanTimestamp> mtime;
    std::optional<neotape::PlanTimestamp> atime;
    uid_t uid = 0;
    string uname;
    gid_t gid = 0;
    string gname;
    std::optional<neotape::PlanDeviceNumber> rdev;
    string blake3_hex;
    string link_target;
    string fflags_text;
    string acl_access_text;
    string acl_default_text;
    string acl_nfs4_text;
    vector<neotape::PlanXattr> xattrs;
};

struct InodeKey {
    dev_t dev;
    ino_t ino;
    bool operator==(const InodeKey &o) const {
        return dev == o.dev && ino == o.ino;
    }
};

struct InodeKeyHash {
    size_t operator()(const InodeKey &k) const {
        return std::hash<dev_t>{}(k.dev) ^ (std::hash<ino_t>{}(k.ino) << 1);
    }
};

struct SlicePlan {
    vector<EntryMeta> entries;
    uint64_t apparent_bytes = 0;
    uint64_t allocated_bytes = 0;
    bool sealed = false;
    std::unordered_map<InodeKey, string, InodeKeyHash> inode_first_path;
};

struct ScanTotals {
    uint64_t entries = 0;
    uint64_t apparent_bytes = 0;
};

// ====================== Diagnostics & CLI ========================

void warn(const string &message) {
    std::cerr << format("neotape-plan: warning: {}\n", message);
}

string display_path(const fs::path &path) {
    return neotape::escape_bytes_for_diagnostic(path.string());
}

void append_warning(string &target, string_view message) {
    if (!target.empty()) {
        target += "; ";
    }
    target.append(message);
}

void usage(const char *prog) {
    std::cerr << format(
        "usage: {} [-C <dir>] -o <file|-> [-s|--slice-size <SIZE>]\n"
        "       [-m|--metadata-buffer-size <SIZE>] [-H|--hash] [-x] [-v]\n"
        "       [-j|--io-threads <N>] <path> [path ...]\n"
        "SIZE accepts K, M, G, or T binary suffixes (for example 4M or 16G).\n",
        prog);
}

Options parse_args(int argc, char **argv) {
    static const struct option long_opts[] = {
        {"slice-size", required_argument, nullptr, 's'},
        {"metadata-buffer-size", required_argument, nullptr, 'm'},
        {"output", required_argument, nullptr, 'o'},
        {"directory", required_argument, nullptr, 'C'},
        {"io-threads", required_argument, nullptr, 'j'},
        {"hash", no_argument, nullptr, 'H'},
        {"one-file-system", no_argument, nullptr, 'x'},
        {"verbose", no_argument, nullptr, 'v'},
        {"help", no_argument, nullptr, 'h'},
        {nullptr, 0, nullptr, 0}};

    Options opts;
    bool saw_chdir = false;
    int c = 0;
    while ((c = getopt_long(argc, argv, "C:o:s:m:j:Hxvh", long_opts,
                            nullptr)) != -1) {
        try {
            switch (c) {
            case 's':
                opts.slice_size = neotape::parse_size(optarg, "slice size");
                break;
            case 'm':
                opts.metadata_buffer_size =
                    neotape::parse_size(optarg, "metadata buffer size");
                break;
            case 'o':
                opts.output_path = optarg;
                break;
            case 'C':
                if (saw_chdir) {
                    fail("-C may be specified at most once");
                }
                saw_chdir = true;
                opts.chdir_dir = optarg;
                break;
            case 'x':
                opts.one_file_system = true;
                break;
            case 'H':
                opts.hash_files = true;
                break;
            case 'v':
                opts.verbose = true;
                break;
            case 'j':
                opts.io_threads = static_cast<unsigned>(
                    neotape::parse_uint(optarg, "I/O threads", 0,
                                        std::numeric_limits<unsigned>::max()));
                break;
            case 'h':
                usage(argv[0]);
                std::exit(0);
            case '?':
                std::exit(2);
            }
        } catch (const std::exception &e) {
            std::cerr << format("neotape-plan: {}\n", e.what());
            std::exit(2);
        }
    }

    while (optind < argc) {
        opts.sources.emplace_back(argv[optind++]);
    }

    if (opts.output_path.empty() || opts.sources.empty()) {
        usage(argv[0]);
        std::exit(2);
    }
    return opts;
}

// ====================== Filesystem Metadata ======================

char kind_from_mode(mode_t mode) {
    if (S_ISREG(mode)) {
        return 'f';
    }
    if (S_ISDIR(mode)) {
        return 'd';
    }
    if (S_ISLNK(mode)) {
        return 'l';
    }
    if (S_ISCHR(mode)) {
        return 'c';
    }
    if (S_ISBLK(mode)) {
        return 'b';
    }
    if (S_ISFIFO(mode)) {
        return 'p';
    }
    if (S_ISSOCK(mode)) {
        return 's';
    }
    return '?';
}

uint64_t disk_bytes_from_stat(const struct stat &st) {
    if (st.st_blocks <= 0) {
        return 0;
    }
    return static_cast<uint64_t>(st.st_blocks) * 512;
}

uint64_t apparent_bytes_from_stat(const struct stat &st) {
    if (S_ISREG(st.st_mode)) {
        return st.st_size < 0 ? 0 : static_cast<uint64_t>(st.st_size);
    }
    return 0;
}

neotape::PlanTimestamp timestamp_from_timespec(const struct timespec &ts) {
    uint32_t const nsec =
        (ts.tv_nsec >= 0 && ts.tv_nsec < 1'000'000'000L)
            ? static_cast<uint32_t>(ts.tv_nsec)
            : 0U;
    return neotape::PlanTimestamp{
        .sec = static_cast<int64_t>(ts.tv_sec),
        .nsec = nsec,
    };
}

ArchiveReadHandle make_disk_reader() {
    ArchiveReadHandle disk(archive_read_disk_new(), archive_read_free);
    if (!disk) {
        throw std::runtime_error("cannot allocate archive disk reader");
    }
    if (archive_read_disk_set_symlink_physical(disk.get()) != ARCHIVE_OK) {
        throw std::runtime_error("cannot configure physical symlink mode");
    }
    if (archive_read_disk_set_behavior(
            disk.get(),
            ARCHIVE_READDISK_NO_SPARSE | ARCHIVE_READDISK_RESTORE_ATIME) !=
        ARCHIVE_OK) {
        throw std::runtime_error("cannot configure disk reader behavior");
    }
    return disk;
}

bool read_symlink_target(const fs::path &path, string &target_out,
                         string &warning_out) {
    size_t cap = 4096;
    for (;;) {
        string buf(cap, '\0');
        ssize_t const n = ::readlink(path.c_str(), buf.data(), buf.size());
        if (n < 0) {
            append_warning(warning_out,
                           format("readlink {}: {}", display_path(path),
                                  std::strerror(errno)));
            return false;
        }
        if (static_cast<size_t>(n) < buf.size()) {
            if (n == 0) {
                append_warning(warning_out,
                               format("empty symlink target on {}",
                                      display_path(path)));
                return false;
            }
            buf.resize(static_cast<size_t>(n));
            target_out = std::move(buf);
            return true;
        }
        if (cap >= 1024ULL * 1024ULL) {
            append_warning(warning_out,
                           format("symlink target too long on {}",
                                  display_path(path)));
            return false;
        }
        cap *= 2;
    }
}

string compute_file_blake3(const fs::path &path, string &warning_out) {
    int const fd = ::open(path.c_str(), O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
        append_warning(warning_out,
                       format("open {} for hash: {}", display_path(path),
                              std::strerror(errno)));
        return {};
    }
    blake3_hasher hasher;
    blake3_hasher_init(&hasher);
    std::array<uint8_t, 256 * 1024> buf{};
    for (;;) {
        ssize_t const n = ::read(fd, buf.data(), buf.size());
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            int const err = errno;
            ::close(fd);
            append_warning(warning_out,
                           format("read {} for hash: {}", display_path(path),
                                  std::strerror(err)));
            return {};
        }
        if (n == 0) {
            break;
        }
        blake3_hasher_update(&hasher, buf.data(), static_cast<size_t>(n));
    }
    ::close(fd);
    std::array<uint8_t, BLAKE3_OUT_LEN> digest{};
    blake3_hasher_finalize(&hasher, digest.data(), digest.size());
    return neotape::hex_encode(digest);
}

string extract_acl_text(archive_entry *ae, int type, const fs::path &path,
                        string &warning_out) {
    int const flags = type | ARCHIVE_ENTRY_ACL_STYLE_EXTRA_ID |
                      ARCHIVE_ENTRY_ACL_STYLE_SEPARATOR_COMMA |
                      ARCHIVE_ENTRY_ACL_STYLE_COMPACT;
    std::unique_ptr<char, decltype(&std::free)> raw(
        archive_entry_acl_to_text(ae, nullptr, flags), std::free);
    if (!raw) {
        return {};
    }
    string text(raw.get());
    if (text.find('\n') != string::npos) {
        append_warning(warning_out,
                       format("multiline ACL omitted on {}", display_path(path)));
        return {};
    }
    return text;
}

void populate_extended_metadata(archive *disk, const struct stat &st,
                                const fs::path &path, EntryMeta &meta,
                                string &warning_out) {
    ArchiveEntryHandle ae(archive_entry_new(), archive_entry_free);
    if (!ae) {
        throw std::runtime_error("cannot allocate archive_entry");
    }
    archive_entry_copy_pathname(ae.get(), path.c_str());
    archive_entry_copy_sourcepath(ae.get(), path.c_str());
    int const rc =
        archive_read_disk_entry_from_file(disk, ae.get(), -1, &st);
    if (rc == ARCHIVE_FATAL) {
        const char *msg = archive_error_string(disk);
        throw std::runtime_error(
            format("read metadata {}: {}", display_path(path),
                   msg != nullptr ? msg : "fatal error"));
    }
    if (rc < ARCHIVE_OK) {
        const char *msg = archive_error_string(disk);
        append_warning(warning_out,
                       format("read metadata {}: {}", display_path(path),
                              msg != nullptr ? msg : "warning"));
    }

    if (const char *fflags = archive_entry_fflags_text(ae.get());
        fflags != nullptr && *fflags != '\0') {
        string text(fflags);
        if (text.find('/') != string::npos || text.find('\n') != string::npos) {
            append_warning(
                warning_out,
                format("unsupported fflags omitted on {}", display_path(path)));
        } else {
            meta.fflags_text = std::move(text);
        }
    }

    int const acl_types = archive_entry_acl_types(ae.get());
    if ((acl_types & ARCHIVE_ENTRY_ACL_TYPE_NFS4) != 0) {
        meta.acl_nfs4_text = extract_acl_text(
            ae.get(), ARCHIVE_ENTRY_ACL_TYPE_NFS4, path, warning_out);
    } else {
        if ((acl_types & ARCHIVE_ENTRY_ACL_TYPE_ACCESS) != 0) {
            meta.acl_access_text = extract_acl_text(
                ae.get(), ARCHIVE_ENTRY_ACL_TYPE_ACCESS, path, warning_out);
        }
        if (meta.kind == 'd' &&
            (acl_types & ARCHIVE_ENTRY_ACL_TYPE_DEFAULT) != 0) {
            meta.acl_default_text = extract_acl_text(
                ae.get(), ARCHIVE_ENTRY_ACL_TYPE_DEFAULT, path, warning_out);
        }
    }

    archive_entry_xattr_reset(ae.get());
    const char *xattr_name = nullptr;
    const void *xattr_val = nullptr;
    size_t xattr_size = 0;
    while (archive_entry_xattr_next(ae.get(), &xattr_name, &xattr_val,
                                    &xattr_size) == ARCHIVE_OK) {
        if (xattr_name == nullptr || *xattr_name == '\0') {
            continue;
        }
        string val;
        if (xattr_val != nullptr && xattr_size > 0) {
            val.assign(static_cast<const char *>(xattr_val), xattr_size);
        }
        meta.xattrs.push_back(
            neotape::PlanXattr{string(xattr_name), std::move(val)});
    }
    if (meta.xattrs.size() > 1) {
        std::ranges::sort(
            meta.xattrs, [](const neotape::PlanXattr &a,
                            const neotape::PlanXattr &b) {
                return neotape::plan_xattr_name_less(a.name, b.name);
            });
        auto last = std::unique(meta.xattrs.begin(), meta.xattrs.end(),
                                [](const neotape::PlanXattr &a,
                                   const neotape::PlanXattr &b) {
                                    return a.name == b.name;
                                });
        meta.xattrs.erase(last, meta.xattrs.end());
    }
}

vector<fs::path> sorted_children(const fs::path &path) {
    DIR *dir = opendir(path.c_str());
    if (dir == nullptr) {
        warn(
            format("opendir {}: {}", display_path(path), std::strerror(errno)));
        return {};
    }

    vector<fs::path> children;
    for (;;) {
        errno = 0;
        dirent *entry = readdir(dir);
        if (entry == nullptr) {
            break;
        }
        string_view name(entry->d_name);
        if (name == "." || name == "..") {
            continue;
        }
        children.push_back(path / string(name));
    }
    if (errno != 0) {
        warn(
            format("readdir {}: {}", display_path(path), std::strerror(errno)));
    }
    if (closedir(dir) != 0) {
        warn(format("closedir {}: {}", display_path(path),
                    std::strerror(errno)));
    }

    std::ranges::sort(children);
    return children;
}

struct LstatWork {
    size_t index;
    fs::path path;
    bool one_file_system = false;
    bool hash_files = false;
    std::optional<dev_t> root_device;
    const neotape::SourceSpec *spec = nullptr;
};

struct LstatResult {
    size_t index;
    bool ok = false;
    EntryMeta meta;
    std::exception_ptr error;
    string warning;
};

// An unreadable path yields a warning; a directory on another device under
// --one-file-system is skipped silently. Both leave ok false.
LstatResult stat_entry(size_t index, const fs::path &path,
                       const neotape::SourceSpec &spec, bool one_file_system,
                       bool hash_files, std::optional<dev_t> root_device,
                       archive *disk) {
    LstatResult r{};
    r.index = index;
    struct stat st{};
    if (lstat(path.c_str(), &st) != 0) {
        r.warning =
            format("lstat {}: {}", display_path(path), std::strerror(errno));
        return r;
    }
    if (one_file_system && root_device.has_value() && S_ISDIR(st.st_mode) &&
        st.st_dev != *root_device)
        return r;
    char const kind = kind_from_mode(st.st_mode);
    if (kind == '?') {
        r.warning = format("unsupported file type on {}", display_path(path));
        return r;
    }

    EntryMeta meta{
        .source_path = path,
        .archive_path =
            neotape::archive_path_for_source(spec, path.generic_string()),
        .kind = kind,
        .mode = static_cast<uint16_t>(st.st_mode & 07777),
        .disk_bytes = disk_bytes_from_stat(st),
        .apparent_bytes = apparent_bytes_from_stat(st),
        .device = st.st_dev,
        .inode = st.st_ino,
        .nlink = st.st_nlink,
        .mtime = timestamp_from_timespec(st.st_mtim),
        .atime = timestamp_from_timespec(st.st_atim),
        .uid = st.st_uid,
        .uname = {},
        .gid = st.st_gid,
        .gname = {},
        .rdev = (kind == 'c' || kind == 'b')
                    ? std::optional(neotape::PlanDeviceNumber{
                          .major = static_cast<uint32_t>(major(st.st_rdev)),
                          .minor = static_cast<uint32_t>(minor(st.st_rdev)),
                      })
                    : std::nullopt,
        .blake3_hex = {},
        .link_target = {},
        .fflags_text = {},
        .acl_access_text = {},
        .acl_default_text = {},
        .acl_nfs4_text = {},
        .xattrs = {},
    };
    if (kind == 'l' &&
        !read_symlink_target(path, meta.link_target, r.warning)) {
        return r;
    }
    populate_extended_metadata(disk, st, path, meta, r.warning);
    // A file with more than one link is hashed by SlicePacker::add, which
    // knows whether the entry becomes a hardlink record without a hash.
    if (hash_files && kind == 'f' && st.st_nlink <= 1) {
        meta.blake3_hex = compute_file_blake3(path, r.warning);
    }
    r.ok = true;
    r.meta = std::move(meta);
    return r;
}

// Parallel stat over the children of one directory. Results come back in
// submission order.
class WorkerPool {
    neotape::ClosableQueue<LstatWork> jobs_;
    neotape::ClosableQueue<LstatResult> results_;
    std::vector<std::thread> workers_;
    size_t queue_capacity_;

    static LstatResult run_lstat(const LstatWork &w, archive *disk) {
        try {
            return stat_entry(w.index, w.path, *w.spec, w.one_file_system,
                              w.hash_files, w.root_device, disk);
        } catch (...) {
            LstatResult r{};
            r.index = w.index;
            r.error = std::current_exception();
            return r;
        }
    }

    void worker_loop() {
        ArchiveReadHandle disk = make_disk_reader();
        for (;;) {
            auto opt = jobs_.pop();
            if (!opt) {
                return;
            }
            if (!results_.push(run_lstat(*opt, disk.get()))) {
                return;
            }
        }
    }

  public:
    // `nworkers` must be positive; a serial scan uses no pool.
    explicit WorkerPool(unsigned nworkers)
        : jobs_(static_cast<size_t>(nworkers) * 4),
          results_(static_cast<size_t>(nworkers) * 4),
          queue_capacity_(static_cast<size_t>(nworkers) * 4) {
        for (unsigned i = 0; i < nworkers; i++) {
            workers_.emplace_back(&WorkerPool::worker_loop, this);
        }
    }

    ~WorkerPool() { stop(); }

    void submit(LstatWork w) {
        if (!jobs_.push(std::move(w))) {
            throw std::runtime_error("worker pool is closed");
        }
    }

    std::vector<LstatResult> collect(const vector<fs::path> &paths,
                                     bool one_file_system, bool hash_files,
                                     std::optional<dev_t> root_device,
                                     const neotape::SourceSpec &spec) {
        size_t count = paths.size();
        std::map<size_t, LstatResult> pending;
        size_t submitted = 0;
        size_t received = 0;
        size_t const window = queue_capacity_;

        auto submit_more = [&] {
            while (submitted < count && submitted - received < window) {
                submit(LstatWork{submitted, paths[submitted], one_file_system,
                                 hash_files, root_device, &spec});
                ++submitted;
            }
        };

        submit_more();
        while (received < count) {
            auto r = results_.pop();
            if (!r) {
                throw std::runtime_error(
                    "worker pool closed while waiting for lstat results");
            }
            ++received;
            if (r->error) {
                std::rethrow_exception(r->error);
            }
            if (!r->warning.empty()) {
                warn(r->warning);
            }
            pending[r->index] = std::move(*r);
            submit_more();
        }

        std::vector<LstatResult> out;
        out.reserve(count);
        for (auto &[_, r] : pending) {
            out.push_back(std::move(r));
        }
        return out;
    }

    void stop() {
        jobs_.close();
        results_.close();
        for (auto &t : workers_) {
            if (t.joinable()) {
                t.join();
            }
        }
        workers_.clear();
    }
};

// ====================== Name Resolution ==========================

class NameCache {
    std::unordered_map<uid_t, string> uid_to_name_;
    std::unordered_map<gid_t, string> gid_to_name_;

  public:
    string resolve_user(uid_t uid) {
        auto it = uid_to_name_.find(uid);
        if (it != uid_to_name_.end()) {
            return it->second;
        }
        string name = lookup_user(uid);
        uid_to_name_[uid] = name;
        return name;
    }

    string resolve_group(gid_t gid) {
        auto it = gid_to_name_.find(gid);
        if (it != gid_to_name_.end()) {
            return it->second;
        }
        string name = lookup_group(gid);
        gid_to_name_[gid] = name;
        return name;
    }

  private:
    static string lookup_user(uid_t uid) {
        long const bufsize = sysconf(_SC_GETPW_R_SIZE_MAX);
        size_t const sz = bufsize > 0 ? static_cast<size_t>(bufsize) : 16384;
        string buf(sz, '\0');
        struct passwd pwd{};
        struct passwd *result = nullptr;
        int const rc = getpwuid_r(uid, &pwd, buf.data(), sz, &result);
        if (rc != 0 || result == nullptr) {
            return {};
        }
        return string(result->pw_name);
    }

    static string lookup_group(gid_t gid) {
        long const bufsize = sysconf(_SC_GETGR_R_SIZE_MAX);
        size_t const sz = bufsize > 0 ? static_cast<size_t>(bufsize) : 16384;
        string buf(sz, '\0');
        struct group grp{};
        struct group *result = nullptr;
        int const rc = getgrgid_r(gid, &grp, buf.data(), sz, &result);
        if (rc != 0 || result == nullptr) {
            return {};
        }
        return string(result->gr_name);
    }
};

// ====================== Streaming Slice Packing ==================

uint64_t string_heap_bytes(const string &s) {
    return s.size() <= 15 ? 0 : s.size();
}

// A plan reader with the same limit must be able to read each slice. The
// reader counts plan_link_target_overhead and the path for an entry with a
// link count. This count must not be more than the count below, which has
// sizeof(EntryMeta) and each path of more than 15 bytes.
static_assert(sizeof(EntryMeta) >= neotape::plan_link_target_overhead + 15);

uint64_t entry_allocated_bytes(const EntryMeta &entry) {
    uint64_t bytes = sizeof(EntryMeta);
    bytes += string_heap_bytes(entry.source_path.native());
    bytes += string_heap_bytes(entry.archive_path);
    bytes += string_heap_bytes(entry.uname);
    bytes += string_heap_bytes(entry.gname);
    bytes += string_heap_bytes(entry.blake3_hex);
    bytes += string_heap_bytes(entry.link_target);
    bytes += string_heap_bytes(entry.fflags_text);
    bytes += string_heap_bytes(entry.acl_access_text);
    bytes += string_heap_bytes(entry.acl_default_text);
    bytes += string_heap_bytes(entry.acl_nfs4_text);
    for (const auto &x : entry.xattrs) {
        bytes += sizeof(neotape::PlanXattr) + string_heap_bytes(x.name) +
                 string_heap_bytes(x.value);
    }
    return bytes;
}

void emit_slice(const SlicePlan &slice, const Options &opts, uint64_t slice_num,
                vector<uint64_t> &slice_sizes) {
    for (size_t i = 0; i < slice.entries.size(); ++i) {
        const EntryMeta &e = slice.entries[i];
        neotape::write_plan_record(
            opts.meta_out,
            neotape::PlanRecord{
                .chdir_dir = std::nullopt,
                .entry =
                    neotape::PlannedEntry{
                        .slice = slice_num,
                        .file_num = i,
                        .kind = e.kind,
                        .mode = e.mode,
                        .size = e.apparent_bytes,
                        .mtime = e.mtime,
                        .atime = e.atime,
                        .uid = static_cast<uint32_t>(e.uid),
                        .uname = e.uname,
                        .gid = static_cast<uint32_t>(e.gid),
                        .gname = e.gname,
                        .rdev = e.rdev,
                        .blake3_hex = e.blake3_hex,
                        .path = e.archive_path,
                        .link_target = e.link_target,
                        .fflags_text = e.fflags_text,
                        .acl_access_text = e.acl_access_text,
                        .acl_default_text = e.acl_default_text,
                        .acl_nfs4_text = e.acl_nfs4_text,
                        .xattrs = e.xattrs,
                        // A directory always has more links than one, and
                        // no hardlink record names it.
                        .nlink = e.kind == 'd' || e.kind == 'h'
                                     ? 1
                                     : static_cast<uint64_t>(e.nlink),
                    },
            });
    }
    std::cerr << format("neotape-plan: slice: id={} entries={} size={}\n",
                        slice_num, slice.entries.size(),
                        neotape::humanize_number(slice.apparent_bytes));
    slice_sizes.push_back(slice.apparent_bytes);

    if (!opts.verbose) {
        return;
    }
    for (const EntryMeta &entry : slice.entries) {
        std::cerr << format(
            "neotape-plan: entry: kind={} size={} uid={} user={} gid={} "
            "group={} path={}\n",
            entry.kind, neotape::humanize_number(entry.apparent_bytes),
            entry.uid, entry.uname, entry.gid, entry.gname,
            display_path(entry.source_path));
    }
}

uint64_t slice_preadd_limit(const Options &opts) {
    const uint64_t half = opts.slice_size / 2;
    if (opts.slice_size > std::numeric_limits<uint64_t>::max() - half) {
        return std::numeric_limits<uint64_t>::max();
    }
    return opts.slice_size + half;
}

bool should_start_next_slice(const SlicePlan &slice, const EntryMeta &entry,
                             const Options &opts) {
    if (slice.entries.empty()) {
        return false;
    }
    if (slice.sealed) {
        return true;
    }
    const uint64_t limit = slice_preadd_limit(opts);
    return slice.apparent_bytes > limit ||
           entry.apparent_bytes > limit - slice.apparent_bytes;
}

class SlicePacker {
    const Options &opts_;
    uint64_t &slice_num_;
    ScanTotals &totals_;
    vector<uint64_t> &slice_sizes_;
    std::deque<SlicePlan> pending_;
    uint64_t total_allocated_bytes_ = 0;

    void evict_if_needed() {
        while (!pending_.empty() &&
               total_allocated_bytes_ >= opts_.metadata_buffer_size &&
               (pending_.size() > 1 || pending_.front().sealed ||
                pending_.front().allocated_bytes >=
                    opts_.metadata_buffer_size)) {
            total_allocated_bytes_ -= pending_.front().allocated_bytes;
            emit_slice(pending_.front(), opts_, slice_num_++, slice_sizes_);
            pending_.pop_front();
        }
    }

    void append_to_slice(SlicePlan &slice, EntryMeta entry) {
        uint64_t const entry_bytes = entry_allocated_bytes(entry);
        slice.apparent_bytes += entry.apparent_bytes;
        slice.allocated_bytes += entry_bytes;
        total_allocated_bytes_ += entry_bytes;
        totals_.entries += 1;
        totals_.apparent_bytes += entry.apparent_bytes;
        slice.entries.push_back(std::move(entry));
        if (slice.apparent_bytes >= opts_.slice_size) {
            slice.sealed = true;
        }
    }

  public:
    SlicePacker(const Options &opts, uint64_t &slice_num, ScanTotals &totals,
                vector<uint64_t> &slice_sizes)
        : opts_(opts), slice_num_(slice_num), totals_(totals),
          slice_sizes_(slice_sizes) {}

    void add(EntryMeta entry) {
        if (entry.kind != 'd' && entry.nlink > 1) {
            InodeKey const key{entry.device, entry.inode};
            for (auto &slice : pending_) {
                auto it = slice.inode_first_path.find(key);
                if (it != slice.inode_first_path.end()) {
                    entry.kind = 'h';
                    entry.link_target = it->second;
                    entry.apparent_bytes = 0;
                    entry.disk_bytes = 0;
                    entry.rdev = std::nullopt;
                    entry.blake3_hex.clear();
                    entry.fflags_text.clear();
                    entry.acl_access_text.clear();
                    entry.acl_default_text.clear();
                    entry.acl_nfs4_text.clear();
                    entry.xattrs.clear();
                    append_to_slice(slice, std::move(entry));
                    evict_if_needed();
                    return;
                }
            }
        }

        // The scan hashed the files with one link. This entry has more and
        // is the first of its inode in the slice.
        if (opts_.hash_files && entry.kind == 'f' && entry.nlink > 1) {
            string hash_warn;
            entry.blake3_hex =
                compute_file_blake3(entry.source_path, hash_warn);
            if (!hash_warn.empty()) {
                warn(hash_warn);
            }
        }

        if (pending_.empty() ||
            should_start_next_slice(pending_.back(), entry, opts_)) {
            if (!pending_.empty()) {
                pending_.back().sealed = true;
            }
            pending_.emplace_back();
        }

        SlicePlan &target = pending_.back();
        if (entry.kind != 'd' && entry.kind != 'h' && entry.nlink > 1) {
            target.inode_first_path.try_emplace(
                InodeKey{entry.device, entry.inode}, entry.archive_path);
        }
        append_to_slice(target, std::move(entry));
        evict_if_needed();
    }

    void flush_all() {
        while (!pending_.empty()) {
            total_allocated_bytes_ -= pending_.front().allocated_bytes;
            emit_slice(pending_.front(), opts_, slice_num_++, slice_sizes_);
            pending_.pop_front();
        }
    }
};

constexpr size_t directory_frontier_capacity = 4096;

class PlannerScanner {
    struct DirectoryWork {
        fs::path path;
        const neotape::SourceSpec *spec = nullptr;
        std::optional<dev_t> root_device;
    };

    const Options &opts_;
    SlicePacker &packer_;
    WorkerPool *pool_;
    ArchiveReadHandle serial_disk_;
    std::deque<DirectoryWork> frontier_;
    NameCache name_cache_;

    void resolve_names(EntryMeta &meta) {
        meta.uname = name_cache_.resolve_user(meta.uid);
        meta.gname = name_cache_.resolve_group(meta.gid);
    }

    vector<LstatResult> stat_children(const vector<fs::path> &children,
                                      const neotape::SourceSpec &spec,
                                      std::optional<dev_t> root_device) {
        if (pool_ != nullptr) {
            return pool_->collect(children, opts_.one_file_system,
                                  opts_.hash_files, root_device, spec);
        }

        vector<LstatResult> results;
        results.reserve(children.size());
        for (size_t i = 0; i < children.size(); ++i) {
            LstatResult r =
                stat_entry(i, children[i], spec, opts_.one_file_system,
                           opts_.hash_files, root_device, serial_disk_.get());
            if (!r.warning.empty()) {
                warn(r.warning);
            }
            results.push_back(std::move(r));
        }
        return results;
    }

    void enqueue_directory(fs::path path, const neotape::SourceSpec &spec,
                           std::optional<dev_t> root_device) {
        while (frontier_.size() >= directory_frontier_capacity) {
            process_one_directory();
        }
        frontier_.push_back(DirectoryWork{
            .path = std::move(path),
            .spec = &spec,
            .root_device = root_device,
        });
    }

    void process_one_directory() {
        DirectoryWork const dir = std::move(frontier_.front());
        frontier_.pop_front();

        vector<fs::path> const children = sorted_children(dir.path);
        if (children.empty()) {
            return;
        }

        for (auto &r : stat_children(children, *dir.spec, dir.root_device)) {
            if (!r.ok) {
                continue;
            }

            resolve_names(r.meta);
            bool const is_dir = (r.meta.kind == 'd');
            fs::path const child_dir =
                is_dir ? r.meta.source_path : fs::path{};
            packer_.add(std::move(r.meta));
            if (is_dir) {
                enqueue_directory(child_dir, *dir.spec, dir.root_device);
            }
        }
    }

  public:
    PlannerScanner(const Options &opts, SlicePacker &packer, WorkerPool *pool)
        : opts_(opts), packer_(packer), pool_(pool),
          serial_disk_(make_disk_reader()) {}

    void scan_source(const neotape::SourceSpec &spec) {
        LstatResult root = stat_entry(0, spec.open_path, spec, false,
                                      opts_.hash_files, {}, serial_disk_.get());
        if (!root.ok)
            fail(root.warning);
        if (!root.warning.empty()) {
            warn(root.warning);
        }
        std::optional<dev_t> const root_device = root.meta.device;
        resolve_names(root.meta);
        bool const is_dir = (root.meta.kind == 'd');
        packer_.add(std::move(root.meta));

        if (!is_dir) {
            return;
        }

        enqueue_directory(spec.open_path, spec, root_device);
        while (!frontier_.empty()) {
            process_one_directory();
        }
    }
};

// A plan reader opens each planned path from the base directory of the plan.
// The planner strips the leading '/' of an absolute source, so such a path
// names the source only when the base directory is '/'. Any other base
// directory gives a path that names no file, or a different file.
void require_plan_path_names_source(const neotape::SourceSpec &spec,
                                    const fs::path &source) {
    fs::path const from_base =
        fs::absolute(spec.archive_prefix.empty() ? "." : spec.archive_prefix)
            .lexically_normal();
    if (from_base == spec.open_path)
        return;
    fail(format("source {} has the plan path '{}', which does not name it "
                "from the base directory {}; use -C / with an absolute source",
                source.string(), spec.archive_prefix,
                fs::current_path().string()));
}

void run_plan(Options &opts) {
    neotape::StdioFile output =
        opts.output_path == "-"
            ? neotape::StdioFile(stdout)
            : neotape::StdioFile::open(opts.output_path, "wb");
    opts.meta_out = output.get();

    if (!opts.chdir_dir.empty()) {
        if (chdir(opts.chdir_dir.c_str()) != 0) {
            fail(format("chdir {}: {}", opts.chdir_dir, std::strerror(errno)));
        }
        neotape::write_plan_record(opts.meta_out, {opts.chdir_dir, {}});
    }

    vector<neotape::SourceSpec> sources;
    sources.reserve(opts.sources.size());
    for (const fs::path &source : opts.sources) {
        sources.push_back(neotape::make_source_spec(source.generic_string()));
        require_plan_path_names_source(sources.back(), source);
    }

    vector<uint64_t> slice_sizes;
    ScanTotals totals;
    uint64_t slice_num = 0;
    SlicePacker packer(opts, slice_num, totals, slice_sizes);

    unsigned const nworkers = opts.io_threads > 0 ? opts.io_threads - 1 : 0;
    std::optional<WorkerPool> pool;
    if (nworkers > 0) {
        pool.emplace(nworkers);
    }

    PlannerScanner scanner(opts, packer, pool ? &*pool : nullptr);
    for (const neotape::SourceSpec &spec : sources) {
        scanner.scan_source(spec);
    }

    pool.reset();
    packer.flush_all();

    // Plan records were checked as written; the close reports what the
    // stdio buffer still held.
    output.close(opts.output_path);

    std::cerr << format("neotape-plan: scan complete: entries={} "
                        "total_size={} target_slice={} buffer_size={}\n",
                        totals.entries,
                        neotape::humanize_number(totals.apparent_bytes),
                        neotape::humanize_number(opts.slice_size),
                        neotape::humanize_number(opts.metadata_buffer_size));

    if (!slice_sizes.empty()) {
        uint64_t min_sz = slice_sizes[0];
        uint64_t max_sz = slice_sizes[0];
        uint64_t sum_sz = 0;
        for (uint64_t const sz : slice_sizes) {
            min_sz = std::min(sz, min_sz);
            max_sz = std::max(sz, max_sz);
            sum_sz += sz;
        }
        double const avg = static_cast<double>(sum_sz) / slice_sizes.size();
        double var_sum = 0;
        for (uint64_t const sz : slice_sizes) {
            double const d = static_cast<double>(sz) - avg;
            var_sum += d * d;
        }
        double const stddev = std::sqrt(var_sum / slice_sizes.size());
        std::cerr << format(
            "neotape-plan: slice summary: slices={} min={} avg={} max={} "
            "stddev={}\n",
            slice_sizes.size(), neotape::humanize_number(min_sz),
            neotape::humanize_number(static_cast<uint64_t>(avg)),
            neotape::humanize_number(max_sz),
            neotape::humanize_number(static_cast<uint64_t>(stddev)));
    }
}

} // namespace

int main(int argc, char **argv) {
    neotape::program_name = "neotape-plan";
    try {
        Options opts = parse_args(argc, argv);
        run_plan(opts);
        return 0;

    } catch (const std::exception &e) {
        fail(e.what());
    }
}
