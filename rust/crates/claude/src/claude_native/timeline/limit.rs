//! Port of `limitAgentTimelineItemContent` (agent-timeline-content.ts): keeps one replayed item
//! small enough to send and store. Budgets count UTF-16 units plus a fixed cost per node. Pure.

use serde_json::{Map, Value};

const TOOL_CALL_BUDGET: i64 = 64 * 1024;
const ITEM_BUDGET: i64 = 256 * 1024;
const NODE_COST: i64 = 8;
const MARKER_COST: i64 = 32;
/// Ids, names, paths and queries stay whole.
const SHORT_STRING: i64 = 1024;
const MAX_DEPTH: usize = 64;

/// The order the worker writes an item's own fields in. It decides which arrays run out of
/// budget first, and `serde_json::Map` may sort its keys. Fields inside tool input and output
/// keep the map's order.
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

fn units(s: &str) -> i64 {
    s.encode_utf16().count() as i64
}

fn entries(map: &Map<String, Value>, own: bool) -> Vec<(&String, &Value)> {
    let mut entries: Vec<_> = map.iter().collect();
    if own {
        let plan = map.get("detail").is_some_and(|d| d["type"] == "plan");
        entries.sort_by_key(|(key, _)| match key.as_str() {
            // A plan proposal lists its detail after its status and error.
            "detail" | "metadata" if plan => FIELDS.len() + 1,
            key => FIELDS
                .iter()
                .position(|f| *f == key)
                .unwrap_or(FIELDS.len()),
        });
    }
    entries
}

/// `(units / size).toFixed(1)`, which rounds halves up.
fn format_size(units: i64) -> String {
    let fixed = |size: i64| {
        let tenths = (units * 10 + size / 2) / size;
        format!("{}.{}", tenths / 10, tenths % 10)
    };
    match units {
        0..1024 => format!("{units} B"),
        1024..1_048_576 => format!("{} KB", fixed(1024)),
        _ => format!("{} MB", fixed(1024 * 1024)),
    }
}

fn truncated_marker(units: i64) -> String {
    format!("…[truncated {}]", format_size(units))
}

#[derive(Default)]
struct Size {
    nodes: i64,
    strings: Vec<i64>,
    too_deep: bool,
}

fn measure(value: &Value, depth: usize, size: &mut Size) {
    size.nodes += NODE_COST;
    if depth > MAX_DEPTH {
        size.too_deep = true;
        return;
    }
    match value {
        Value::String(s) => size.strings.push(units(s)),
        Value::Array(items) => items.iter().for_each(|v| measure(v, depth + 1, size)),
        Value::Object(map) => {
            for (key, child) in map {
                size.nodes += units(key);
                measure(child, depth + 1, size);
            }
        }
        _ => {}
    }
}

/// The largest length per string that keeps all strings, once cut, within `available`.
fn find_string_cap(lengths: &[i64], available: i64) -> i64 {
    let (mut low, mut high) = (0, lengths.iter().copied().max().unwrap_or(0));
    while low < high {
        let cap = (low + high + 1) / 2;
        if lengths.iter().map(|l| (*l).min(cap)).sum::<i64>() <= available {
            low = cap;
        } else {
            high = cap - 1;
        }
    }
    low
}

struct Cut {
    string_cap: i64,
    remaining: i64,
}

impl Cut {
    fn string(&self, text: &str) -> String {
        let length = units(text);
        if length <= self.string_cap {
            return text.into();
        }
        // A partial data URL is useless to every reader, so drop it whole.
        if text.starts_with("data:") {
            return truncated_marker(length);
        }
        let (mut out, mut kept) = (String::new(), 0);
        for c in text.chars() {
            if kept == self.string_cap {
                break;
            }
            kept += c.len_utf16() as i64;
            if kept > self.string_cap {
                // JavaScript keeps the first half of the pair, which Rust cannot hold.
                out.push('\u{fffd}');
                break;
            }
            out.push(c);
        }
        out + &truncated_marker(length - self.string_cap)
    }

    /// `own`: `value` is the item or its detail, whose fields the worker names.
    fn value(&mut self, value: &Value, depth: usize, own: bool) -> Value {
        self.remaining -= NODE_COST;
        if depth > MAX_DEPTH {
            return "…[truncated]".into();
        }
        match value {
            Value::String(s) => {
                let text = self.string(s);
                self.remaining -= units(&text);
                text.into()
            }
            Value::Array(items) => {
                let mut out = vec![];
                for item in items {
                    let before = self.remaining;
                    let next = self.value(item, depth + 1, false);
                    if self.remaining < 0 {
                        // Drop this and later elements. A marker would break typed arrays.
                        self.remaining = before;
                        break;
                    }
                    out.push(next);
                }
                out.into()
            }
            Value::Object(map) => {
                let mut out = Map::new();
                for (key, child) in entries(map, own) {
                    self.remaining -= units(key);
                    let own = own && depth == 0 && key == "detail";
                    out.insert(key.clone(), self.value(child, depth + 1, own));
                }
                out.into()
            }
            other => other.clone(),
        }
    }
}

/// A copy of `item` with its largest strings cut, or `None` when it fits its budget.
pub(crate) fn limit(item: &Value) -> Option<Value> {
    let budget = if item["type"] == "tool_call" {
        TOOL_CALL_BUDGET
    } else {
        ITEM_BUDGET
    };
    let mut size = Size::default();
    measure(item, 0, &mut size);
    if !size.too_deep && size.nodes + size.strings.iter().sum::<i64>() <= budget {
        return None;
    }
    // Strings get what structure leaves, but at least half the budget, less a margin for JSON
    // escaping.
    let long = size.strings.iter().filter(|l| **l > SHORT_STRING).count() as i64;
    let available = budget * 15 / 16 - size.nodes.min(budget / 2) - MARKER_COST * long;
    let mut cut = Cut {
        string_cap: find_string_cap(&size.strings, available).max(SHORT_STRING),
        remaining: budget,
    };
    Some(cut.value(item, 0, true))
}
