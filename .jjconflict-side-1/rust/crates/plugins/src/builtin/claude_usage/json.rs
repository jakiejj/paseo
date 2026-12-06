//! Small zod-equivalent readers over `serde_json::Value`, so a field of the wrong type fails the
//! same way it does in the TS schemas (`optional` rejects `null`, `nullish` accepts it,
//! `z.coerce.number()` follows JS `Number()`).

use serde_json::{Map, Value};

pub type Obj = Map<String, Value>;

/// Shape mismatch; the TS plugin throws its zod error here.
#[derive(Debug, Clone, PartialEq)]
pub struct Mismatch(pub String);

/// `z.string().optional()`.
pub fn opt_str(obj: &Obj, key: &str) -> Result<Option<String>, Mismatch> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(Mismatch(format!("{key}: expected string"))),
    }
}

/// `z.string().nullish()`.
pub fn nullish_str(obj: &Obj, key: &str) -> Result<Option<String>, Mismatch> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(Mismatch(format!("{key}: expected string"))),
    }
}

/// `z.number().optional()`.
pub fn opt_num(obj: &Obj, key: &str) -> Result<Option<f64>, Mismatch> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::Number(n)) => Ok(n.as_f64()),
        Some(_) => Err(Mismatch(format!("{key}: expected number"))),
    }
}

/// `z.boolean().optional()`.
pub fn opt_bool(obj: &Obj, key: &str) -> Result<Option<bool>, Mismatch> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(Mismatch(format!("{key}: expected boolean"))),
    }
}

/// `z.coerce.number().finite()` on a present value.
pub fn coerce_finite(key: &str, value: Option<&Value>) -> Result<f64, Mismatch> {
    let n = value.map_or(f64::NAN, js_number);
    if n.is_finite() {
        Ok(n)
    } else {
        Err(Mismatch(format!("{key}: expected finite number")))
    }
}

/// `z.coerce.number().finite().nullish()`.
pub fn nullish_coerce(obj: &Obj, key: &str) -> Result<Option<f64>, Mismatch> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        value => coerce_finite(key, value).map(Some),
    }
}

/// `.nullish()` object: `None` for missing or null, an error for any other non-object.
pub fn nullish_obj<'a>(obj: &'a Obj, key: &str) -> Result<Option<&'a Obj>, Mismatch> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(o)) => Ok(Some(o)),
        Some(_) => Err(Mismatch(format!("{key}: expected object"))),
    }
}

/// JS `Number(value)` for JSON values.
pub fn js_number(value: &Value) -> f64 {
    match value {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => js_string_to_number(s),
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Null => 0.0,
        Value::Array(items) => match items.as_slice() {
            [] => 0.0,
            [Value::Null] => 0.0,
            [Value::Bool(_)] | [Value::Object(_)] => f64::NAN,
            [one] => js_number(one),
            _ => f64::NAN,
        },
        Value::Object(_) => f64::NAN,
    }
}

fn is_js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

/// JS `StringToNumber`.
pub fn js_string_to_number(s: &str) -> f64 {
    let t = s.trim_matches(is_js_space);
    if t.is_empty() {
        return 0.0;
    }
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        let rest = t
            .strip_prefix(prefix)
            .or_else(|| t.strip_prefix(&prefix.to_uppercase()));
        if let Some(rest) = rest {
            if rest.is_empty() {
                return f64::NAN;
            }
            let mut n = 0.0_f64;
            for c in rest.chars() {
                let Some(d) = c.to_digit(radix) else {
                    return f64::NAN;
                };
                n = n * f64::from(radix) + f64::from(d);
            }
            return n;
        }
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    if !t
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))
    {
        return f64::NAN;
    }
    t.parse().unwrap_or(f64::NAN)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claude_coerce_follows_js_number() {
        assert_eq!(js_number(&json!("11")), 11.0);
        assert_eq!(js_number(&json!(" 1.5 ")), 1.5);
        assert_eq!(js_number(&json!("")), 0.0);
        assert_eq!(js_number(&json!("0x10")), 16.0);
        assert_eq!(js_number(&json!(true)), 1.0);
        assert_eq!(js_number(&json!(null)), 0.0);
        assert_eq!(js_number(&json!([7])), 7.0);
        assert!(js_number(&json!("inf")).is_nan());
        assert!(js_number(&json!("abc")).is_nan());
        assert!(js_number(&json!({})).is_nan());
        assert!(coerce_finite("x", Some(&json!("Infinity"))).is_err());
        assert!(coerce_finite("x", None).is_err());
    }
}
