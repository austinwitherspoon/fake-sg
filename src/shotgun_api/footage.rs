//! Convert Shotgun `footage` values between their stored frame counts and API values.
//!
//! Shotgun stores a footage field as a 32-bit frame count and returns it formatted
//! using the site's `format_footage_fields` (`10-05` by default) and `frames_per_foot`
//! (16 by default) preferences. Writes accept several formats and fall back to Ruby's
//! `String#to_i`, so odd input becomes a frame count instead of a fault. Filters compare
//! frame counts after converting each value with `to_i`.

use serde_json::{Value, json};

/// Frames in one foot of 35mm film, Shotgun's default `frames_per_foot` preference.
pub(crate) const FRAMES_PER_FOOT: i64 = 16;

/// The result of reading a footage value: nothing, or a frame count that may not fit in `i64`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Frames {
    /// The value is blank, so the field is cleared.
    Blank,
    /// A frame count that fits in a signed 64-bit integer.
    Count(i64),
    /// A frame count that Ruby would hold as a bignum, outside the signed 64-bit range.
    Overflow,
}

/// A write value that Shotgun rejects because a feet-and-frames value has too many frames.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct InvalidFormat;

/// Format a stored frame count the way Shotgun's default `10-05` preference does.
///
/// Feet are rounded toward negative infinity, so -3 frames is `-1-13`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn format(frames: i64) -> String {
    format!(
        "{}-{:02}",
        frames.div_euclid(FRAMES_PER_FOOT),
        frames.rem_euclid(FRAMES_PER_FOOT)
    )
}

/// Format a stored frame count according to the site's `format_footage_fields`
/// and `frames_per_foot` preferences.
pub(crate) fn format_with(frames: i64, format_pref: &str, frames_per_foot: i64) -> Value {
    let fpf = if frames_per_foot > 0 {
        frames_per_foot
    } else {
        FRAMES_PER_FOOT
    };
    let feet = frames.div_euclid(fpf);
    let rem = frames.rem_euclid(fpf);
    match format_pref {
        "10-05" => Value::String(format!("{feet}-{rem:02}")),
        "10-5" => Value::String(format!("{feet}-{rem}")),
        "10+05" => Value::String(format!("{feet}+{rem:02}")),
        "10+5" => Value::String(format!("{feet}+{rem}")),
        "10'5\"" => Value::String(format!("{feet}'{rem}\"")),
        "10.3125" => {
            let value = frames as f64 / fpf as f64;
            let formatted = if value.fract() == 0.0 {
                format!("{value:.1}")
            } else {
                format!("{value}")
            };
            Value::String(formatted)
        }
        _ => json!(frames),
    }
}

/// Read a value returned by Shotgun with the default `10-05` format back into frames.
///
/// Cloning uses this to store the frame count. It returns `None` for text that
/// isn't in that format, such as values from a site with another preference.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parse_formatted(text: &str) -> Option<i64> {
    parse_formatted_with(&Value::String(text.to_owned()), "10-05", FRAMES_PER_FOOT)
}

/// Read a footage value returned by Shotgun during cloning back into integer frames,
/// honoring the cloned site's `format_footage_fields` and `frames_per_foot`.
pub(crate) fn parse_formatted_with(
    value: &Value,
    format_pref: &str,
    frames_per_foot: i64,
) -> Option<i64> {
    let fpf = if frames_per_foot > 0 {
        frames_per_foot
    } else {
        FRAMES_PER_FOOT
    };
    if let Some(frames) = value.as_i64() {
        return Some(frames);
    }
    let text = value.as_str()?;
    match format_pref {
        "10-05" | "10-5" | "10+05" | "10+5" | "10'5\"" => {
            let (delim, padded, suffix) = match format_pref {
                "10-05" => ('-', true, ""),
                "10-5" => ('-', false, ""),
                "10+05" => ('+', true, ""),
                "10+5" => ('+', false, ""),
                "10'5\"" => ('\'', false, "\""),
                _ => unreachable!(),
            };
            let inner = if suffix.is_empty() {
                text
            } else {
                text.strip_suffix(suffix)?
            };
            let (feet, frames) = inner.rsplit_once(delim)?;
            if (padded && frames.len() != 2)
                || frames.is_empty()
                || !frames.bytes().all(|byte| byte.is_ascii_digit())
            {
                return None;
            }
            let digits = feet.strip_prefix('-').unwrap_or(feet);
            if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let frames: i64 = frames.parse().ok()?;
            if frames >= fpf {
                return None;
            }
            feet.parse::<i64>()
                .ok()?
                .checked_mul(fpf)?
                .checked_add(frames)
        }
        "10.3125" => {
            let feet: f64 = text.parse().ok()?;
            feet.is_finite()
                .then_some((feet * fpf as f64).round() as i64)
        }
        _ => text.parse::<i64>().ok(),
    }
}

