//! Domain-independent parsing, formatting, hex encoding, and safe diagnostic escaping.

use std::io::{self, Write};
use std::sync::{Mutex, OnceLock};

use thiserror::Error;

struct ConsoleState {
    progress_visible: bool,
}

fn console_lock() -> &'static Mutex<ConsoleState> {
    static LOCK: OnceLock<Mutex<ConsoleState>> = OnceLock::new();
    LOCK.get_or_init(|| {
        Mutex::new(ConsoleState {
            progress_visible: false,
        })
    })
}

/// Write a diagnostic line to stderr, ending any active in-place progress line first.
pub fn write_diagnostic(line: &str) {
    let mut state = console_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut err = io::stderr().lock();
    if state.progress_visible {
        let _ = writeln!(err);
        state.progress_visible = false;
    }
    let _ = writeln!(err, "{line}");
    let _ = err.flush();
}

/// Write an in-place `\r...\x1b[K` progress line to stderr and mark progress visible.
pub fn write_inline_progress_line(line: &str) {
    let mut state = console_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut err = io::stderr().lock();
    let _ = write!(err, "\r{line}\x1b[K");
    let _ = err.flush();
    state.progress_visible = true;
}

/// Write a newline-terminated progress line to stderr, finishing any prior inline line first.
pub fn write_newline_progress_line(line: &str) {
    let mut state = console_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut err = io::stderr().lock();
    if state.progress_visible {
        let _ = writeln!(err);
        state.progress_visible = false;
    }
    let _ = writeln!(err, "{line}");
    let _ = err.flush();
}

/// Clear any active trailing in-place progress line on stderr.
pub fn finish_progress_line() {
    let mut state = console_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.progress_visible {
        let mut err = io::stderr().lock();
        let _ = writeln!(err);
        let _ = err.flush();
        state.progress_visible = false;
    }
}

/// Sentinel timestamp value denoting an unspecified `created_utc` (`-2^63`).
pub const CREATED_UTC_UNSPECIFIED: i64 = i64::MIN;

/// Errors returned by common parsing and formatting helpers.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum CommonError {
    #[error("{name} is empty")]
    Empty { name: String },
    #[error("invalid {name}: {value}")]
    InvalidValue { name: String, value: String },
    #[error("{name} must be from {min} to {max}")]
    OutOfRange { name: String, min: u64, max: u64 },
    #[error("odd hex length for {name}")]
    OddHexLength { name: String },
    #[error("expected {expected} bytes for {name}, got {actual}")]
    WrongHexLength {
        name: String,
        expected: usize,
        actual: usize,
    },
    #[error("invalid lowercase hex in {name}")]
    InvalidHex { name: String },
    #[error("invalid UTC ISO-8601 timestamp: {0}")]
    InvalidTimestamp(String),
}

/// Encode bytes as lowercase ASCII hexadecimal.
#[must_use]
pub fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(DIGITS[usize::from(b >> 4)]));
        out.push(char::from(DIGITS[usize::from(b & 0x0f)]));
    }
    out
}

/// Check whether `text` consists of exactly `len` lowercase hex digits (`0-9a-f`).
#[must_use]
pub fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn decode_lower_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(10 + (b - b'a')),
        _ => None,
    }
}

