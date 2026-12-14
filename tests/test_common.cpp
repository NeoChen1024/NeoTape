#include "neotape/bounded_buffer.hpp"
#include "neotape/common.hpp"
#include <array>
#include <catch2/catch_test_macros.hpp>
#include <limits>
#include <stdexcept>
#include <utility>
#include <vector>

TEST_CASE("unsigned numeric arguments reject malformed and out-of-range input",
          "[unit][cli]") {
    using neotape::parse_uint;
    REQUIRE(parse_uint("0", "count") == 0);
    REQUIRE(parse_uint("100", "percent", 0, 100) == 100);
    REQUIRE(parse_uint("18446744073709551615", "count") ==
            std::numeric_limits<uint64_t>::max());
    for (const char *text :
         {"", "-1", "+1", " 1", "1 ", "1x", "18446744073709551616"}) {
        CAPTURE(text);
        REQUIRE_THROWS_AS(parse_uint(text, "count"), std::invalid_argument);
    }
    REQUIRE_THROWS_AS(parse_uint("101", "percent", 0, 100), std::out_of_range);
    REQUIRE_THROWS_AS(parse_uint("0", "count", 1, 10), std::out_of_range);
    REQUIRE_THROWS_AS(parse_uint("4294967296", "threads", 0, UINT32_MAX),
                      std::out_of_range);
}

TEST_CASE("byte sizes check scaled destination limits", "[unit][cli]") {
    using neotape::parse_size;
    REQUIRE(parse_size("4k", "size") == 4096);
    REQUIRE(parse_size("2T", "size") == 2ULL * 1024 * 1024 * 1024 * 1024);
    REQUIRE(parse_size("4K", "size", 4096) == 4096);
    for (const char *text :
         {"0", "K", "-1", "-1K", "1KB", "18446744073709551615K"}) {
        CAPTURE(text);
        REQUIRE_THROWS(parse_size(text, "size"));
    }
    REQUIRE_THROWS(parse_size("4G", "block size", UINT32_MAX));
    REQUIRE_THROWS(parse_size("1K", "size", 1023));
}

TEST_CASE("hex encoding preserves zero and high bytes", "[unit][common]") {
    std::array<uint8_t, 5> bytes{0, 1, 15, 128, 255};
    REQUIRE(neotape::hex_encode(bytes) == "00010f80ff");
    REQUIRE(neotape::hex_encode({}).empty());
    REQUIRE(neotape::hex_decode_lower("00010f80ff", "sample") ==
            std::vector<uint8_t>{0, 1, 15, 128, 255});
    REQUIRE(neotape::hex_decode_lower("", "empty").empty());
    for (const char *bad : {"0", "00010F", "0g", " 00"}) {
        CAPTURE(bad);
        REQUIRE_THROWS_AS(neotape::hex_decode_lower(bad, "sample"),
                          std::invalid_argument);
    }
}

TEST_CASE("UTC ISO-8601 formatting and parsing stay independent of locale",
          "[unit][common]") {
    REQUIRE(neotape::format_utc_iso8601(0) == "1970-01-01T00:00:00Z");
    REQUIRE(neotape::format_utc_iso8601(-1) == "1969-12-31T23:59:59Z");
    REQUIRE(neotape::format_utc_iso8601(951782400) == "2000-02-29T00:00:00Z");
    REQUIRE(neotape::format_utc_iso8601(1796070600) == "2026-11-30T20:30:00Z");

    REQUIRE(neotape::parse_utc_iso8601("2026-11-30T20:30:00Z") == 1796070600);
    REQUIRE(neotape::parse_utc_iso8601("2000-02-29T00:00:00Z") == 951782400);
    // Not the ISO-8601 shape: no value, and no error.
    REQUIRE_FALSE(neotape::parse_utc_iso8601("2026-11-30 20:30:00Z"));
    REQUIRE_FALSE(neotape::parse_utc_iso8601("0"));
    for (const char *bad : {"2025-02-29T00:00:00Z", "2026-13-01T00:00:00Z",
                            "2026-11-30T24:00:00Z"}) {
        CAPTURE(bad);
        REQUIRE_THROWS(neotape::parse_utc_iso8601(bad));
    }
}

