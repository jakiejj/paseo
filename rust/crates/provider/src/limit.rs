use serde_json::{Map, Value};

pub const TOOL_CALL_BUDGET: usize = 64 * 1024;
pub const ITEM_BUDGET: usize = 256 * 1024;
const SHORT_STRING: usize = 1024;
const MAX_DEPTH: usize = 64;
pub const MARKER: &str = "…[truncated]";

const FIELDS: [&str; 22] = [
    "type",
    "callId",
    "name",
    "mcp",
    "query",
    "toolName",
    "content",
    "input",
    "output",
    "filePaths",
    "numFiles",
    "numMatches",
    "mode",
    "durationMs",
    "truncated",
    "webResults",
    "annotations",
    "durationSeconds",
    "detail",
    "metadata",
    "status",
    "error",
];

fn entries(map: &Map<String, Value>, own: bool) -> Vec<(&String, &Value)> {
    let mut entries: Vec<_> = map.iter().collect();
    if own {
        let plan = map.get("detail").is_some_and(|d| d["type"] == "plan");
        entries.sort_by_key(|(key, _)| match key.as_str() {
            "detail" | "metadata" if plan => FIELDS.len() + 1,
            key => FIELDS
                .iter()
                .position(|f| *f == key)
                .unwrap_or(FIELDS.len()),
        });
    }
    entries
}

fn format_size(bytes: usize) -> String {
    let fixed = |size: usize| {
        let tenths = (bytes * 10 + size / 2) / size;
        format!("{}.{}", tenths / 10, tenths % 10)
    };
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{} KB", fixed(1024)),
        _ => format!("{} MB", fixed(1024 * 1024)),
    }
}

fn truncated_marker(bytes: usize) -> String {
    format!("…[truncated {}]", format_size(bytes))
}

const JSON_BYTES: [u8; 256] = {
    let mut sizes = [1; 256];
    let mut b = 0;
    while b < 0x20 {
        sizes[b] = 6;
        b += 1;
    }
    let short = b"\"\\\x08\x0c\n\r\t";
    let mut i = 0;
    while i < short.len() {
        sizes[short[i] as usize] = 2;
        i += 1;
    }
    sizes
};

fn content_bytes(text: &str) -> usize {
    text.bytes()
        .map(|b| usize::from(JSON_BYTES[usize::from(b)]))
        .sum()
}

fn prefix(text: &str, max: usize) -> (&str, usize) {
    let mut bytes = 0;
    for (mut at, b) in text.bytes().enumerate() {
        let next = bytes + usize::from(JSON_BYTES[usize::from(b)]);
        if next > max {
            while !text.is_char_boundary(at) {
                at -= 1;
                bytes -= 1;
            }
            return (&text[..at], bytes);
        }
        bytes = next;
    }
    (text, bytes)
}

fn size_within(value: &Value, limit: usize, depth: usize) -> Option<usize> {
    if depth > MAX_DEPTH {
        return None;
    }
    let mut bytes = 0;
    let mut add = |n: usize| {
        bytes += n;
        (bytes <= limit).then_some(limit - bytes.min(limit))
    };
    match value {
        Value::Null => add(4)?,
        Value::Bool(b) => add(if *b { 4 } else { 5 })?,
        Value::Number(n) => add(n.to_string().len())?,
        Value::String(s) => {
            if s.len() + 2 > limit {
                return None;
            }
            add(2 + content_bytes(s))?
        }
        Value::Array(items) => {
            let mut left = add(2)?;
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    left = add(1)?;
                }
                left = add(size_within(item, left, depth + 1)?)?;
            }
            left
        }
        Value::Object(map) => {
            let mut left = add(2)?;
            for (i, (key, child)) in map.iter().enumerate() {
                left = add(usize::from(i > 0) + 3 + content_bytes(key))?;
                left = add(size_within(child, left, depth + 1)?)?;
            }
            left
        }
    };
    Some(bytes)
}

fn find_cap(sizes: &[usize], available: usize) -> usize {
    let (mut low, mut high) = (0, sizes.iter().copied().max().unwrap_or(0));
    while low < high {
        let cap = (low + high).div_ceil(2);
        if sizes.iter().map(|size| (*size).min(cap)).sum::<usize>() <= available {
            low = cap;
        } else {
            high = cap - 1;
        }
    }
    low
}

fn cut_string(text: &str, budget: usize) -> String {
    let Some(max) = budget.checked_sub(2) else {
        return String::new();
    };
    let total = content_bytes(text);
    if total <= max {
        return text.into();
    }
    let mut marker = truncated_marker(total);
    if text.starts_with("data:") {
        return if content_bytes(&marker) <= max {
            marker
        } else {
            String::new()
        };
    }
    let Some(room) = max.checked_sub(content_bytes(&marker)) else {
        return if content_bytes(MARKER) <= max {
            MARKER.into()
        } else {
            String::new()
        };
    };
    let (mut kept, mut bytes) = prefix(text, room);
    marker = truncated_marker(total - bytes);
    while bytes + content_bytes(&marker) > max && !kept.is_empty() {
        (kept, bytes) = prefix(kept, max.saturating_sub(content_bytes(&marker)));
        marker = truncated_marker(total - bytes);
    }
    if bytes + content_bytes(&marker) > max {
        return String::new();
    }
    format!("{kept}{marker}")
}