/// Decode a lowercase hexadecimal string into raw bytes.
pub fn hex_decode_lower(text: &str, name: &str) -> Result<Vec<u8>, CommonError> {
    let raw = text.as_bytes();
    if !raw.len().is_multiple_of(2) {
        return Err(CommonError::OddHexLength {
            name: name.to_owned(),
        });
    }
    let mut out = Vec::with_capacity(raw.len() / 2);
    let (chunks, _) = raw.as_chunks::<2>();
    for pair in chunks {
        let hi = decode_lower_nibble(pair[0]).ok_or_else(|| CommonError::InvalidHex {
            name: name.to_owned(),
        })?;
        let lo = decode_lower_nibble(pair[1]).ok_or_else(|| CommonError::InvalidHex {
            name: name.to_owned(),
        })?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

/// Decode an exact-length lowercase hexadecimal string into a fixed array.
pub fn hex_decode_fixed<const N: usize>(text: &str, name: &str) -> Result<[u8; N], CommonError> {
    let bytes = hex_decode_lower(text, name)?;
    let actual = bytes.len();
    bytes
        .try_into()
        .map_err(|_| CommonError::WrongHexLength {
            name: name.to_owned(),
            expected: N,
            actual,
        })
}

/// Parse an unsigned canonical decimal integer with no sign or whitespace.
pub fn parse_u64_range(text: &str, name: &str, min: u64, max: u64) -> Result<u64, CommonError> {
    if text.is_empty() {
        return Err(CommonError::Empty {
            name: name.to_owned(),
        });
    }
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(CommonError::InvalidValue {
            name: name.to_owned(),
            value: text.to_owned(),
        });
    }
    let value: u64 = text.parse().map_err(|_| CommonError::InvalidValue {
        name: name.to_owned(),
        value: text.to_owned(),
    })?;
    if value < min || value > max {
        return Err(CommonError::OutOfRange {
            name: name.to_owned(),
            min,
            max,
        });
    }
    Ok(value)
}

/// Parse a positive byte-size argument accepting optional case-insensitive `K`/`M`/`G`/`T`
/// binary suffixes (1024-based).
pub fn parse_byte_size(text: &str, name: &str, min: u64, max: u64) -> Result<u64, CommonError> {
    if text.is_empty() {
        return Err(CommonError::Empty {
            name: name.to_owned(),
        });
    }
    let bytes = text.as_bytes();
    let (num_part, multiplier): (&str, u64) = match bytes[bytes.len() - 1] {
        b'k' | b'K' => (&text[..text.len() - 1], 1024),
        b'm' | b'M' => (&text[..text.len() - 1], 1024 * 1024),
        b'g' | b'G' => (&text[..text.len() - 1], 1024 * 1024 * 1024),
        b't' | b'T' => (&text[..text.len() - 1], 1024 * 1024 * 1024 * 1024),
        _ => (text, 1),
    };
    if num_part.is_empty() || !num_part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(CommonError::InvalidValue {
            name: name.to_owned(),
            value: text.to_owned(),
        });
    }
    let base: u64 = num_part.parse().map_err(|_| CommonError::InvalidValue {
        name: name.to_owned(),
        value: text.to_owned(),
    })?;
    let total = base
        .checked_mul(multiplier)
        .ok_or_else(|| CommonError::OutOfRange {
            name: name.to_owned(),
            min,
            max,
        })?;
    if total < min || total > max {
        return Err(CommonError::OutOfRange {
            name: name.to_owned(),
            min,
            max,
        });
    }
    Ok(total)
}

/// Format a Unix UTC timestamp as locale-independent ISO-8601 `YYYY-MM-DDTHH:MM:SSZ`,
/// or `"unspecified"` for [`CREATED_UTC_UNSPECIFIED`].
#[must_use]
pub fn format_utc_iso8601(epoch_sec: i64) -> String {
    if epoch_sec == CREATED_UTC_UNSPECIFIED {
        return String::from("unspecified");
    }
    let days = epoch_sec.div_euclid(86_400);
    let secs_of_day = u32::try_from(epoch_sec.rem_euclid(86_400)).expect("0..86400 fits in u32");
    if let Ok(day_span) = jiff::Span::new().try_days(days)
        && let Ok(date) = jiff::civil::Date::constant(1970, 1, 1).checked_add(day_span)
    {
        let hour = secs_of_day / 3600;
        let minute = (secs_of_day % 3600) / 60;
        let second = secs_of_day % 60;
        let year = date.year();
        let month = date.month();
        let day = date.day();
        return if year < 0 {
            format!(
                "-{:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z",
                year.unsigned_abs()
            )
        } else {
            format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
        };
    }
    epoch_sec.to_string()
}

