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

// Howard Hinnant's civil-from-days / days-from-civil algorithms over the
// proleptic Gregorian calendar, independent of host TZ or locale.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = i128::from(z) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = u64::try_from(z - era * 146_097).expect("day-of-era is in 0..146097");
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = i128::from(yoe) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = u32::try_from(doy - (153 * mp + 2) / 5 + 1).expect("day is in 1..=31");
    let m = u32::try_from(if mp < 10 { mp + 3 } else { mp - 9 }).expect("month is in 1..=12");
    let year = i64::try_from(y + i128::from(m <= 2)).expect("year fits in i64");
    (year, m, d)
}

fn is_leap_year(y: i64) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}

fn days_in_month(y: i64, m: u32) -> u32 {
    const TABLE: [u32; 13] = [0, 31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if m == 2 && is_leap_year(y) {
        29
    } else {
        TABLE[m as usize]
    }
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i128 {
    let y = i128::from(y) - i128::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = u64::try_from(y - era * 400).expect("year-of-era is in 0..400");
    let mp = u64::from(if m > 2 { m - 3 } else { m + 9 });
    let doy = (153 * mp + 2) / 5 + u64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + i128::from(doe) - 719_468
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
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    if year < 0 {
        let abs_year = year.unsigned_abs();
        format!("-{abs_year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
    } else {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
    }
}

fn parse_fixed_u32(text: &str) -> Option<u32> {
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// Parse a `YYYY-MM-DDTHH:MM:SSZ` UTC timestamp into Unix epoch seconds.
pub fn parse_utc_iso8601(text: &str) -> Result<i64, CommonError> {
    let err = || CommonError::InvalidTimestamp(text.to_owned());
    let (neg, rest) = match text.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, text),
    };
    let rest = rest.strip_suffix('Z').ok_or_else(err)?;
    let (date_part, time_part) = rest.split_once('T').ok_or_else(err)?;
    let mut date_parts = date_part.split('-');
    let year_str = date_parts.next().ok_or_else(err)?;
    let month_str = date_parts.next().ok_or_else(err)?;
    let day_str = date_parts.next().ok_or_else(err)?;
    if date_parts.next().is_some()
        || year_str.len() < 4
        || month_str.len() != 2
        || day_str.len() != 2
    {
        return Err(err());
    }
    if !year_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(err());
    }
    let year_abs: i64 = year_str.parse().map_err(|_| err())?;
    let year = if neg {
        year_abs.checked_neg().ok_or_else(err)?
    } else {
        year_abs
    };
    let month = parse_fixed_u32(month_str).ok_or_else(err)?;
    let day = parse_fixed_u32(day_str).ok_or_else(err)?;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return Err(err());
    }

    let mut time_parts = time_part.split(':');
    let hour_str = time_parts.next().ok_or_else(err)?;
    let min_str = time_parts.next().ok_or_else(err)?;
    let sec_str = time_parts.next().ok_or_else(err)?;
    if time_parts.next().is_some()
        || hour_str.len() != 2
        || min_str.len() != 2
        || sec_str.len() != 2
    {
        return Err(err());
    }
    let hour = parse_fixed_u32(hour_str).ok_or_else(err)?;
    let minute = parse_fixed_u32(min_str).ok_or_else(err)?;
    let second = parse_fixed_u32(sec_str).ok_or_else(err)?;
    if hour > 23 || minute > 59 || second > 59 {
        return Err(err());
    }

    let days = days_from_civil(year, month, day);
    let total = days
        .checked_mul(86_400)
        .and_then(|s| s.checked_add(i128::from(hour) * 3600 + i128::from(minute) * 60 + i128::from(second)))
        .ok_or_else(err)?;
    let sec = i64::try_from(total).map_err(|_| err())?;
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

/// Encode a UTF-8 string as an RFC 8259 JSON string literal including surrounding quotes.
#[must_use]
pub fn json_quote_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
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
        // Regression: extreme years must return Err rather than panicking on i64 overflow.
        assert!(parse_utc_iso8601("9223372036854775807-01-01T00:00:00Z").is_err());
        assert!(parse_utc_iso8601("-9223372036854775808-01-01T00:00:00Z").is_err());
        assert!(parse_utc_iso8601("292277026596-12-04T15:30:08Z").is_err());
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

    #[test]
    fn json_quote_escapes_controls_quotes_and_backslashes() {
        assert_eq!(json_quote_str("hello"), "\"hello\"");
        assert_eq!(
            json_quote_str("a\"b\\c\n\t\x01"),
            "\"a\\\"b\\\\c\\n\\t\\u0001\""
        );
    }
}
