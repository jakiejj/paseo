//! JavaScript semantics the ports in this directory rely on. Pure.

use serde_json::Value;

/// `String.prototype.trim` and `\s`: Unicode white space, with U+FEFF and without U+0085.
pub(crate) fn is_space(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

pub(crate) fn trim(s: &str) -> &str {
    s.trim_matches(is_space)
}

/// The TypeScript sources' `readTrimmedString`: a string's trimmed text, unless empty.
pub(crate) fn trimmed(v: &Value) -> Option<String> {
    v.as_str()
        .map(trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// `Boolean(value)`, where an absent field reads as null.
pub(crate) fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `Math.round`: halves go up.
pub(crate) fn round(x: f64) -> f64 {
    let floor = x.floor();
    if x - floor >= 0.5 { floor + 1.0 } else { floor }
}

/// `String(number)`.
pub(crate) fn number(x: f64) -> String {
    let abs = x.abs();
    if x == 0.0 {
        "0".into()
    } else if x.is_infinite() {
        if x > 0.0 { "Infinity" } else { "-Infinity" }.into()
    } else if x.is_nan() || (1e-6..1e21).contains(&abs) {
        x.to_string()
    } else {
        let s = format!("{x:e}");
        match s.split_once('e') {
            Some((m, e)) if !e.starts_with('-') => format!("{m}e+{e}"),
            _ => s,
        }
    }
}

/// The number `JSON.stringify` writes, as serde reads it: a whole number is an integer, so that
/// `as_u64` finds it, and what JSON cannot hold is null.
pub(crate) fn json_number(x: f64) -> Value {
    // From 2^64 on, serde reads the digits JavaScript writes as a float.
    if x.fract() == 0.0 && x.abs() < 18_446_744_073_709_551_616.0 {
        let digits = number(x);
        if let Ok(n) = digits.parse::<i64>() {
            return n.into();
        }
        if let Ok(n) = digits.parse::<u64>() {
            return n.into();
        }
    }
    serde_json::Number::from_f64(x).map_or(Value::Null, Value::Number)
}

/// `Date.parse` of an ISO 8601 date time, in milliseconds. JavaScript reads one without an
/// offset as local time; this reads it as UTC, since a pure module knows no time zone.
/// The other formats JavaScript accepts are not read: Claude Code writes `toISOString`.
pub(crate) fn date_parse(s: &str) -> Option<i64> {
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let t = s.get(r)?;
        t.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| t.parse().ok())?
    };
    let is = |at: usize, c: &[u8]| s.as_bytes().get(at).is_some_and(|b| c.contains(b));
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    if !is(4, b"-") || !is(7, b"-") || !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    // Days since 1970, counting years from March.
    let (y, m) = if mo <= 2 {
        (y - 1, mo + 9)
    } else {
        (y, mo - 3)
    };
    let days = 365 * y + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400);
    let days = days + (153 * m + 2) / 5 + d - 1 - 719_468;
    if s.len() == 10 {
        return Some(days * 86_400_000);
    }
    let (h, mi) = (num(11..13)?, num(14..16)?);
    if !is(10, b"Tt") || !is(13, b":") {
        return None;
    }
    let (mut rest, mut sec, mut ms) = (&s[16..], 0, 0);
    if rest.starts_with(':') {
        sec = num(17..19)?;
        rest = &s[19..];
        if let Some(frac) = rest.strip_prefix('.') {
            let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                return None;
            }
            let head: String = frac[..digits].chars().chain("00".chars()).take(3).collect();
            ms = head.parse::<i64>().ok()?;
            rest = &frac[digits..];
        }
    }
    let midnight = h == 24 && mi == 0 && sec == 0 && ms == 0;
    if (h > 23 && !midnight) || mi > 59 || sec > 59 {
        return None;
    }
    let offset = match rest.as_bytes() {
        [] | [b'Z' | b'z'] => 0,
        [sign @ (b'+' | b'-'), a, b, b':', c, d]
            if [a, b, c, d].iter().all(|x| x.is_ascii_digit()) =>
        {
            let two = |x: &u8, y: &u8| i64::from(x - b'0') * 10 + i64::from(y - b'0');
            let minutes = two(a, b) * 60 + two(c, d);
            if *sign == b'-' { -minutes } else { minutes }
        }
        _ => return None,
    };
    Some(((days * 24 + h) * 60 + mi - offset) * 60_000 + sec * 1000 + ms)
}
