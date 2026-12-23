//! Port of `parsePartialJsonObject` (`providers/claude/partial-json.ts`): the object a
//! streamed tool input has reached so far. Indexes are UTF-16 code units, as in JS.
//! Pure: text in, value out.

use serde_json::{Map, Value};

/// An object's members as the parser collected them, before `js_object` orders them.
type Members = Vec<(Vec<u16>, Value)>;

/// A parsed prefix: where it ended, and whether the value closed.
struct Partial<T> {
    value: T,
    next_index: usize,
    complete: bool,
}

type Units = [u16];

/// JS `\s` (with the `u` flag): the WhiteSpace and LineTerminator code points.
fn is_js_whitespace(unit: u16) -> bool {
    matches!(
        unit,
        0x0009..=0x000d
            | 0x0020
            | 0x00a0
            | 0x1680
            | 0x2000..=0x200a
            | 0x2028
            | 0x2029
            | 0x202f
            | 0x205f
            | 0x3000
            | 0xfeff
    )
}

fn skip_whitespace(input: &Units, index: usize) -> usize {
    let mut current = index;
    while current < input.len() && is_js_whitespace(input[current]) {
        current += 1;
    }
    current
}

/// `input[index]`, or None past the end (JS `undefined`).
fn at(input: &Units, index: usize) -> Option<u16> {
    input.get(index).copied()
}

fn is_quote(unit: Option<u16>) -> bool {
    unit == Some(u16::from(b'"'))
}

fn ch(c: char) -> u16 {
    u16::from(c as u8)
}

/// Port of `parsePartialString`. Returns the string's code units.
fn parse_partial_string(input: &Units, index: usize) -> Option<Partial<Vec<u16>>> {
    if !is_quote(at(input, index)) {
        return None;
    }
    let mut current = index + 1;
    let mut value: Vec<u16> = Vec::new();
    while current < input.len() {
        let character = input[current];
        if character == ch('"') {
            return Some(Partial {
                value,
                next_index: current + 1,
                complete: true,
            });
        }
        if character == ch('\\') {
            let Some(escape) = at(input, current + 1) else {
                return Some(Partial {
                    value,
                    next_index: input.len(),
                    complete: false,
                });
            };
            let plain = match char::from_u32(u32::from(escape)).unwrap_or('\0') {
                '"' => Some(ch('"')),
                '\\' => Some(ch('\\')),
                '/' => Some(ch('/')),
                'b' => Some(0x08),
                'f' => Some(0x0c),
                'n' => Some(0x0a),
                'r' => Some(0x0d),
                't' => Some(0x09),
                _ => None,
            };
            if let Some(unit) = plain {
                value.push(unit);
                current += 2;
                continue;
            }
            if escape == ch('u') {
                let hex = &input[(current + 2).min(input.len())..(current + 6).min(input.len())];
                let decoded = if hex.len() == 4 {
                    let text: String = hex
                        .iter()
                        .map(|u| char::from_u32(u32::from(*u)).unwrap_or('\0'))
                        .collect();
                    if text.chars().all(|c| c.is_ascii_hexdigit()) {
                        u16::from_str_radix(&text, 16).ok()
                    } else {
                        None
                    }
                } else {
                    None
                };
                match decoded {
                    Some(unit) => {
                        value.push(unit);
                        current += 6;
                        continue;
                    }
                    None => {
                        return Some(Partial {
                            value,
                            next_index: input.len(),
                            complete: false,
                        });
                    }
                }
            }
            return Some(Partial {
                value,
                next_index: input.len(),
                complete: false,
            });
        }
        value.push(character);
        current += 1;
    }
    Some(Partial {
        value,
        next_index: input.len(),
        complete: false,
    })
}

