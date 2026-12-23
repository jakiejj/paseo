//! JavaScript string and number semantics the Claude catalog depends on. Pure: no `crate::`
//! imports, so the rust-anything harness can compile this file as well.

/// `String.prototype.trim`: JS whitespace (WhiteSpace and LineTerminator). Rust's `trim` keeps
/// U+FEFF and strips U+0085, which JS does the other way round.
pub fn trim(value: &str) -> &str {
    value.trim_matches(is_js_space)
}

fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{000B}' | '\u{000C}' | '\r' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// The regex class for JS `\s`, which matches the characters of [`is_js_space`].
pub const JS_SPACE_CLASS: &str = "[\\t\\n\\x{0B}\\x{0C}\\r \\x{A0}\\x{1680}\\x{2000}-\\x{200A}\\x{2028}\\x{2029}\\x{202F}\\x{205F}\\x{3000}\\x{FEFF}]";

/// `String(n)` for a finite number: decimal from 1e-6 up to 1e21, exponent form outside it
/// (`1e+21`, `1e-7`). Rust prints the same shortest digits.
pub fn number_string(n: f64) -> String {
    if n == 0.0 {
        return "0".into();
    }
    let abs = n.abs();
    if (1e-6..1e21).contains(&abs) {
        return format!("{n}");
    }
    let exp = format!("{n:e}");
    let (mantissa, exponent) = exp.split_once('e').unwrap_or((exp.as_str(), "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let sign = if exponent < 0 { "-" } else { "+" };
    format!("{mantissa}e{sign}{}", exponent.abs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_strips_js_whitespace_only() {
        assert_eq!(trim("\u{FEFF}\u{3000} a b \n"), "a b");
        // U+0085 is White_Space in Rust but not in JS.
        assert_eq!(trim("\u{0085}a"), "\u{0085}a");
    }

    #[test]
    fn number_string_matches_js() {
        assert_eq!(number_string(0.0), "0");
        assert_eq!(number_string(-0.0), "0");
        assert_eq!(number_string(5.0), "5");
        assert_eq!(number_string(1e20), "100000000000000000000");
        assert_eq!(number_string(1e21), "1e+21");
        assert_eq!(
            number_string(12345678901234567890.0),
            "12345678901234567000"
        );
        assert_eq!(
            number_string(1.2345678901234568e29),
            "1.2345678901234568e+29"
        );
        assert_eq!(number_string(1e-7), "1e-7");
        assert_eq!(number_string(0.000001), "0.000001");
    }
}