TEST_CASE("display escaping keeps UTF-8 text and escapes unsafe bytes",
          "[unit][common]") {
    using neotape::escape_bytes_for_diagnostic;
    // U+4E2D U+6587 (3-byte), U+00E9 (2-byte), U+1F4BE (4-byte).
    REQUIRE(escape_bytes_for_diagnostic(
                "dir/\xe4\xb8\xad\xe6\x96\x87-\xc3\xa9-\xf0\x9f\x92\xbe.txt") ==
            "dir/\xe4\xb8\xad\xe6\x96\x87-\xc3\xa9-\xf0\x9f\x92\xbe.txt");
    REQUIRE(escape_bytes_for_diagnostic("a\\b\n\t\x7f") ==
            "a\\\\b\\x0a\\x09\\x7f");
    // Lone continuation, truncated sequence, and Latin-1 byte.
    REQUIRE(escape_bytes_for_diagnostic("\x82") == "\\x82");
    REQUIRE(escape_bytes_for_diagnostic("\xe4\xb8") == "\\xe4\\xb8");
    REQUIRE(escape_bytes_for_diagnostic("caf\xe9") == "caf\\xe9");
    // Overlong '/', UTF-16 surrogate, beyond U+10FFFF, C1 control U+0085.
    REQUIRE(escape_bytes_for_diagnostic("\xc0\xaf") == "\\xc0\\xaf");
    REQUIRE(escape_bytes_for_diagnostic("\xed\xa0\x80") == "\\xed\\xa0\\x80");
    REQUIRE(escape_bytes_for_diagnostic("\xf4\x90\x80\x80") ==
            "\\xf4\\x90\\x80\\x80");
    REQUIRE(escape_bytes_for_diagnostic("\xc2\x85") == "\\xc2\\x85");
    // U+202E right-to-left override: "evil<RLO>txt.exe" must not render as
    // "evilexe.txt". Likewise U+2066 isolate, U+200B zero-width space,
    // U+FEFF, and tag character U+E0041.
    REQUIRE(escape_bytes_for_diagnostic("evil\xe2\x80\xaetxt.exe") ==
            "evil\\xe2\\x80\\xaetxt.exe");
    REQUIRE(escape_bytes_for_diagnostic("\xe2\x81\xa6") == "\\xe2\\x81\\xa6");
    REQUIRE(escape_bytes_for_diagnostic("a\xe2\x80\x8b"
                                        "b") == "a\\xe2\\x80\\x8b"
                                                "b");
    REQUIRE(escape_bytes_for_diagnostic("\xef\xbb\xbf") == "\\xef\\xbb\\xbf");
    REQUIRE(escape_bytes_for_diagnostic("\xf3\xa0\x81\x81") ==
            "\\xf3\\xa0\\x81\\x81");
    // Neighbouring ordinary punctuation U+2010 and U+2030 stay readable.
    REQUIRE(escape_bytes_for_diagnostic("\xe2\x80\x90\xe2\x80\xb0") ==
            "\xe2\x80\x90\xe2\x80\xb0");
}

TEST_CASE("bounded buffer does not keep the spare allocation of a chunk",
          "[unit][common]") {
    // A producer that reserves a large chunk and fills little of it must not
    // make the buffer hold more memory than about twice its counted bytes.
    neotape::BoundedBuffer buffer(1024);
    std::vector<std::byte> chunk;
    chunk.reserve(1024 * 1024);
    chunk.assign(100, std::byte{0x5a});
    REQUIRE(buffer.push(std::move(chunk)));
    REQUIRE(buffer.size_bytes() == 100);

    auto const held = buffer.pop();
    REQUIRE(held == std::vector<std::byte>(100, std::byte{0x5a}));
    REQUIRE(held.capacity() <= 200);
}
