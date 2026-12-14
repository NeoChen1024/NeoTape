#include "neotape/common.hpp"
#include "neotape/plan.hpp"

#include <algorithm>
#include <cstdint>
#include <format>
#include <limits>
#include <span>
#include <stdexcept>
#include <string_view>
#include <utility>
#include <vector>

namespace neotape {
namespace {

using std::format;
using std::string;
using std::string_view;
using std::vector;

uint64_t parse_canonical_uint(string_view field, string_view name,
                              uint64_t maximum = std::numeric_limits<uint64_t>::max()) {
    if (field.empty()) {
        throw std::runtime_error(format("empty {}", name));
    }
    if (field.size() > 1 && field.front() == '0') {
        throw std::runtime_error(format("invalid {} (leading zero)", name));
    }
    for (char const c : field) {
        if (c < '0' || c > '9') {
            throw std::runtime_error(format("invalid {}", name));
        }
    }
    return parse_uint(field, name, 0, maximum);
}

uint16_t parse_mode(string_view field) {
    if (field.empty() || field.size() > 4) {
        throw std::runtime_error("invalid mode");
    }
    uint16_t value = 0;
    for (char const c : field) {
        if (c < '0' || c > '7') {
            throw std::runtime_error("invalid mode");
        }
        value = static_cast<uint16_t>((value << 3) | static_cast<uint16_t>(c - '0'));
    }
    return value;
}

std::optional<PlanTimestamp> parse_timestamp(string_view field, string_view name) {
    if (field.empty()) {
        return std::nullopt;
    }
    size_t const dot = field.find('.');
    string_view const sec_part = dot == string_view::npos ? field : field.substr(0, dot);
    uint32_t nsec = 0;
    if (dot != string_view::npos) {
        string_view const nsec_part = field.substr(dot + 1);
        if (nsec_part.size() != 9 || nsec_part.find('.') != string_view::npos) {
            throw std::runtime_error(format("invalid {} nanoseconds", name));
        }
        for (char const c : nsec_part) {
            if (c < '0' || c > '9') {
                throw std::runtime_error(format("invalid {} nanoseconds", name));
            }
            nsec = nsec * 10U + static_cast<uint32_t>(c - '0');
        }
    }
    if (sec_part.empty() || sec_part == "-0" || sec_part == "-") {
        throw std::runtime_error(format("invalid {}", name));
    }
    size_t const digit_start = sec_part.front() == '-' ? 1 : 0;
    string_view const digits = sec_part.substr(digit_start);
    if (digits.empty() || (digits.size() > 1 && digits.front() == '0')) {
        throw std::runtime_error(format("invalid {}", name));
    }
    for (char const c : digits) {
        if (c < '0' || c > '9') {
            throw std::runtime_error(format("invalid {}", name));
        }
    }
    return PlanTimestamp{parse_int64(sec_part, name), nsec};
}

std::optional<uint32_t> parse_optional_id(string_view field, string_view name) {
    if (field.empty()) {
        return std::nullopt;
    }
    return static_cast<uint32_t>(
        parse_canonical_uint(field, name, std::numeric_limits<uint32_t>::max()));
}

std::optional<PlanDeviceNumber> parse_rdev(string_view field, char kind) {
    bool const needs_rdev = (kind == 'c' || kind == 'b');
    if (!needs_rdev) {
        if (!field.empty()) {
            throw std::runtime_error("unexpected rdev for entry kind");
        }
        return std::nullopt;
    }
    size_t const colon = field.find(':');
    if (colon == string_view::npos || field.find(':', colon + 1) != string_view::npos) {
        throw std::runtime_error("invalid rdev");
    }
    constexpr uint64_t max_id = std::numeric_limits<uint32_t>::max();
    return PlanDeviceNumber{
        .major = static_cast<uint32_t>(
            parse_canonical_uint(field.substr(0, colon), "device major", max_id)),
        .minor = static_cast<uint32_t>(
            parse_canonical_uint(field.substr(colon + 1), "device minor", max_id)),
    };
}

void validate_blake3_field(string_view field, char kind) {
    if (field.empty()) {
        return;
    }
    if (kind != 'f') {
        throw std::runtime_error("unexpected blake3 digest for non-regular file");
    }
    if (!is_lower_hex(field, 64)) {
        throw std::runtime_error(
            "blake3 digest is not 64 lowercase hex characters");
    }
}

void validate_ext_field(string_view ext, char kind) {
    constexpr string_view canonical_order = "lkfadnx";
    size_t prev_pos = 0;
    bool has_l = false, has_k = false, has_a = false, has_d = false,
         has_n = false;
    for (size_t i = 0; i < ext.size(); ++i) {
        char const flag = ext[i];
        size_t const pos = canonical_order.find(flag);
        if (pos == string_view::npos) {
            throw std::runtime_error("unknown ext flag");
        }
        if (i > 0 && pos <= prev_pos) {
            throw std::runtime_error("out-of-order or duplicate ext flag");
        }
        prev_pos = pos;
        has_l = has_l || flag == 'l';
        has_k = has_k || flag == 'k';
        has_a = has_a || flag == 'a';
        has_d = has_d || flag == 'd';
        has_n = has_n || flag == 'n';
    }
    if (has_l != (kind == 'h' || kind == 'l')) {
        throw std::runtime_error("ext 'l' flag mismatches entry kind");
    }
    if (has_k && (kind == 'h' || kind == 'd')) {
        throw std::runtime_error(
            "ext 'k' flag not permitted for hardlinks and directories");
    }
    if (has_d && kind != 'd') {
        throw std::runtime_error("ext 'd' flag only permitted for directories");
    }
    if (has_n && (has_a || has_d)) {
        throw std::runtime_error("ext 'n' flag is mutually exclusive with 'a' and 'd'");
    }
}

struct ParsedMainRecord {
    PlanRecord record;
    string ext;
};

// Errors name the offending field; the caller prefixes the record location.
ParsedMainRecord parse_main_record(string_view text) {
    if (text.starts_with("/chdir/")) {
        return ParsedMainRecord{
            .record = PlanRecord{.chdir_dir = string(text.substr(7)),
                                 .entry = std::nullopt},
            .ext = {},
        };
    }
    if (text.empty() || text.front() != '/') {
        throw std::runtime_error("invalid plan record");
    }

    // 14 slash-delimited fields:
    // slice/file_num/kind/ext/mode/size/mtime/atime/uid/uname/gid/gname/rdev/blake3
    // — then the remainder is filepath.
    vector<string_view> fields;
    fields.reserve(14);
    size_t start = 1;
    for (size_t i = 1; i <= text.size() && fields.size() < 14; ++i) {
        if (i == text.size() || text[i] == '/') {
            fields.emplace_back(text.substr(start, i - start));
            start = i + 1;
        }
    }
    if (fields.size() != 14 || start > text.size()) {
        throw std::runtime_error("invalid entry record");
    }

    string_view const entry_path = text.substr(start);
    if (entry_path.empty() || entry_path.front() == '/' || fields[2].size() != 1) {
        throw std::runtime_error("invalid entry kind or path");
    }

    char const kind = fields[2][0];
    if (string_view("fhdlcbps").find(kind) == string_view::npos) {
        throw std::runtime_error("invalid entry kind or path");
    }
    string_view const ext = fields[3];
    validate_ext_field(ext, kind);

    uint16_t const mode = parse_mode(fields[4]);
    uint64_t const size = parse_canonical_uint(fields[5], "size");
    if (kind != 'f' && size != 0) {
        throw std::runtime_error("non-regular entry size must be zero");
    }

    validate_blake3_field(fields[13], kind);

    PlannedEntry entry;
    entry.slice = parse_canonical_uint(fields[0], "slice");
    entry.file_num = parse_canonical_uint(fields[1], "file number");
    entry.kind = kind;
    entry.mode = mode;
    entry.size = size;
    entry.mtime = parse_timestamp(fields[6], "mtime");
    entry.atime = parse_timestamp(fields[7], "atime");
    entry.uid = parse_optional_id(fields[8], "owner ID");
    entry.uname = string(fields[9]);
    entry.gid = parse_optional_id(fields[10], "group ID");
    entry.gname = string(fields[11]);
    entry.rdev = parse_rdev(fields[12], kind);
    entry.blake3_hex = string(fields[13]);
    entry.path = string(entry_path);

    return ParsedMainRecord{
        .record =
            PlanRecord{
                .chdir_dir = std::nullopt,
                .entry = std::move(entry),
            },
        .ext = string(ext),
    };
}

string decode_hex_string(string_view hex, string_view name) {
    vector<uint8_t> const bytes = hex_decode_lower(hex, name);
    return string(reinterpret_cast<const char *>(bytes.data()), bytes.size());
}

vector<PlanXattr> parse_xattr_subrecord(string_view payload) {
    if (payload.empty()) {
        throw std::runtime_error("empty xattr sub-entry record");
    }
    vector<PlanXattr> out;
    size_t pos = 0;
    while (pos <= payload.size()) {
        size_t const slash = payload.find('/', pos);
        string_view const item = slash == string_view::npos
                                     ? payload.substr(pos)
                                     : payload.substr(pos, slash - pos);
        size_t const colon = item.find(':');
        if (colon == string_view::npos || colon == 0 ||
            item.find(':', colon + 1) != string_view::npos) {
            throw std::runtime_error("malformed xattr pair");
        }
        string name = decode_hex_string(item.substr(0, colon), "xattr name");
        if (name.find('\0') != string::npos) {
            throw std::runtime_error("xattr name contains NUL");
        }
        if (!out.empty() && !plan_xattr_name_less(out.back().name, name)) {
            throw std::runtime_error("unsorted or duplicate xattr name");
        }
        string value = decode_hex_string(item.substr(colon + 1), "xattr value");
        out.push_back(PlanXattr{std::move(name), std::move(value)});
        if (slash == string_view::npos) {
            break;
        }
        pos = slash + 1;
        if (pos == payload.size()) {
            throw std::runtime_error("trailing '/' in xattr sub-entry record");
        }
    }
    return out;
}

void apply_sub_record(PlannedEntry &entry, char sub_kind, string_view text) {
    switch (sub_kind) {
    case 'l': {
        constexpr string_view prefix = "/link/";
        if (!text.starts_with(prefix) || text.size() == prefix.size()) {
            throw std::runtime_error("expected /link/ sub-entry record");
        }
        entry.link_target.assign(text.substr(prefix.size()));
        return;
    }
    case 'k': {
        constexpr string_view prefix = "/nlink/";
        if (!text.starts_with(prefix)) {
            throw std::runtime_error("expected /nlink/ sub-entry record");
        }
        entry.nlink =
            parse_canonical_uint(text.substr(prefix.size()), "link count");
        if (entry.nlink < 2) {
            throw std::runtime_error("link count below 2 in /nlink/ record");
        }
        return;
    }
    case 'f': {
        constexpr string_view prefix = "/fflags/";
        if (!text.starts_with(prefix) || text.size() == prefix.size()) {
            throw std::runtime_error("expected /fflags/ sub-entry record");
        }
        string_view const val = text.substr(prefix.size());
        if (val.find('/') != string_view::npos || val.find('\n') != string_view::npos) {
            throw std::runtime_error("invalid character in /fflags/ sub-entry record");
        }
        entry.fflags_text.assign(val);
        return;
    }
    case 'a': {
        constexpr string_view prefix = "/acl:access/";
        if (!text.starts_with(prefix) || text.size() == prefix.size()) {
            throw std::runtime_error("expected /acl:access/ sub-entry record");
        }
        string_view const val = text.substr(prefix.size());
        if (val.find('\n') != string_view::npos) {
            throw std::runtime_error("newline in /acl:access/ sub-entry record");
        }
        entry.acl_access_text.assign(val);
        return;
    }
    case 'd': {
        constexpr string_view prefix = "/acl:default/";
        if (!text.starts_with(prefix) || text.size() == prefix.size()) {
            throw std::runtime_error("expected /acl:default/ sub-entry record");
        }
        string_view const val = text.substr(prefix.size());
        if (val.find('\n') != string_view::npos) {
            throw std::runtime_error("newline in /acl:default/ sub-entry record");
        }
        entry.acl_default_text.assign(val);
        return;
    }
    case 'n': {
        constexpr string_view prefix = "/acl:nfs4/";
        if (!text.starts_with(prefix) || text.size() == prefix.size()) {
            throw std::runtime_error("expected /acl:nfs4/ sub-entry record");
        }
        string_view const val = text.substr(prefix.size());
        if (val.find('\n') != string_view::npos) {
            throw std::runtime_error("newline in /acl:nfs4/ sub-entry record");
        }
        entry.acl_nfs4_text.assign(val);
        return;
    }
    case 'x': {
        constexpr string_view prefix = "/xattr/";
        if (!text.starts_with(prefix)) {
            throw std::runtime_error("expected /xattr/ sub-entry record");
        }
        entry.xattrs = parse_xattr_subrecord(text.substr(prefix.size()));
        return;
    }
    default:
        throw std::runtime_error("unknown sub-entry type");
    }
}

string format_plan_timestamp(const std::optional<PlanTimestamp> &ts) {
    if (!ts) {
        return {};
    }
    if (ts->nsec >= 1'000'000'000U) {
        throw std::invalid_argument("plan timestamp nsec out of range");
    }
    if (ts->nsec == 0) {
        return std::to_string(ts->sec);
    }
    return format("{}.{:09}", ts->sec, ts->nsec);
}

string build_ext_string(const PlannedEntry &e) {
    string ext;
    if (!e.link_target.empty()) {
        ext.push_back('l');
    }
    if (e.nlink > 1) {
        ext.push_back('k');
    }
    if (!e.fflags_text.empty()) {
        ext.push_back('f');
    }
    if (!e.acl_access_text.empty()) {
        ext.push_back('a');
    }
    if (!e.acl_default_text.empty()) {
        ext.push_back('d');
    }
    if (!e.acl_nfs4_text.empty()) {
        ext.push_back('n');
    }
    if (!e.xattrs.empty()) {
        ext.push_back('x');
    }
    validate_ext_field(ext, e.kind);
    return ext;
}

void write_terminated_record(FILE *output, string_view record) {
    if (std::fwrite(record.data(), 1, record.size(), output) != record.size() ||
        std::fwrite("\0\n", 1, 2, output) != 2) {
        throw std::runtime_error("write plan record failed");
    }
}

string encode_hex_bytes(string_view raw) {
    return hex_encode(std::span<const uint8_t>(
        reinterpret_cast<const uint8_t *>(raw.data()), raw.size()));
}

} // namespace

bool plan_xattr_name_less(string_view a, string_view b) {
    return std::lexicographical_compare(
        reinterpret_cast<const unsigned char *>(a.data()),
        reinterpret_cast<const unsigned char *>(a.data() + a.size()),
        reinterpret_cast<const unsigned char *>(b.data()),
        reinterpret_cast<const unsigned char *>(b.data() + b.size()));
}

NulLfRecord read_nul_lf_record(std::istream &input, std::string &text) {
    if (!std::getline(input, text, '\0'))
        return text.empty() && input.eof() ? NulLfRecord::end
                                           : NulLfRecord::truncated;
    if (input.eof())
        return NulLfRecord::truncated;
    int const next = input.get();
    if (next == std::char_traits<char>::eof())
        return NulLfRecord::truncated;
    return next == '\n' ? NulLfRecord::record : NulLfRecord::malformed;
}

PlanReader::PlanReader(const std::filesystem::path &path,
                       PlanReaderOptions options)
    : file_(path, std::ios::binary), input_(file_), path_(path),
      options_(std::move(options)) {
    if (!file_)
        throw std::runtime_error("open plan: " + path.string());
}

PlanReader::PlanReader(std::istream &input, std::filesystem::path name,
                       PlanReaderOptions options)
    : input_(input), path_(std::move(name)), options_(std::move(options)) {}

void PlanReader::note_link_target(const PlannedEntry &entry) {
    if (slice_unchecked_)
        return;
    if (slice_link_target_bytes_ < options_.metadata_buffer_size) {
        slice_link_target_bytes_ +=
            plan_link_target_overhead + entry.path.size();
        slice_link_targets_.insert(entry.path);
        return;
    }
    if (!options_.on_unchecked_slice)
        throw std::runtime_error(std::format(
            "slice {} has more hardlink targets than the metadata buffer of "
            "{} bytes can hold; use a larger --metadata-buffer-size",
            entry.slice, options_.metadata_buffer_size));
    slice_unchecked_ = true;
    slice_link_targets_ = {};
    slice_link_target_bytes_ = 0;
    if (!reported_unchecked_) {
        reported_unchecked_ = true;
        options_.on_unchecked_slice(entry.slice);
    }
}

std::optional<PlanRecord> PlanReader::next() {
    std::string record;
    NulLfRecord const framing = read_nul_lf_record(input_, record);
    if (input_.bad())
        throw std::runtime_error("read plan: " + path_.string());
    if (framing == NulLfRecord::end)
        return std::nullopt;
    ++record_num_;
    try {
        if (framing != NulLfRecord::record)
            throw std::runtime_error("unterminated plan record");
        ParsedMainRecord parsed = parse_main_record(record);
        if (parsed.record.chdir_dir) {
            if (record_num_ != 1 || parsed.record.chdir_dir->empty())
                throw std::runtime_error(
                    "chdir must be the first non-empty plan directive");
            return parsed.record;
        }

        PlannedEntry &entry = *parsed.record.entry;
        bool const valid =
            !previous_ ? (entry.slice == 0 && entry.file_num == 0)
            : entry.slice == previous_->slice
                ? (previous_->file_num != UINT64_MAX &&
                   entry.file_num == previous_->file_num + 1)
                : (previous_->slice != UINT64_MAX &&
                   entry.slice == previous_->slice + 1 && entry.file_num == 0);
        if (!valid)
            throw std::runtime_error("non-contiguous plan slice or file number");

        for (char const sub_kind : parsed.ext) {
            std::string sub_record;
            NulLfRecord const sub_framing =
                read_nul_lf_record(input_, sub_record);
            if (input_.bad())
                throw std::runtime_error("read plan: " + path_.string());
            if (sub_framing == NulLfRecord::end)
                throw std::runtime_error("missing expected sub-entry record");
            ++record_num_;
            if (sub_framing != NulLfRecord::record)
                throw std::runtime_error("unterminated sub-entry plan record");
            apply_sub_record(entry, sub_kind, sub_record);
        }

        if (previous_ && entry.slice != previous_->slice) {
            slice_link_targets_.clear();
            slice_link_target_bytes_ = 0;
            slice_unchecked_ = false;
        }
        if (entry.kind == 'h') {
            if (!slice_unchecked_ &&
                !slice_link_targets_.contains(entry.link_target))
                throw std::runtime_error(
                    "hardlink target is not an earlier entry of the slice "
                    "that has a link count");
        } else if (entry.nlink > 1) {
            note_link_target(entry);
        }

        previous_ = entry;
        return parsed.record;
    } catch (const std::exception &error) {
        throw std::runtime_error(
            std::format("{}:{}: {}", path_.string(), record_num_, error.what()));
    }
}

void write_plan_record(FILE *output, const PlanRecord &record) {
    if (record.chdir_dir) {
        if (record.chdir_dir->empty()) {
            throw std::invalid_argument("empty chdir directive");
        }
        write_terminated_record(output, "/chdir/" + *record.chdir_dir);
        return;
    }
    if (!record.entry) {
        throw std::invalid_argument("empty plan record");
    }

    const auto &e = *record.entry;
    if (string_view("fhdlcbps").find(e.kind) == string_view::npos ||
        e.path.empty() || e.path.front() == '/') {
        throw std::invalid_argument("invalid plan entry kind or path");
    }
    if (e.mode > 07777) {
        throw std::invalid_argument("invalid plan entry mode");
    }
    if (e.kind != 'f' && e.size != 0) {
        throw std::invalid_argument("non-regular plan entry must have size 0");
    }
    if (e.kind == 'c' || e.kind == 'b') {
        if (!e.rdev) {
            throw std::invalid_argument("device plan entry requires rdev");
        }
    } else if (e.rdev) {
        throw std::invalid_argument("unexpected rdev on non-device plan entry");
    }
    validate_blake3_field(e.blake3_hex, e.kind);
    if (e.nlink == 0) {
        throw std::invalid_argument("plan entry link count must not be 0");
    }
    string const ext = build_ext_string(e);

    auto sanitize_name = [](const string &value) -> string {
        return value.find_first_of(string("/\0", 2)) == string::npos
                   ? value
                   : string{};
    };
    string const uid_str = e.uid ? std::to_string(*e.uid) : string{};
    string const gid_str = e.gid ? std::to_string(*e.gid) : string{};
    string const rdev_str =
        e.rdev ? format("{}:{}", e.rdev->major, e.rdev->minor) : string{};

    string const main_line = format(
        "/{}/{}/{}/{}/{:04o}/{}/{}/{}/{}/{}/{}/{}/{}/{}/{}", e.slice,
        e.file_num, e.kind, ext, e.mode, e.size, format_plan_timestamp(e.mtime),
        format_plan_timestamp(e.atime), uid_str, sanitize_name(e.uname),
        gid_str, sanitize_name(e.gname), rdev_str, e.blake3_hex, e.path);
    write_terminated_record(output, main_line);

    if (!e.link_target.empty()) {
        write_terminated_record(output, "/link/" + e.link_target);
    }
    if (e.nlink > 1) {
        write_terminated_record(output, format("/nlink/{}", e.nlink));
    }
    if (!e.fflags_text.empty()) {
        if (e.fflags_text.find('/') != string::npos ||
            e.fflags_text.find('\n') != string::npos) {
            throw std::invalid_argument("invalid character in fflags_text");
        }
        write_terminated_record(output, "/fflags/" + e.fflags_text);
    }
    if (!e.acl_access_text.empty()) {
        if (e.acl_access_text.find('\n') != string::npos) {
            throw std::invalid_argument("newline in acl_access_text");
        }
        write_terminated_record(output, "/acl:access/" + e.acl_access_text);
    }
    if (!e.acl_default_text.empty()) {
        if (e.acl_default_text.find('\n') != string::npos) {
            throw std::invalid_argument("newline in acl_default_text");
        }
        write_terminated_record(output, "/acl:default/" + e.acl_default_text);
    }
    if (!e.acl_nfs4_text.empty()) {
        if (e.acl_nfs4_text.find('\n') != string::npos) {
            throw std::invalid_argument("newline in acl_nfs4_text");
        }
        write_terminated_record(output, "/acl:nfs4/" + e.acl_nfs4_text);
    }
    if (!e.xattrs.empty()) {
        vector<PlanXattr> sorted = e.xattrs;
        std::ranges::sort(sorted, [](const PlanXattr &a, const PlanXattr &b) {
            return plan_xattr_name_less(a.name, b.name);
        });
        string line = "/xattr/";
        for (size_t i = 0; i < sorted.size(); ++i) {
            if (sorted[i].name.empty() ||
                sorted[i].name.find('\0') != string::npos) {
                throw std::invalid_argument("invalid xattr name");
            }
            if (i > 0) {
                if (sorted[i].name == sorted[i - 1].name) {
                    throw std::invalid_argument("duplicate xattr name");
                }
                line.push_back('/');
            }
            line += encode_hex_bytes(sorted[i].name);
            line.push_back(':');
            line += encode_hex_bytes(sorted[i].value);
        }
        write_terminated_record(output, line);
    }
}

} // namespace neotape