/// Parse a whole-second UTC `YYYY-MM-DDTHH:MM:SSZ` (or `-YYYY-MM-DDTHH:MM:SSZ`) timestamp
/// into Unix epoch seconds.
pub fn parse_utc_iso8601(text: &str) -> Result<i64, CommonError> {
    let err = || CommonError::InvalidTimestamp(text.to_owned());
    let (neg, rest) = match text.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, text),
    };
    let b = rest.as_bytes();
    // Exact grammar: YYYY-MM-DDTHH:MM:SSZ (20 ASCII bytes after optional '-').
    if b.len() != 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
        || b[19] != b'Z'
        || !b[..4].iter().all(u8::is_ascii_digit)
        || !b[5..7].iter().all(u8::is_ascii_digit)
        || !b[8..10].iter().all(u8::is_ascii_digit)
        || !b[11..13].iter().all(u8::is_ascii_digit)
        || !b[14..16].iter().all(u8::is_ascii_digit)
        || !b[17..19].iter().all(u8::is_ascii_digit)
    {
        return Err(err());
    }
    let year_abs: i16 = rest[0..4].parse().map_err(|_| err())?;
    let year = if neg { -year_abs } else { year_abs };
    let month: i8 = rest[5..7].parse().map_err(|_| err())?;
    let day: i8 = rest[8..10].parse().map_err(|_| err())?;
    let hour: i8 = rest[11..13].parse().map_err(|_| err())?;
    let minute: i8 = rest[14..16].parse().map_err(|_| err())?;
    let second: i8 = rest[17..19].parse().map_err(|_| err())?;
    let date = jiff::civil::Date::new(year, month, day).map_err(|_| err())?;
    let _time = jiff::civil::Time::new(hour, minute, second, 0).map_err(|_| err())?;
    let days = i64::from(
        date.since(jiff::civil::Date::constant(1970, 1, 1))
            .map_err(|_| err())?
            .get_days(),
    );
    let sec = days
        .checked_mul(86_400)
        .and_then(|d| {
            d.checked_add(
                i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second),
            )
        })
        .ok_or_else(err)?;
    if sec == CREATED_UTC_UNSPECIFIED {
        return Err(err());
    }
    Ok(sec)
}

/// Parse a CLI `--created-utc` value: `"none"`, signed integer epoch seconds, or
/// UTC ISO-8601 `YYYY-MM-DDTHH:MM:SSZ`.
pub fn parse_created_utc_arg(text: &str) -> Result<i64, CommonError> {
    if text == "none" {
        return Ok(CREATED_UTC_UNSPECIFIED);
    }
    if text.contains('T') {
        return parse_utc_iso8601(text);
    }
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(CommonError::InvalidTimestamp(text.to_owned()));
    }
    let sec: i64 = text
        .parse()
        .map_err(|_| CommonError::InvalidTimestamp(text.to_owned()))?;
    if sec == CREATED_UTC_UNSPECIFIED {
        return Err(CommonError::InvalidTimestamp(text.to_owned()));
    }
    Ok(sec)
}

fn reorders_or_hides_text(cp: u32) -> bool {
    matches!(
        cp,
        0x00ad
            | 0x061c
            | 0x180e
            | 0x200b..=0x200f
            | 0x2028..=0x202e
            | 0x2060..=0x206f
            | 0xfeff
            | 0xfff9..=0xfffb
            | 0xe0000..=0xe007f
    )
}

fn displayable_utf8_len(bytes: &[u8]) -> usize {
    let lead = bytes[0];
    let len = match lead {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return 0,
    };
    if bytes.len() < len {
        return 0;
    }
    let mut cp = u32::from(lead & (0xff_u8 >> (len + 1)));
    for &b in &bytes[1..len] {
        if (b & 0xc0) != 0x80 {
            return 0;
        }
        cp = (cp << 6) | u32::from(b & 0x3f);
    }
    let second = bytes[1];
    if ((lead == 0xc2 || lead == 0xe0) && second < 0xa0)
        || (lead == 0xed && second > 0x9f)
        || (lead == 0xf0 && second < 0x90)
        || (lead == 0xf4 && second > 0x8f)
    {
        return 0;
    }
    if reorders_or_hides_text(cp) { 0 } else { len }
}