/// Port of `parsePartialLiteral`.
fn parse_partial_literal(input: &Units, index: usize) -> Option<Partial<Value>> {
    let remaining = &input[index..];
    let starts = |word: &str| {
        remaining.len() >= word.len()
            && remaining
                .iter()
                .zip(word.bytes())
                .all(|(u, b)| *u == u16::from(b))
    };
    if starts("true") {
        return Some(Partial {
            value: Value::Bool(true),
            next_index: index + 4,
            complete: true,
        });
    }
    if starts("false") {
        return Some(Partial {
            value: Value::Bool(false),
            next_index: index + 5,
            complete: true,
        });
    }
    if starts("null") {
        return Some(Partial {
            value: Value::Null,
            next_index: index + 4,
            complete: true,
        });
    }
    None
}

/// Port of `parsePartialNumber`: the regex `^-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?`.
fn parse_partial_number(input: &Units, index: usize) -> Option<Partial<f64>> {
    let digit = |i: usize| input.get(i).is_some_and(|u| matches!(*u, 0x30..=0x39));
    let mut end = index;
    if at(input, end) == Some(ch('-')) {
        end += 1;
    }
    if at(input, end) == Some(ch('0')) {
        end += 1;
    } else if at(input, end).is_some_and(|u| (ch('1')..=ch('9')).contains(&u)) {
        end += 1;
        while digit(end) {
            end += 1;
        }
    } else {
        return None;
    }
    if at(input, end) == Some(ch('.')) && digit(end + 1) {
        end += 1;
        while digit(end) {
            end += 1;
        }
    }
    if at(input, end) == Some(ch('e')) || at(input, end) == Some(ch('E')) {
        let mut exp = end + 1;
        if at(input, exp) == Some(ch('+')) || at(input, exp) == Some(ch('-')) {
            exp += 1;
        }
        if digit(exp) {
            while digit(exp) {
                exp += 1;
            }
            end = exp;
        }
    }
    let text: String = input[index..end]
        .iter()
        .map(|u| char::from_u32(u32::from(*u)).unwrap_or('\0'))
        .collect();
    let value: f64 = text.parse().ok()?;
    Some(Partial {
        value,
        next_index: end,
        complete: true,
    })
}

/// Port of `parsePartialArray`.
fn parse_partial_array(input: &Units, index: usize) -> Option<Partial<Vec<Value>>> {
    if at(input, index) != Some(ch('[')) {
        return None;
    }
    let mut values: Vec<Value> = Vec::new();
    let mut current = index + 1;
    while current <= input.len() {
        current = skip_whitespace(input, current);
        let next = at(input, current);
        if next == Some(ch(']')) {
            return Some(Partial {
                value: values,
                next_index: current + 1,
                complete: true,
            });
        }
        if next.is_none() {
            return Some(Partial {
                value: values,
                next_index: input.len(),
                complete: false,
            });
        }
        let Some(parsed) = parse_partial_json_value(input, current) else {
            return Some(Partial {
                value: values,
                next_index: current,
                complete: false,
            });
        };
        values.push(parsed.value);
        current = skip_whitespace(input, parsed.next_index);
        if !parsed.complete {
            return Some(Partial {
                value: values,
                next_index: current,
                complete: false,
            });
        }
        let delimiter = at(input, current);
        if delimiter == Some(ch(',')) {
            current += 1;
            continue;
        }
        if delimiter == Some(ch(']')) {
            return Some(Partial {
                value: values,
                next_index: current + 1,
                complete: true,
            });
        }
        if delimiter.is_none() {
            return Some(Partial {
                value: values,
                next_index: input.len(),
                complete: false,
            });
        }
        return Some(Partial {
            value: values,
            next_index: current,
            complete: false,
        });
    }
    Some(Partial {
        value: values,
        next_index: input.len(),
        complete: false,
    })
}

