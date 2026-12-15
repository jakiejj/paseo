//! Codex can announce one completion as both a thread notification and an
//! item, in either order. Only opposite kinds of completion pair up.
use paseo_core::ids::new_id;
use serde_json::{Value, json};

#[derive(Default)]
pub(super) struct Compactions {
    pending: Vec<(Option<String>, String)>,
    notifications: usize,
    completions: usize,
}

fn update(id: &str, started: bool) -> Value {
    json!({"sessionUpdate":if started{"tool_call"}else{"tool_call_update"},"toolCallId":id,
    "title":"Compact conversation","kind":"other","status":if started{"in_progress"}else{"completed"}})
}

impl Compactions {
    pub(super) fn observe(&mut self, method: &str, p: &Value) -> Option<Vec<Value>> {
        let item = &p["item"];
        let compact = matches!(
            item["type"].as_str(),
            Some("contextCompaction" | "ContextCompaction")
        );
        let id = item["id"].as_str();
        match method {
            "item/started" if compact => {
                if id.is_some() && self.pending.iter().any(|(key, _)| key.as_deref() == id) {
                    return Some(vec![]);
                }
                let call = new_id("compact");
                self.pending.push((id.map(str::to_owned), call.clone()));
                Some(vec![update(&call, true)])
            }
            "item/completed" if compact => {
                let index = self
                    .pending
                    .iter()
                    .position(|(key, _)| id.is_none() || id == key.as_deref())
                    .or_else(|| {
                        self.pending
                            .iter()
                            .all(|(k, _)| k.is_none())
                            .then_some(0)
                            .filter(|_| !self.pending.is_empty())
                    });
                if index.is_none() && !self.pending.is_empty() {
                    return Some(vec![]);
                }
                if self.notifications > 0 {
                    self.notifications -= 1;
                    return Some(vec![]);
                }
                self.completions += 1;
                let call = index
                    .map(|i| self.pending.remove(i).1)
                    .unwrap_or_else(|| new_id("compact"));
                Some(vec![update(&call, false)])
            }
            "thread/compacted" => {
                if self.completions > 0 {
                    self.completions -= 1;
                    return Some(vec![]);
                }
                self.notifications += 1;
                let call = if self.pending.is_empty() {
                    new_id("compact")
                } else {
                    self.pending.remove(0).1
                };
                Some(vec![update(&call, false)])
            }
            _ => None,
        }
    }

    pub(super) fn finish(&mut self) -> Vec<Value> {
        self.notifications = 0;
        self.completions = 0;
        self.pending
            .drain(..)
            .map(|(_, call)| update(&call, false))
            .collect()
    }
}