/// Convert a write value into a frame count using the default 16 frames per foot.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn parse_write(value: &Value) -> Result<Frames, InvalidFormat> {
    parse_write_with(value, FRAMES_PER_FOOT)
}

/// Convert a write value into a frame count the way Shotgun does using `frames_per_foot`.
///
/// Callers check the JSON class first; only numbers and strings reach here.
/// Numbers are converted to Ruby's text form and then read like strings.
pub(super) fn parse_write_with(
    value: &Value,
    frames_per_foot: i64,
) -> Result<Frames, InvalidFormat> {
    let fpf = if frames_per_foot > 0 {
        frames_per_foot
    } else {
        FRAMES_PER_FOOT
    };
    match value {
        Value::Null => Ok(Frames::Blank),
        Value::Number(number) => {
            let text = number.to_string();
            if text.contains(['.', 'e', 'E']) {
                Ok(float_frames_with(number.as_f64().unwrap_or(f64::NAN), fpf))
            } else {
                Ok(to_i(&text))
            }
        }
        Value::String(text) => parse_text_with(text, fpf),
        _ => Ok(Frames::Blank),
    }
}

/// Convert a filter value into the frame count Shotgun compares against.
///
/// Shotgun applies Ruby's `to_i`, so `165.5` matches 165 frames and `"10-05"`
/// matches 10 frames. It returns `None` for JSON classes that need a fault.
pub(super) fn filter_frames(value: &Value) -> Option<Frames> {
    match value {
        Value::Number(number) => {
            let text = number.to_string();
            Some(if text.contains(['.', 'e', 'E']) {
                truncate(number.as_f64().unwrap_or(f64::NAN))
            } else {
                to_i(&text)
            })
        }
        Value::String(text) => Some(to_i(text)),
        _ => None,
    }
}