/// Port of `parsePartialObject`. Keys follow JS object rules (see `js_object`).
fn parse_partial_object(input: &Units, index: usize) -> Option<Partial<Members>> {
    if at(input, index) != Some(ch('{')) {
        return None;
    }
    let mut value: Vec<(Vec<u16>, Value)> = Vec::new();
    let mut current = index + 1;
    while current <= input.len() {
        current = skip_whitespace(input, current);
        let next = at(input, current);
        if next == Some(ch('}')) {
            return Some(Partial {
                value,
                next_index: current + 1,
                complete: true,
            });
        }
        if next.is_none() {
            return Some(Partial {
                value,
                next_index: input.len(),
                complete: false,
            });
        }
        let parsed_key = parse_partial_string(input, current);
        let Some(key) = parsed_key.as_ref().filter(|k| k.complete) else {
            return Some(Partial {
                value,
                next_index: parsed_key.map_or(current, |k| k.next_index),
                complete: false,
            });
        };
        current = skip_whitespace(input, key.next_index);
        if at(input, current) != Some(ch(':')) {
            return Some(Partial {
                value,
                next_index: current,
                complete: false,
            });
        }
        current = skip_whitespace(input, current + 1);
        let Some(member) = parse_partial_json_value(input, current) else {
            return Some(Partial {
                value,
                next_index: current,
                complete: false,
            });
        };
        if !member.complete {
            return Some(Partial {
                value,
                next_index: skip_whitespace(input, member.next_index),
                complete: false,
            });
        }
        value.push((key.value.clone(), member.value));
        current = skip_whitespace(input, member.next_index);
        let delimiter = at(input, current);
        if delimiter == Some(ch(',')) {
            current += 1;
            continue;
        }
        if delimiter == Some(ch('}')) {
            return Some(Partial {
                value,
                next_index: current + 1,
                complete: true,
            });
        }
        if delimiter.is_none() {
            return Some(Partial {
                value,
                next_index: input.len(),
                complete: false,
            });
        }
        return Some(Partial {
            value,
            next_index: current,
            complete: false,
        });
    }
    Some(Partial {
        value,
        next_index: input.len(),
        complete: false,
    })
}

/// Port of `parsePartialJsonValue`.
fn parse_partial_json_value(input: &Units, index: usize) -> Option<Partial<Value>> {
    let current = skip_whitespace(input, index);
    let character = at(input, current)?;
    if character == ch('"') {
        return parse_partial_string(input, current).map(|p| Partial {
            value: Value::String(lossy(&p.value)),
            next_index: p.next_index,
            complete: p.complete,
        });
    }
    if character == ch('{') {
        return parse_partial_object(input, current).map(|p| Partial {
            value: js_object(p.value),
            next_index: p.next_index,
            complete: p.complete,
        });
    }
    if character == ch('[') {
        return parse_partial_array(input, current).map(|p| Partial {
            value: Value::Array(p.value),
            next_index: p.next_index,
            complete: p.complete,
        });
    }
    if character == ch('t') || character == ch('f') || character == ch('n') {
        return parse_partial_literal(input, current);
    }
    if character == ch('-') || matches!(character, 0x30..=0x39) {
        return parse_partial_number(input, current).map(|p| Partial {
            value: number_value(p.value),
            next_index: p.next_index,
            complete: p.complete,
        });
    }
    None
}

/// A JS number as JSON: integers print without a fraction.
fn number_value(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 && !(n == 0.0 && n.is_sign_negative())
    {
        Value::from(n as i64)
    } else {
        serde_json::Number::from_f64(n).map_or(Value::Null, Value::Number)
    }
}

fn lossy(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}

/// Builds the object the way `value[key] = member` does in JS: a repeated key keeps its
/// first position with the last value, `__proto__` sets no own property, and array-index
/// keys enumerate first, in ascending order, before the rest in insertion order.
fn js_object(entries: Members) -> Value {
    let mut map: Map<String, Value> = Map::new();
    for (key, member) in entries {
        let key = lossy(&key);
        if key == "__proto__" {
            continue;
        }
        map.insert(key, member);
    }
    let mut index_keys: Vec<(u32, String)> = Vec::new();
    let mut other_keys: Vec<String> = Vec::new();
    for key in map.keys() {
        match array_index(key) {
            Some(n) => index_keys.push((n, key.clone())),
            None => other_keys.push(key.clone()),
        }
    }
    index_keys.sort_by_key(|(n, _)| *n);
    let mut ordered: Map<String, Value> = Map::new();
    for (_, key) in index_keys {
        if let Some(v) = map.remove(&key) {
            ordered.insert(key, v);
        }
    }
    for key in other_keys {
        if let Some(v) = map.remove(&key) {
            ordered.insert(key, v);
        }
    }
    Value::Object(ordered)
}

