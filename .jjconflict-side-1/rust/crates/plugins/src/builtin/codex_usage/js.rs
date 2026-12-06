//! The few JavaScript semantics the TS plugin's output depends on: `Number()` coercion (zod's
//! `z.coerce.number()`), `Date#toISOString`, `encodeURIComponent`, number-to-string and Node's
//! posix `path.join`. Keeping them exact keeps window ids, account keys and timestamps identical
//! to the TS plugin's.

use serde_json::Value;

/// `Number(value)`. NaN when JavaScript would produce NaN.
pub fn to_number(value: &Value) -> f64 {
    match value {
        Value::Null => 0.0,
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => string_to_number(s),
        // `Number([])` is 0, `Number([x])` is `Number(String(x))`, anything longer is NaN.
        Value::Array(items) => match items.as_slice() {
            [] => 0.0,
            [one] => match one {
                Value::Null => 0.0,
                Value::Array(_) | Value::Number(_) | Value::String(_) => to_number(one),
                // `String(true)` is "true" and `String({})` is "[object Object]".
                Value::Bool(_) | Value::Object(_) => f64::NAN,
            },
            _ => f64::NAN,
        },
        Value::Object(_) => f64::NAN,
    }
}

fn is_js_whitespace(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

fn string_to_number(s: &str) -> f64 {
    let s = s.trim_matches(is_js_whitespace);
    if s.is_empty() {
        return 0.0;
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(digits) = s.strip_prefix(prefix) {
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return f64::NAN;
            }
            return digits.chars().fold(0.0, |acc, c| {
                acc * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0))
            });
        }
    }
    let unsigned = s.strip_prefix(['+', '-']).unwrap_or(s);
    if unsigned == "Infinity" {
        return if s.starts_with('-') {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    if !is_decimal_literal(unsigned) {
        return f64::NAN;
    }
    s.parse().unwrap_or(f64::NAN)
}

/// `digits [. digits] [e [+-] digits]` or `. digits [e ...]`, the StrUnsignedDecimalLiteral
/// grammar. Rust's float parser also takes "inf" and "nan", which JavaScript does not.
fn is_decimal_literal(s: &str) -> bool {
    let (mantissa, exponent) = match s.find(['e', 'E']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let (int, frac) = match mantissa.split_once('.') {
        Some((int, frac)) => (int, Some(frac)),
        None => (mantissa, None),
    };
    let digits = |p: &str| p.chars().all(|c| c.is_ascii_digit());
    if !digits(int) || !frac.is_none_or(digits) {
        return false;
    }
    if int.is_empty() && frac.is_none_or(str::is_empty) {
        return false;
    }
    match exponent {
        None => true,
        Some(e) => {
            let e = e.strip_prefix(['+', '-']).unwrap_or(e);
            !e.is_empty() && digits(e)
        }
    }
}

/// `String(n)` for the values that reach labels and ids.
pub fn number_to_string(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e21 {
        format!("{n:.0}")
    } else {
        format!("{n}")
    }
}

/// `new Date(ms).toISOString()`; `None` where JavaScript throws "Invalid time value".
pub fn iso_from_millis(ms: f64) -> Option<String> {
    if !ms.is_finite() || ms.abs() > 8.64e15 {
        return None;
    }
    // TimeClip truncates toward zero; the cast is exact within the range checked above.
    #[allow(clippy::cast_possible_truncation)]
    let ms = ms.trunc() as i64;
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    let year = if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else if year < 0 {
        format!("-{:06}", -year)
    } else {
        format!("+{year:06}")
    };
    Some(format!(
        "{year}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600_000,
        rem / 60_000 % 60,
        rem / 1000 % 60,
        rem % 1000
    ))
}

/// Howard Hinnant's `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    (year, month as u32, day as u32)
}

/// `encodeURIComponent`.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Node's posix `path.join`: joins the non-empty parts and normalizes `.`, `..` and repeated
/// separators. Paths land in the account input and its hashed key, so they must match the TS
/// byte for byte.
pub fn path_join(parts: &[&str]) -> String {
    let joined = parts
        .iter()
        .filter(|p| !p.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("/");
    if joined.is_empty() {
        return ".".into();
    }
    normalize(&joined)
}

fn normalize(path: &str) -> String {
    let absolute = path.starts_with('/');
    let trailing = path.ends_with('/');
    let mut out: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|last| *last != "..") {
                    out.pop();
                } else if !absolute {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    let mut result = out.join("/");
    if result.is_empty() && !absolute {
        result = ".".into();
    }
    if trailing && !result.is_empty() && result != "." {
        result.push('/');
    }
    if absolute {
        result.insert(0, '/');
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn codex_js_number_coercion() {
        for (value, expected) in [
            (json!(12), 12.0),
            (json!("0"), 0.0),
            (json!(" 12.5 "), 12.5),
            (json!(""), 0.0),
            (json!(null), 0.0),
            (json!(true), 1.0),
            (json!("0x10"), 16.0),
            (json!("1e3"), 1000.0),
            (json!(".5"), 0.5),
            (json!("5."), 5.0),
            (json!([]), 0.0),
            (json!(["7"]), 7.0),
        ] {
            assert_eq!(to_number(&value), expected, "{value}");
        }
        for value in [
            json!("abc"),
            json!("inf"),
            json!("NaN"),
            json!("1_0"),
            json!({}),
            json!([1, 2]),
            json!("."),
            json!("1e"),
        ] {
            assert!(to_number(&value).is_nan(), "{value}");
        }
        assert_eq!(to_number(&json!("-Infinity")), f64::NEG_INFINITY);
    }

    #[test]
    fn codex_js_iso_dates() {
        assert_eq!(
            iso_from_millis(0.0).as_deref(),
            Some("1970-01-01T00:00:00.000Z")
        );
        assert_eq!(
            iso_from_millis(1_700_000_000_000.0).as_deref(),
            Some("2023-11-14T22:13:20.000Z")
        );
        assert_eq!(
            iso_from_millis(1_795_996_800_000.0).as_deref(),
            Some("2026-11-30T00:00:00.000Z")
        );
        assert_eq!(
            iso_from_millis(-1.5).as_deref(),
            Some("1969-12-31T23:59:59.999Z")
        );
        assert_eq!(
            iso_from_millis(8.64e15).as_deref(),
            Some("+275760-09-13T00:00:00.000Z")
        );
        assert_eq!(iso_from_millis(8.64e15 + 1.0), None);
    }

    #[test]
    fn codex_js_strings_and_paths() {
        assert_eq!(encode_uri_component("a b/c~é"), "a%20b%2Fc~%C3%A9");
        assert_eq!(number_to_string(7200.0), "7200");
        assert_eq!(number_to_string(1.5), "1.5");
        assert_eq!(path_join(&["/a/", "auth.json"]), "/a/auth.json");
        assert_eq!(path_join(&["/a//b/../c", ".codex"]), "/a/c/.codex");
        assert_eq!(path_join(&["rel", "..", "..", "x"]), "../x");
        assert_eq!(path_join(&["/", ".."]), "/");
    }
}