/// Read a string write value: feet-and-frames forms, decimal feet, or Ruby `to_i`.
fn parse_text_with(text: &str, fpf: i64) -> Result<Frames, InvalidFormat> {
    if text
        .chars()
        .all(|character| matches!(character, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r' | '\0'))
    {
        return Ok(Frames::Blank);
    }
    // Ruby's `^` and `$` match at every line, and the first matching line wins.
    let lines = || text.split('\n');
    if let Some((feet, frames)) = lines().find_map(feet_and_frames) {
        if frames.trim_start_matches('0').len() > 2
            || frames.parse::<i64>().map_err(|_| InvalidFormat)? >= fpf
        {
            return Err(InvalidFormat);
        }
        let frames: i128 = frames.parse().map_err(|_| InvalidFormat)?;
        return Ok(match feet.trim_start_matches('0') {
            digits if digits.len() > 30 => Frames::Overflow,
            "" => Frames::Count(frames as i64),
            digits => {
                let feet: i128 = digits.parse().map_err(|_| InvalidFormat)?;
                bounded(feet * i128::from(fpf) + frames)
            }
        });
    }
    if lines().any(is_decimal) {
        return Ok(truncate(to_f(text) * fpf as f64));
    }
    Ok(to_i(text))
}

/// Match one line as `10-5`, `10+5`, or `10'5"`, returning its feet and frames digits.
fn feet_and_frames(line: &str) -> Option<(&str, &str)> {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    if let Some(inner) = line.strip_suffix('"')
        && let Some((feet, frames)) = inner.split_once('\'')
        && digits(feet)
        && digits(frames)
    {
        return Some((feet, frames));
    }
    let split = line.find(['-', '+'])?;
    let (feet, frames) = (&line[..split], &line[split + 1..]);
    (digits(feet) && digits(frames)).then_some((feet, frames))
}

/// Match one line as decimal feet such as `10.3125`.
fn is_decimal(line: &str) -> bool {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    line.split_once('.')
        .is_some_and(|(whole, fraction)| digits(whole) && digits(fraction))
}

/// Convert a JSON float like Ruby does after turning it into text.
///
/// Ruby writes floats from 1e-4 up to 1e15 as decimals, which match the decimal
/// feet format when positive. Others use exponent form (`1.5e+16`), which
/// `to_i` reads as the single digit before the point.
fn float_frames_with(value: f64, fpf: i64) -> Frames {
    if !value.is_finite() {
        return Frames::Overflow;
    }
    if value == 0.0 {
        return Frames::Count(0);
    }
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if !(-4..15).contains(&exponent) {
        let digit = mantissa
            .bytes()
            .next()
            .map_or(0, |byte| i64::from(byte - b'0'));
        return Frames::Count(if value < 0.0 { -digit } else { digit });
    }
    if value < 0.0 {
        return truncate(value);
    }
    truncate(value * fpf as f64)
}

/// Round a float toward zero like Ruby's `Float#to_i`.
fn truncate(value: f64) -> Frames {
    if !value.is_finite() {
        return Frames::Overflow;
    }
    let value = value.trunc();
    if value < i64::MIN as f64 || value >= -(i64::MIN as f64) {
        Frames::Overflow
    } else {
        Frames::Count(value as i64)
    }
}

/// Keep a frame count that fits in `i64`, or mark it as a Ruby bignum.
fn bounded(value: i128) -> Frames {
    i64::try_from(value).map_or(Frames::Overflow, Frames::Count)
}

/// Read the leading whitespace and optional sign that Ruby's numeric parsers skip.
fn sign_and_rest(text: &str) -> (bool, &str) {
    let text = text.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    }
}

/// Take leading digits, allowing single underscores between digits like Ruby literals.
fn digit_run(text: &str) -> (String, &str) {
    let bytes = text.as_bytes();
    let mut digits = String::new();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            byte if byte.is_ascii_digit() => digits.push(char::from(byte)),
            b'_' if !digits.is_empty() && bytes.get(index + 1).is_some_and(u8::is_ascii_digit) => {}
            _ => break,
        }
        index += 1;
    }
    (digits, &text[index..])
}

/// Parse an integer like Ruby's `String#to_i`, which reads a numeric prefix and ignores the rest.
fn to_i(text: &str) -> Frames {
    let (negative, rest) = sign_and_rest(text);
    // Base 10 accepts Ruby's optional `0d` prefix.
    let rest = match rest.as_bytes() {
        [b'0', b'd' | b'D', next, ..] if next.is_ascii_digit() => &rest[2..],
        _ => rest,
    };
    let (digits, _) = digit_run(rest);
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Frames::Count(0);
    }
    if digits.len() > 30 {
        return Frames::Overflow;
    }
    let value: i128 = digits.parse().unwrap_or(i128::MAX);
    bounded(if negative { -value } else { value })
}

/// Parse a float like Ruby's `String#to_f`, which reads a numeric prefix and ignores the rest.
fn to_f(text: &str) -> f64 {
    let (negative, rest) = sign_and_rest(text);
    let (whole, mut rest) = digit_run(rest);
    if whole.is_empty() {
        return 0.0;
    }
    let mut number = whole;
    if let Some(after) = rest.strip_prefix('.') {
        let (fraction, remaining) = digit_run(after);
        if !fraction.is_empty() {
            number.push('.');
            number.push_str(&fraction);
            rest = remaining;
        }
    }
    if let Some(after) = rest.strip_prefix(['e', 'E']) {
        let (exponent_negative, after_sign) = match after.as_bytes().first() {
            Some(b'-') => (true, &after[1..]),
            Some(b'+') => (false, &after[1..]),
            _ => (false, after),
        };
        let (exponent, _) = digit_run(after_sign);
        if !exponent.is_empty() {
            number.push('e');
            if exponent_negative {
                number.push('-');
            }
            number.push_str(&exponent);
        }
    }
    let value: f64 = number.parse().unwrap_or(0.0);
    if negative { -value } else { value }
}

#[cfg(test)]
mod tests {
    //! Check footage conversions against values observed on a real Shotgun site.

    use super::*;
    use serde_json::json;