fn fit_entry(value: &Value, available: usize, depth: usize, first: bool) -> Option<(Value, usize)> {
    if let Some(size) = size_within(value, available, depth + 1) {
        return Some((value.clone(), size));
    }
    if !first && (available < SHORT_STRING || size_within(value, SHORT_STRING, depth + 1).is_some())
    {
        return None;
    }
    let next = fit(value, available, depth + 1, false);
    let size = size_within(&next, available, depth + 1)?;
    Some((next, size))
}

fn fit_array(items: &[Value], budget: usize, depth: usize) -> Vec<Value> {
    let (inner, mut used) = (budget.saturating_sub(2), 0);
    let mut out = vec![];
    for item in items {
        let comma = usize::from(!out.is_empty());
        let Some(available) = inner.checked_sub(used + comma).filter(|n| *n > 0) else {
            break;
        };
        let Some((next, size)) = fit_entry(item, available, depth, out.is_empty()) else {
            break;
        };
        out.push(next);
        used += comma + size;
    }
    out
}

fn fit_wide(entries: &[(&String, &Value)], inner: usize, depth: usize) -> Map<String, Value> {
    let (mut out, mut used) = (Map::new(), 0);
    for (key, child) in entries {
        let overhead = 3 + content_bytes(key);
        if overhead + 1 > inner {
            continue;
        }
        let comma = usize::from(!out.is_empty());
        let Some(available) = inner
            .checked_sub(used + comma + overhead)
            .filter(|n| *n > 0)
        else {
            break;
        };
        let Some((next, size)) = fit_entry(child, available, depth, out.is_empty()) else {
            break;
        };
        out.insert((*key).clone(), next);
        used += comma + overhead + size;
    }
    out
}

fn fit_object(
    map: &Map<String, Value>,
    budget: usize,
    depth: usize,
    own: bool,
) -> Map<String, Value> {
    let inner = budget.saturating_sub(2);
    let entries = entries(map, own);
    let (mut overhead, mut least) = (0, 0);
    for (i, (key, child)) in entries.iter().enumerate() {
        let own = usize::from(i > 0) + 3 + content_bytes(key);
        overhead += own;
        least += own + size_within(child, SHORT_STRING, depth + 1).unwrap_or(SHORT_STRING + 1);
        if least > inner {
            return fit_wide(&entries, inner, depth);
        }
    }
    let sizes: Vec<usize> = entries
        .iter()
        .map(|(_, child)| size_within(child, inner, depth + 1).unwrap_or(inner + 1))
        .collect();
    let cap = find_cap(&sizes, inner - overhead);
    entries
        .iter()
        .zip(sizes)
        .map(|((key, child), size)| {
            let next = if size <= cap {
                (*child).clone()
            } else {
                fit(child, cap, depth + 1, own && depth == 0 && *key == "detail")
            };
            ((*key).clone(), next)
        })
        .collect()
}

fn fit(value: &Value, budget: usize, depth: usize, own: bool) -> Value {
    if depth > MAX_DEPTH {
        return MARKER.into();
    }
    match value {
        Value::String(s) => cut_string(s, budget).into(),
        Value::Array(items) => fit_array(items, budget, depth).into(),
        Value::Object(map) => fit_object(map, budget, depth, own).into(),
        other => other.clone(),
    }
}

pub fn limit_to(value: &Value, budget: usize) -> Option<Value> {
    size_within(value, budget, 0)
        .is_none()
        .then(|| fit(value, budget, 0, true))
}

pub fn limit(item: &Value) -> Option<Value> {
    let budget = if item["type"] == "tool_call" {
        TOOL_CALL_BUDGET
    } else {
        ITEM_BUDGET
    };
    limit_to(item, budget)
}

pub fn limit_streamed(text: &str, budget: usize) -> Option<String> {
    if text.len() * 6 <= budget.saturating_sub(content_bytes(MARKER))
        || (text.ends_with(MARKER) && content_bytes(text) <= budget)
    {
        return None;
    }
    let (kept, _, cut) = take_streamed(text, 0, budget);
    cut.then(|| format!("{kept}{MARKER}"))
}

