#include "neotape/common.hpp"
#include <charconv>

#include <algorithm>
#include <cctype>
#include <cerrno>
#include <chrono>
#include <climits>
#include <clocale>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <format>
#include <iterator>
#include <limits>
#include <mutex>
#include <stdexcept>
#include <sys/stat.h>
#include <system_error>
#include <utility>

namespace neotape {

bool g_debug = false;

namespace {

std::mutex diagnostic_mutex;
bool progress_active = false;

} // namespace

using std::format;
using std::size;
using std::string;
using std::string_view;

void write_diagnostic(string_view message) {
    std::scoped_lock const lock(diagnostic_mutex);
    if (progress_active) {
        std::cerr << '\n';
        progress_active = false;
    }
    std::cerr << message;
    if (!message.empty() && message.back() != '\n') {
        std::cerr << '\n';
    }
}

std::string_view program_name = "neotape";

void fail(string_view message) {
    write_diagnostic(std::format("{}: {}", program_name, message));
    std::exit(1);
}

void usage_error(string_view message) {
    write_diagnostic(std::format("{}: {}", program_name, message));
    std::exit(2);
}

void write_progress(string_view message) {
    std::scoped_lock const lock(diagnostic_mutex);
    std::cerr << '\r' << message;
    progress_active = true;
}

void finish_progress() {
    std::scoped_lock const lock(diagnostic_mutex);
    if (progress_active) {
        std::cerr << '\n';
        progress_active = false;
    }
}

// Code points that change how neighbouring text is laid out or that occupy no
// visible space, so a path could be made to look like a different one:
// bidirectional controls, zero-width and invisible format characters,
// line/paragraph separators, and tag characters.
bool reorders_or_hides_text(char32_t code_point) {
    constexpr std::pair<char32_t, char32_t> ranges[] = {
        {0x00ad, 0x00ad},   // soft hyphen
        {0x061c, 0x061c},   // Arabic letter mark
        {0x180e, 0x180e},   // Mongolian vowel separator
        {0x200b, 0x200f},   // zero-width space/joiners, LRM, RLM
        {0x2028, 0x202e},   // line/paragraph separators, bidi embeddings
        {0x2060, 0x206f},   // word joiner, invisible operators, bidi isolates
        {0xfeff, 0xfeff},   // zero-width no-break space / BOM
        {0xfff9, 0xfffb},   // interlinear annotation controls
        {0xe0000, 0xe007f}, // tag characters
    };
    return std::ranges::any_of(ranges, [&](const auto &range) {
        return code_point >= range.first && code_point <= range.second;
    });
}

// Length of the well-formed UTF-8 sequence at the start of `bytes` that
// encodes a displayable code point, or 0. Overlong forms, surrogates, C1
// controls, and code points that reorder or hide text are not displayable.
std::size_t displayable_utf8_length(string_view bytes) {
    auto const byte = [&](std::size_t i) {
        return static_cast<unsigned char>(bytes[i]);
    };
    unsigned char const lead = byte(0);
    std::size_t const length = lead >= 0xc2 && lead <= 0xdf   ? 2
                               : lead >= 0xe0 && lead <= 0xef ? 3
                               : lead >= 0xf0 && lead <= 0xf4 ? 4
                                                              : 0;
    if (length == 0 || bytes.size() < length)
        return 0;
    char32_t code_point = lead & (0xffU >> (length + 1));
    for (std::size_t i = 1; i < length; ++i) {
        if ((byte(i) & 0xc0) != 0x80)
            return 0;
        code_point = code_point << 6 | (byte(i) & 0x3fU);
    }
    unsigned char const second = byte(1);
    if ((lead == 0xc2 && second < 0xa0) || (lead == 0xe0 && second < 0xa0) ||
        (lead == 0xed && second > 0x9f) || (lead == 0xf0 && second < 0x90) ||
        (lead == 0xf4 && second > 0x8f))
        return 0;
    return reorders_or_hides_text(code_point) ? 0 : length;
}

string escape_bytes_for_diagnostic(string_view bytes) {
    string escaped;
    escaped.reserve(bytes.size());
    constexpr char hex[] = "0123456789abcdef";
    for (std::size_t i = 0; i < bytes.size();) {
        auto const byte = static_cast<unsigned char>(bytes[i]);
        if (byte == '\\') {
            escaped += "\\\\";
            ++i;
        } else if (byte >= 0x20 && byte <= 0x7e) {
            escaped.push_back(static_cast<char>(byte));
            ++i;
        } else if (std::size_t const length =
                       displayable_utf8_length(bytes.substr(i))) {
            escaped.append(bytes.substr(i, length));
            i += length;
        } else {
            escaped += "\\x";
            escaped.push_back(hex[byte >> 4]);
            escaped.push_back(hex[byte & 0x0f]);
            ++i;
        }
    }
    return escaped;
}

bool locale_name_is_utf8(const char *name) {
    if (name == nullptr) {
        return false;
    }
    string locale_name(name);
    std::ranges::transform(
        locale_name, locale_name.begin(),
        [](unsigned char c) { return static_cast<char>(std::tolower(c)); });
    return locale_name.find("utf-8") != string::npos ||
           locale_name.find("utf8") != string::npos;
}

string hex_encode(std::span<const uint8_t> bytes) {
    constexpr char digits[] = "0123456789abcdef";
    string result;
    result.reserve(bytes.size() * 2);
    for (uint8_t byte : bytes) {
        result.push_back(digits[byte >> 4]);
        result.push_back(digits[byte & 15]);
    }
    return result;
}

namespace {

int decode_lower_hex_nibble(char c) {
    if (c >= '0' && c <= '9') {
        return c - '0';
    }
    if (c >= 'a' && c <= 'f') {
        return 10 + (c - 'a');
    }
    return -1;
}

// Howard Hinnant's civil-from-days / days-from-civil algorithms over the
// proleptic Gregorian calendar, keeping timestamp formatting and parsing
// independent of C locales, TZ, and 32-bit tm_year limits.
struct CivilDate {
    int64_t year = 0;
    unsigned month = 0;
    unsigned day = 0;
};

CivilDate civil_from_days(int64_t z) {
    z += 719468;
    int64_t const era = (z >= 0 ? z : z - 146096) / 146097;
    auto const doe = static_cast<uint64_t>(z - era * 146097);
    auto const yoe =
        (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    int64_t const y = static_cast<int64_t>(yoe) + era * 400;
    auto const doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    auto const mp = (5 * doy + 2) / 153;
    auto const d = static_cast<unsigned>(doy - (153 * mp + 2) / 5 + 1);
    auto const m = static_cast<unsigned>(mp < 10 ? mp + 3 : mp - 9);
    return {y + (m <= 2 ? 1 : 0), m, d};
}

bool is_leap_year(int64_t y) {
    return y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
}

unsigned days_in_month(int64_t y, unsigned m) {
    constexpr unsigned table[] = {0,  31, 28, 31, 30, 31, 30,
                                  31, 31, 30, 31, 30, 31};
    return m == 2 && is_leap_year(y) ? 29 : table[m];
}

int64_t days_from_civil(int64_t y, unsigned m, unsigned d) {
    y -= m <= 2 ? 1 : 0;
    int64_t const era = (y >= 0 ? y : y - 399) / 400;
    auto const yoe = static_cast<unsigned>(y - era * 400);
    unsigned const mp = m > 2 ? m - 3 : m + 9;
    unsigned const doy = (153 * mp + 2) / 5 + d - 1;
    unsigned const doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    return era * 146097 + static_cast<int64_t>(doe) - 719468;
}

bool parse_fixed_digits(string_view text, std::size_t pos, std::size_t count,
                        unsigned &out) {
    if (pos + count > text.size()) {
        return false;
    }
    unsigned value = 0;
    for (std::size_t i = 0; i < count; ++i) {
        char const c = text[pos + i];
        if (c < '0' || c > '9') {
            return false;
        }
        value = value * 10U + static_cast<unsigned>(c - '0');
    }
    out = value;
    return true;
}

} // namespace

std::vector<uint8_t> hex_decode_lower(string_view text, string_view name) {
    if (text.size() % 2 != 0) {
        throw std::invalid_argument(format("odd hex length for {}", name));
    }
    std::vector<uint8_t> out;
    out.reserve(text.size() / 2);
    for (std::size_t i = 0; i < text.size(); i += 2) {
        int const hi = decode_lower_hex_nibble(text[i]);
        int const lo = decode_lower_hex_nibble(text[i + 1]);
        if (hi < 0 || lo < 0) {
            throw std::invalid_argument(format("invalid lowercase hex in {}", name));
        }
        out.push_back(static_cast<uint8_t>((hi << 4) | lo));
    }
    return out;
}

uint64_t parse_uint(string_view text, string_view name, uint64_t minimum,
                    uint64_t maximum) {
    uint64_t value = 0;
    if (text.empty()) {
        throw std::invalid_argument(format("{} is empty", name));
    }
    auto [end, error] =
        std::from_chars(text.data(), text.data() + text.size(), value);
    if (error != std::errc{} || end != text.data() + text.size()) {
        throw std::invalid_argument(format("invalid {}: {}", name, text));
    }
    if (value < minimum || value > maximum) {
        throw std::out_of_range(
            format("{} must be from {} to {}", name, minimum, maximum));
    }
    return value;
}

int64_t parse_int64(string_view text, string_view name, int64_t minimum,
                    int64_t maximum) {
    int64_t value = 0;
    if (text.empty()) {
        throw std::invalid_argument(format("{} is empty", name));
    }
    auto [end, error] =
        std::from_chars(text.data(), text.data() + text.size(), value);
    if (error != std::errc{} || end != text.data() + text.size()) {
        throw std::invalid_argument(format("invalid {}: {}", name, text));
    }
    if (value < minimum || value > maximum) {
        throw std::out_of_range(
            format("{} must be from {} to {}", name, minimum, maximum));
    }
    return value;
}

uint64_t parse_size(string_view text, string_view name, uint64_t maximum) {
    if (text.empty()) {
        throw std::invalid_argument(format("{} is empty", name));
    }

    uint64_t multiplier = 1;
    char const suffix = text.back();
    if (suffix == 'k' || suffix == 'K' || suffix == 'm' || suffix == 'M' ||
        suffix == 'g' || suffix == 'G' || suffix == 't' || suffix == 'T') {
        text.remove_suffix(1);
        switch (suffix) {
        case 'k':
        case 'K':
            multiplier = 1024ULL;
            break;
        case 'm':
        case 'M':
            multiplier = 1024ULL * 1024;
            break;
        case 'g':
        case 'G':
            multiplier = 1024ULL * 1024 * 1024;
            break;
        case 't':
        case 'T':
            multiplier = 1024ULL * 1024 * 1024 * 1024;
            break;
        }
    }

    return parse_uint(text, name, 1, maximum / multiplier) * multiplier;
}

string humanize_number(std::size_t number) {
    constexpr const char *suffixes[] = {"", "K", "M", "G", "T", "P", "E"};

    auto value = static_cast<double>(number);
    std::size_t suffix_index = 0;
    while (value >= 1024.0 && suffix_index + 1 < size(suffixes)) {
        value /= 1024.0;
        ++suffix_index;
    }

    if (suffix_index == 0) {
        return format("{}", number);
    }
    if (value < 10.0) {
        return format("{:.1f}{}", value, suffixes[suffix_index]);
    }
    return format("{:.0f}{}", std::round(value), suffixes[suffix_index]);
}

int64_t current_utc_seconds() {
    return std::chrono::duration_cast<std::chrono::seconds>(
               std::chrono::system_clock::now().time_since_epoch())
        .count();
}

string format_utc_iso8601(int64_t epoch_seconds) {
    constexpr int64_t seconds_per_day = 86400;
    int64_t days = epoch_seconds / seconds_per_day;
    int64_t rem = epoch_seconds % seconds_per_day;
    if (rem < 0) {
        rem += seconds_per_day;
        --days;
    }
    CivilDate const date = civil_from_days(days);
    auto const hour = static_cast<unsigned>(rem / 3600);
    auto const minute = static_cast<unsigned>((rem % 3600) / 60);
    auto const second = static_cast<unsigned>(rem % 60);
    if (date.year >= 0 && date.year <= 9999) {
        return format("{:04d}-{:02d}-{:02d}T{:02d}:{:02d}:{:02d}Z", date.year,
                      date.month, date.day, hour, minute, second);
    }
    return format("{:+05d}-{:02d}-{:02d}T{:02d}:{:02d}:{:02d}Z", date.year,
                  date.month, date.day, hour, minute, second);
}

string format_created_utc(int64_t created_utc) {
    if (created_utc == std::numeric_limits<int64_t>::min()) {
        return "unspecified";
    }
    return format_utc_iso8601(created_utc);
}

int64_t parse_created_utc_arg(string_view text) {
    if (text == "none") {
        return std::numeric_limits<int64_t>::min();
    }
    if (text.size() == 20 && text[4] == '-' && text[7] == '-' &&
        text[10] == 'T' && text[13] == ':' && text[16] == ':' &&
        text[19] == 'Z') {
        unsigned year = 0, month = 0, day = 0, hour = 0, minute = 0, second = 0;
        if (!parse_fixed_digits(text, 0, 4, year) ||
            !parse_fixed_digits(text, 5, 2, month) ||
            !parse_fixed_digits(text, 8, 2, day) ||
            !parse_fixed_digits(text, 11, 2, hour) ||
            !parse_fixed_digits(text, 14, 2, minute) ||
            !parse_fixed_digits(text, 17, 2, second) || month < 1 ||
            month > 12 || day < 1 ||
            day > days_in_month(static_cast<int64_t>(year), month) ||
            hour > 23 || minute > 59 || second > 59) {
            throw std::invalid_argument(
                format("invalid UTC ISO-8601 timestamp: {}", text));
        }
        int64_t const days = days_from_civil(static_cast<int64_t>(year), month, day);
        return days * 86400 + static_cast<int64_t>(hour) * 3600 +
               static_cast<int64_t>(minute) * 60 +
               static_cast<int64_t>(second);
    }
    return parse_int64(text, "created-utc",
                       std::numeric_limits<int64_t>::min() + 1,
                       std::numeric_limits<int64_t>::max());
}

void ensure_utf8_ctype_locale() {
    const char *locale_name = std::setlocale(LC_CTYPE, "");
    if (locale_name_is_utf8(locale_name)) {
        return;
    }
    for (const char *fallback : {"C.UTF-8", "en_US.UTF-8"}) {
        locale_name = std::setlocale(LC_CTYPE, fallback);
        if (locale_name_is_utf8(locale_name)) {
            return;
        }
    }
}

namespace fs = std::filesystem;

SourceSpec make_source_spec(const string &arg) {
    SourceSpec spec;

    string_view trimmed = arg;
    while (trimmed.size() > 1 && trimmed.back() == '/') {
        trimmed.remove_suffix(1);
    }
    string const cleaned(trimmed);
    spec.archive_prefix = cleaned;
    if (!spec.archive_prefix.empty() && spec.archive_prefix[0] == '/') {
        spec.archive_prefix.erase(0, 1);
    }

    spec.open_path = fs::absolute(cleaned).lexically_normal();

    struct stat st{};
    if (lstat(spec.open_path.c_str(), &st) != 0) {
        throw std::system_error(errno, std::generic_category(),
                                format("lstat {}", spec.open_path.string()));
    }

    return spec;
}

string archive_path_for_source(const SourceSpec &spec,
                               const string &source_path) {
    fs::path const absolute =
        fs::absolute(fs::path(source_path)).lexically_normal();
    fs::path const relative = absolute.lexically_relative(spec.open_path);
    if (relative.empty() || relative == ".") {
        return spec.archive_prefix;
    }
    return (fs::path(spec.archive_prefix) / relative).generic_string();
}

StdioFile::~StdioFile() {
    if (file_ != nullptr && owned_) {
        std::fclose(file_);
    }
}

StdioFile StdioFile::open(const string &path, const char *mode) {
    FILE *file = std::fopen(path.c_str(), mode);
    if (file == nullptr) {
        throw std::runtime_error(format("open {}: {}",
                                        escape_bytes_for_diagnostic(path),
                                        std::strerror(errno)));
    }
    return StdioFile(file, true);
}

void StdioFile::close(string_view name) {
    if (file_ == nullptr) {
        return;
    }
    FILE *const file = std::exchange(file_, nullptr);
    int const result = owned_ ? std::fclose(file) : std::fflush(file);
    if (result != 0) {
        throw std::runtime_error(format("{} {}: {}", owned_ ? "close" : "flush",
                                        name, std::strerror(errno)));
    }
}

} // namespace neotape
