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