pub fn take_streamed(chunk: &str, used: usize, budget: usize) -> (&str, usize, bool) {
    let max = budget.saturating_sub(content_bytes(MARKER));
    let (kept, bytes) = prefix(chunk, max.saturating_sub(used));
    (kept, used + bytes, kept.len() < chunk.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn bytes(value: &Value) -> usize {
        value.to_string().len()
    }

    fn tool(detail: Value) -> Value {
        json!({"type": "tool_call", "callId": "c", "name": "Bash", "status": "completed",
            "error": null, "detail": detail})
    }

    fn cut(item: &Value) -> Value {
        let budget = if item["type"] == "tool_call" {
            TOOL_CALL_BUDGET
        } else {
            ITEM_BUDGET
        };
        let out = limit(item).expect("over its budget");
        assert!(bytes(&out) <= budget, "{} > {budget}", bytes(&out));
        assert_eq!(limit(&out), None);
        out
    }

    #[test]
    fn an_item_within_its_budget_is_left_alone() {
        let output = "x".repeat(60 * 1024);
        assert_eq!(
            limit(&tool(json!({"type": "shell", "output": output}))),
            None
        );
    }

    #[test]
    fn counts_bytes_not_characters() {
        for text in ["中", "\0", "🙂"] {
            let output = text.repeat(60_000);
            let out = cut(&tool(
                json!({"type": "shell", "command": "cat", "output": output}),
            ));
            assert_eq!(out["detail"]["command"], "cat");
            assert!(bytes(&out) > TOOL_CALL_BUDGET - 64);
        }
        for text in ["中", "\0"] {
            cut(&json!({"type": "assistant_message", "text": text.repeat(200_000)}));
        }
    }

    #[test]
    fn a_large_output_says_how_much_was_cut_and_a_data_url_goes_whole() {
        let text = "x".repeat(1024 * 1024);
        let out = cut(&tool(
            json!({"type": "shell", "command": "echo", "output": text}),
        ));
        let shown = out["detail"]["output"].as_str().unwrap();
        assert!(
            shown.starts_with("xxx") && shown.ends_with("…[truncated 960.2 KB]"),
            "{}",
            &shown[shown.len() - 30..]
        );

        let url = format!("data:image/png;base64,{}", "A".repeat(14 * 1024 * 1024));
        let out = cut(&tool(
            json!({"type": "unknown", "output": {"url": url, "note": "kept"}}),
        ));
        assert_eq!(
            out["detail"]["output"],
            json!({"url": "…[truncated 14.0 MB]", "note": "kept"})
        );
    }

    #[test]
    fn wide_objects_and_long_arrays_lose_their_tail() {
        let wide = |prefix: &str| -> Value {
            (0..50_000)
                .map(|i| (format!("{prefix}{i:05}"), json!("y".repeat(60))))
                .collect::<Map<_, _>>()
                .into()
        };
        let out = cut(&tool(
            json!({"type": "unknown", "input": wide("in"), "output": wide("out")}),
        ));
        for side in ["input", "output"] {
            let kept = out["detail"][side].as_object().unwrap();
            assert!(kept.len() > 100 && kept.values().all(|v| v.as_str().unwrap().len() == 60));
        }
        let out = cut(&tool(
            json!({"type": "unknown", "output": vec![1; 1_000_000]}),
        ));
        let kept = out["detail"]["output"].as_array().unwrap();
        assert!(kept.len() > 10_000 && kept.iter().all(|v| *v == 1));

        let huge = "k".repeat(100_000);
        let out = cut(&tool(
            json!({"type": "unknown", "output": {huge: 1, "ok": true}}),
        ));
        assert_eq!(out["detail"]["output"], json!({"ok": true}));
    }

    #[test]
    fn a_growing_message_keeps_the_same_cut() {
        let text = "é\n".repeat(100_000);
        assert_eq!(limit_streamed(&text[..3000], ITEM_BUDGET), None);
        assert_eq!(limit_streamed("ab", 64), None);
        let first = limit_streamed(&text, ITEM_BUDGET).unwrap();
        assert!(first.ends_with(MARKER) && content_bytes(&first) <= ITEM_BUDGET);
        assert_eq!(
            limit_streamed(&format!("{text}more"), ITEM_BUDGET),
            Some(first)
        );
    }

    #[test]
    fn sizes_and_cuts_match_json_by_character() {
        let text: String = (0..0x800)
            .chain([0x4e2d, 0xffff, 0x1f642])
            .filter_map(char::from_u32)
            .collect();
        assert_eq!(content_bytes(&text), bytes(&json!(text)) - 2);
        for c in text.chars() {
            let c = c.to_string();
            assert_eq!(content_bytes(&c), bytes(&json!(c)) - 2, "{c:?}");
        }
        let mixed = "a\u{0}\"中🙂é\nz";
        for max in 0..=content_bytes(mixed) + 1 {
            let longest = mixed
                .char_indices()
                .map(|(at, _)| &mixed[..at])
                .chain([mixed])
                .rfind(|cut| content_bytes(cut) <= max)
                .unwrap_or_default();
            assert_eq!(prefix(mixed, max), (longest, content_bytes(longest)));
        }
    }
}