/// Escape control bytes, invalid UTF-8 bytes, and bidirectional/invisible Unicode
/// controls so terminal output cannot spoof pathnames.
#[must_use]
pub fn escape_bytes_for_diagnostic(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            out.push_str("\\\\");
            i += 1;
        } else if (0x20..=0x7e).contains(&b) {
            out.push(char::from(b));
            i += 1;
        } else {
            let len = displayable_utf8_len(&bytes[i..]);
            if len > 0 {
                let s = std::str::from_utf8(&bytes[i..i + len])
                    .expect("validated displayable UTF-8 sequence");
                out.push_str(s);
                i += len;
            } else {
                out.push_str("\\x");
                out.push(char::from(HEX[usize::from(b >> 4)]));
                out.push(char::from(HEX[usize::from(b & 0x0f)]));
                i += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trip_and_rejects_uppercase() {
        let data = [0x00, 0x0a, 0xde, 0xad, 0xbe, 0xef];
        let hex = hex_encode(&data);
        assert_eq!(hex, "000adeadbeef");
        assert!(is_lower_hex(&hex, 12));
        assert!(!is_lower_hex("000ADEADBEEF", 12));
        assert_eq!(hex_decode_fixed::<6>(&hex, "id").unwrap(), data);
        assert!(hex_decode_lower("000A", "id").is_err());
        assert!(hex_decode_lower("abc", "id").is_err());
    }

    #[test]
    fn parse_byte_size_suffixes_and_bounds() {
        assert_eq!(parse_byte_size("4096", "bs", 1, 10_000).unwrap(), 4096);
        assert_eq!(parse_byte_size("4K", "bs", 1, 10_000).unwrap(), 4096);
        assert_eq!(parse_byte_size("2m", "bs", 1, 4 * 1024 * 1024).unwrap(), 2 * 1024 * 1024);
        assert_eq!(parse_byte_size("1G", "bs", 1, u64::MAX).unwrap(), 1 << 30);
        assert_eq!(parse_byte_size("1T", "bs", 1, u64::MAX).unwrap(), 1 << 40);
        assert!(parse_byte_size("0", "bs", 1, 100).is_err());
        assert!(parse_byte_size("-4K", "bs", 1, 10_000).is_err());
    }

    #[test]
    fn utc_iso8601_formatting_and_parsing() {
        assert_eq!(format_utc_iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc_iso8601(CREATED_UTC_UNSPECIFIED), "unspecified");
        assert_eq!(format_utc_iso8601(1_718_400_000), "2024-06-14T21:20:00Z");
        assert_eq!(parse_utc_iso8601("2024-06-14T21:20:00Z").unwrap(), 1_718_400_000);
        assert_eq!(parse_utc_iso8601("1969-12-31T23:59:59Z").unwrap(), -1);
        assert_eq!(format_utc_iso8601(-1), "1969-12-31T23:59:59Z");
        assert_eq!(parse_created_utc_arg("none").unwrap(), CREATED_UTC_UNSPECIFIED);
        assert_eq!(parse_created_utc_arg("0").unwrap(), 0);
        assert!(parse_created_utc_arg("-9223372036854775808").is_err());
        assert!(parse_utc_iso8601("2023-02-29T00:00:00Z").is_err());
        assert!(parse_utc_iso8601("2024-02-29T00:00:00Z").is_ok());
        assert_eq!(parse_utc_iso8601("9999-12-31T23:59:59Z").unwrap(), 253_402_300_799);
        assert_eq!(format_utc_iso8601(253_402_300_799), "9999-12-31T23:59:59Z");
        assert_eq!(parse_utc_iso8601("0000-01-01T00:00:00Z").unwrap(), -62_167_219_200);
        assert_eq!(format_utc_iso8601(-62_167_219_200), "0000-01-01T00:00:00Z");
        assert!(parse_utc_iso8601("2024-06-14T21:20Z").is_err());
        assert!(parse_utc_iso8601("2024-06-14T21:20:00.5Z").is_err());
        assert!(parse_utc_iso8601("2024-06-14T21:20:00+08:00").is_err());
        assert!(parse_utc_iso8601("2024-06-14T23:59:60Z").is_err());
        assert!(parse_utc_iso8601("20240614T21:20:00Z").is_err());
        assert!(parse_utc_iso8601("+002024-06-14T21:20:00Z").is_err());
        // Regression: extreme years must return Err rather than panicking on i64 overflow.
        assert!(parse_utc_iso8601("9223372036854775807-01-01T00:00:00Z").is_err());
        assert!(parse_utc_iso8601("-9223372036854775808-01-01T00:00:00Z").is_err());
        assert!(parse_utc_iso8601("292277026596-12-04T15:30:08Z").is_err());
        // Out-of-range raw i64 epochs fall back to decimal rather than panicking.
        assert_eq!(format_utc_iso8601(i64::MAX), i64::MAX.to_string());
    }

    #[test]
    fn escape_diagnostic_hides_controls_bidi_and_invalid_utf8() {
        assert_eq!(escape_bytes_for_diagnostic(b"a\\b\n"), "a\\\\b\\x0a");
        assert_eq!(escape_bytes_for_diagnostic("檔案.txt".as_bytes()), "檔案.txt");
        assert_eq!(escape_bytes_for_diagnostic(b"\x82\xa0"), "\\x82\\xa0");
        // U+202E RIGHT-TO-LEFT OVERRIDE (E2 80 AE)
        assert_eq!(
            escape_bytes_for_diagnostic("a\u{202e}b".as_bytes()),
            "a\\xe2\\x80\\xaeb"
        );
    }
}