    /// Parse one write value and return its frame count, panicking on other outcomes.
    fn frames(value: Value) -> i64 {
        match parse_write(&value) {
            Ok(Frames::Count(frames)) => frames,
            other => panic!("{value:?} gave {other:?}"),
        }
    }

    /// Format frame counts with floored feet and two-digit frames.
    #[test]
    fn formats_like_the_default_preference() {
        assert_eq!(format(10), "0-10");
        assert_eq!(format(165), "10-05");
        assert_eq!(format(-3), "-1-13");
        assert_eq!(format(i64::from(i32::MIN)), "-134217728-00");
        assert_eq!(parse_formatted("-1-13"), Some(-3));
        assert_eq!(parse_formatted("10-05"), Some(165));
        assert_eq!(parse_formatted("10+05"), None);
        assert_eq!(parse_formatted("10-16"), None);
    }

    /// Read integers, floats, and strings the way the source server did.
    #[test]
    fn parses_observed_write_values() {
        let cases = [
            (json!(10), 10),
            (json!(-3), -3),
            (json!(10.5), 168),
            (json!(10.0), 160),
            (json!(10.97), 175),
            (json!(-0.5), 0),
            (json!(-10.5), -10),
            (json!(1e15), 1),
            (json!(1.5e16), 1),
            (json!(1e-5), 1),
            (json!(-1e-5), -1),
            (json!(3e-5), 3),
            (json!(0.0001), 0),
            (json!(123_456_789.123_456_79), 1_975_308_625),
            (json!("10"), 10),
            (json!(" 10 "), 10),
            (json!("10-05"), 165),
            (json!("10+5"), 165),
            (json!("10'5\""), 165),
            (json!("10'05\""), 165),
            (json!("010-005"), 165),
            (json!("10.3125"), 165),
            (json!("165"), 165),
            (json!("10.5"), 168),
            (json!("0.3"), 4),
            (json!("-10"), -10),
            (json!("-1-13"), -1),
            (json!("-10.5\n1.5"), -168),
            (json!("10-5-3"), 10),
            (json!("10 - 5"), 10),
            (json!("10-5 "), 10),
            (json!("10-5\n"), 165),
            (json!("x\n10-5"), 165),
            (json!("10-5\r\n"), 10),
            (json!("\n10.5"), 168),
            (json!("ab\n10.5"), 0),
            (json!("5\n10.5"), 80),
            (json!("10.5e3\n1.5"), 168_000),
            (json!("1_0.5\n2.5"), 168),
            (json!("10_5"), 105),
            (json!("1__0"), 1),
            (json!("_10"), 0),
            (json!("0d10"), 10),
            (json!("0x10"), 0),
            (json!("1e2"), 1),
            (json!("+5"), 5),
            (json!("-_5"), 0),
            (json!("\u{a0}10"), 0),
            (json!("\u{a0}"), 0),
            (json!("abc"), 0),
            (json!("10'5"), 10),
            (json!("10'5\"\n10-20"), 165),
            (json!("3.9999999999999999999"), 64),
        ];
        for (value, expected) in cases {
            assert_eq!(frames(value.clone()), expected, "{value:?}");
        }
    }

    /// Clear blank values, reject too many frames, and flag bignums.
    #[test]
    fn handles_blank_invalid_and_oversized_values() {
        for blank in [json!(null), json!(""), json!("  "), json!("\t")] {
            assert_eq!(parse_write(&blank), Ok(Frames::Blank));
        }
        for invalid in ["10-16", "10+16", "10'16\"", "a\n10-20", "10-20\n10-5"] {
            assert_eq!(
                parse_write(&json!(invalid)),
                Err(InvalidFormat),
                "{invalid}"
            );
        }
        assert_eq!(
            parse_write(&json!("99999999999999999999999.5")),
            Ok(Frames::Overflow)
        );
        assert_eq!(
            parse_write(&json!(99_999_999_999u64)),
            Ok(Frames::Count(99_999_999_999))
        );
    }

    /// Convert filter values with Ruby's `to_i`.
    #[test]
    fn converts_filter_values_with_to_i() {
        assert_eq!(filter_frames(&json!(165.5)), Some(Frames::Count(165)));
        assert_eq!(filter_frames(&json!("10-05")), Some(Frames::Count(10)));
        assert_eq!(filter_frames(&json!("abc")), Some(Frames::Count(0)));
        assert_eq!(filter_frames(&json!(true)), None);
    }
}