/// The canonical array index a JS property key names (`"0"` to `"4294967294"`).
fn array_index(key: &str) -> Option<u32> {
    let canonical = key == "0" || (!key.starts_with('0') && !key.is_empty());
    if !canonical || !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    key.parse::<u32>().ok().filter(|n| *n < u32::MAX)
}

/// Port of `parsePartialJsonObject`: the prefix of a JSON object, and whether it closed
/// with nothing after it. `None` when the input does not open with `{`.
pub fn parse_partial_json_object(input: &str) -> Option<Value> {
    let units: Vec<u16> = input.encode_utf16().collect();
    let start = skip_whitespace(&units, 0);
    let parsed = parse_partial_object(&units, start)?;
    let complete = parsed.complete && skip_whitespace(&units, parsed.next_index) == units.len();
    Some(serde_json::json!({
        "value": js_object(parsed.value),
        "complete": complete,
    }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::parse_partial_json_object;

    #[test]
    fn parses_complete_objects() {
        assert_eq!(
            parse_partial_json_object(r#"{"command":"pwd","cwd":"/tmp/repo"}"#),
            Some(json!({"value": {"command": "pwd", "cwd": "/tmp/repo"}, "complete": true}))
        );
    }

    #[test]
    fn does_not_emit_incomplete_string_values() {
        assert_eq!(
            parse_partial_json_object(r#"{"command":"echo "#),
            Some(json!({"value": {}, "complete": false}))
        );
    }

    #[test]
    fn returns_only_complete_prefix_fields_from_incomplete_objects() {
        assert_eq!(
            parse_partial_json_object(r#"{"file_path":"src/message.tsx","old_string":"before"#),
            Some(json!({"value": {"file_path": "src/message.tsx"}, "complete": false}))
        );
    }

    #[test]
    fn does_not_emit_incomplete_nested_values() {
        assert_eq!(
            parse_partial_json_object(r#"{"payload":{"path":"src/index.ts","content":"hello"#),
            Some(json!({"value": {}, "complete": false}))
        );
    }

    #[test]
    fn returns_none_for_non_object_payloads() {
        assert_eq!(parse_partial_json_object(r#""text""#), None);
    }

    #[test]
    fn decodes_escapes_and_surrogate_pairs() {
        assert_eq!(
            parse_partial_json_object(r#"{"a":"\u00e9\ud83d\ude00\n\/"}"#),
            Some(json!({"value": {"a": "é😀\n/"}, "complete": true}))
        );
    }

    #[test]
    fn a_bad_escape_stops_the_string() {
        assert_eq!(
            parse_partial_json_object(r#"{"a":"x\q","b":1}"#),
            Some(json!({"value": {}, "complete": false}))
        );
    }

    #[test]
    fn partial_numbers_and_literals_wait_for_their_end() {
        assert_eq!(
            parse_partial_json_object(r#"{"n":12.5e"#),
            Some(json!({"value": {"n": 12.5}, "complete": false}))
        );
        assert_eq!(
            parse_partial_json_object(r#"{"t":tr"#),
            Some(json!({"value": {}, "complete": false}))
        );
    }

    #[test]
    fn proto_key_sets_no_own_property() {
        assert_eq!(
            parse_partial_json_object(r#"{"__proto__":{"x":1},"y":2}"#),
            Some(json!({"value": {"y": 2}, "complete": true}))
        );
    }
}
