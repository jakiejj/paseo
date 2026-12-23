//! Task notifications as Claude Code records them: a user message, a system
//! record or a queue operation. Port of `task-notification-tool-call.ts`. Pure.

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use sha1::{Digest, Sha1};

use super::js::{trim, trimmed};

const MARKER: &str = "<task-notification>";

/// `TaskNotificationEnvelope`.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Envelope {
    pub(crate) notification_id: Option<String>,
    pub(crate) message_id: Option<String>,
    pub(crate) task_ids: Vec<String>,
    pub(crate) tool_use_id: Option<String>,
    pub(crate) status: Option<String>,
    pub(crate) summary: Option<String>,
    pub(crate) output_file: Option<String>,
    pub(crate) raw_text: Option<String>,
}

/// Port of `collectUserContentParts` and `extractUserContentText`. A block with a
/// field of another type rejects the whole content.
fn user_content_text(content: &Value) -> Option<String> {
    let mut parts = vec![];
    match content {
        Value::String(_) => parts.extend(trimmed(content)),
        Value::Array(blocks) => {
            for block in blocks {
                let block = block.as_object()?;
                for key in ["text", "input"] {
                    if let Some(value) = block.get(key) {
                        value.as_str()?;
                        parts.extend(trimmed(value));
                    }
                }
            }
        }
        _ => return None,
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// The text between each `<tag>` and the next `</tag>`, in any case.
fn tags<'a>(text: &'a str, tag: &str) -> Vec<&'a str> {
    // ASCII lower case keeps byte offsets, and `/i` without `/u` folds no other letter to ASCII.
    let lower = text.to_ascii_lowercase();
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let (mut out, mut from) = (vec![], 0);
    while let Some(i) = lower[from..].find(&open) {
        let start = from + i + open.len();
        let Some(len) = lower[start..].find(&close) else {
            break;
        };
        out.push(&text[start..start + len]);
        from = start + len + close.len();
    }
    out
}

fn non_empty(text: &str) -> Option<String> {
    Some(trim(text)).filter(|t| !t.is_empty()).map(String::from)
}

/// Port of `readTaskNotificationTagValue`.
fn tag(text: &str, tag: &str) -> Option<String> {
    tags(text, tag).first().and_then(|t| non_empty(t))
}

/// Port of `readTaskNotificationTaskIds`.
fn task_ids(raw_text: Option<&str>, structured: Option<&Value>) -> Vec<String> {
    let mut ids: Vec<String> = structured.and_then(trimmed).into_iter().collect();
    for tagged in raw_text.map(|t| tags(t, "task-id")).unwrap_or_default() {
        if let Some(id) = non_empty(tagged)
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }
    ids
}

/// Port of `parseTaskNotificationFromUserContent`.
pub(crate) fn from_user_content(
    content: &Value,
    message_id: Option<&str>,
    notification_id: Option<&str>,
) -> Option<Envelope> {
    let raw = user_content_text(content).filter(|t| t.contains(MARKER))?;
    Some(Envelope {
        notification_id: notification_id.map(String::from),
        message_id: message_id.and_then(non_empty),
        task_ids: task_ids(Some(&raw), None),
        tool_use_id: tag(&raw, "tool-use-id").or_else(|| tag(&raw, "tool_use_id")),
        status: tag(&raw, "status"),
        summary: tag(&raw, "summary"),
        output_file: tag(&raw, "output-file").or_else(|| tag(&raw, "output_file")),
        raw_text: Some(raw),
    })
}

/// `TaskNotificationHistoryRecordSchema`: a field of another type rejects the record.
fn history_record(record: &Value) -> Option<&Map<String, Value>> {
    let record = record.as_object()?;
    for key in [
        "notificationId",
        "type",
        "operation",
        "subtype",
        "uuid",
        "message_id",
        "task_id",
        "tool_use_id",
        "status",
        "summary",
        "output_file",
        "content",
    ] {
        if record.get(key).is_some_and(|v| !v.is_string()) {
            return None;
        }
    }
    if record.get("message").is_some_and(|m| !m.is_object()) {
        return None;
    }
    Some(record)
}

fn text<'a>(record: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str)
}

/// Port of `parseTaskNotificationFromSystemRecord`.
pub(crate) fn from_system_record(record: &Value) -> Option<Envelope> {
    let r = history_record(record)?;
    let kind = text(r, "type");
    let system = kind == Some("system") && text(r, "subtype") == Some("task_notification");
    let queued =
        kind == Some("queue-operation") && r.get("content").is_some_and(is_task_notification);
    if !system && !queued {
        return None;
    }
    let raw = r.get("content").and_then(trimmed);
    let field = |key: &str, names: &[&str]| {
        r.get(key).and_then(trimmed).or_else(|| {
            let raw = raw.as_deref()?;
            names.iter().find_map(|name| tag(raw, name))
        })
    };
    Some(Envelope {
        notification_id: text(r, "notificationId").map(String::from),
        message_id: r
            .get("uuid")
            .and_then(trimmed)
            .or_else(|| r.get("message_id").and_then(trimmed)),
        task_ids: task_ids(raw.as_deref(), r.get("task_id")),
        tool_use_id: field("tool_use_id", &["tool-use-id", "tool_use_id"]),
        status: field("status", &["status"]),
        summary: field("summary", &["summary"]),
        output_file: field("output_file", &["output-file", "output_file"]),
        raw_text: raw,
    })
}

/// Port of `isTaskNotificationUserContent`.
pub(crate) fn is_task_notification(content: &Value) -> bool {
    user_content_text(content).is_some_and(|t| t.contains(MARKER))
}

/// Port of `parseTaskNotificationHistoryRecord`.
pub(crate) fn from_history_record(record: &Value) -> Option<Envelope> {
    let r = history_record(record)?;
    match r.get("message") {
        Some(message) if text(r, "type") == Some("user") => from_user_content(
            &message["content"],
            text(r, "uuid").or_else(|| text(r, "message_id")),
            None,
        ),
        _ => from_system_record(record),
    }
}

/// Port of `readTaskNotificationOutcomeFromHistoryRecord`: only what Claude Code
/// itself recorded says how a task ended, not a message that quotes a notification.
pub(crate) fn outcome(record: &Value) -> Option<Envelope> {
    let r = history_record(record)?;
    match text(r, "type") {
        Some("user") if record["origin"]["kind"] != "task-notification" => return None,
        Some("queue-operation") => {
            let content = trim(text(r, "content")?);
            if !content.starts_with(MARKER) || !content.ends_with("</task-notification>") {
                return None;
            }
        }
        _ => {}
    }
    from_history_record(record)
}

/// Port of `assignTaskNotificationReplayIds`, for one transcript traversal. Queue
/// bookkeeping and delivery are separate records of one occurrence. Each source counts
/// repeated identical bodies on its own, so a second event does not merge with the first.
#[derive(Default)]
pub(crate) struct ReplayIds(HashMap<(String, String), u64>);

impl ReplayIds {
    pub(crate) fn assign(&mut self, record: &mut Value) {
        let Some(r) = history_record(record) else {
            return;
        };
        let kind = text(r, "type").unwrap_or_default();
        let envelope = if kind == "user" {
            from_user_content(&record["message"]["content"], None, None)
        } else {
            from_system_record(record)
        };
        let Some(envelope) = envelope.filter(|e| !e.task_ids.is_empty() && !kind.is_empty()) else {
            return;
        };
        let source = if kind == "queue-operation" {
            format!("queue-{}", text(r, "operation").unwrap_or("undefined"))
        } else {
            kind.into()
        };
        let signature = signature(&envelope);
        let count = self.0.entry((signature.clone(), source)).or_default();
        *count += 1;
        record["notificationId"] = json!(format!("task_notification_{signature}_{count}"));
    }
}

/// Port of `taskNotificationReplaySignature`. The rest of the body counts too: Monitor
/// events share a summary but carry different `<event>`s.
fn signature(e: &Envelope) -> String {
    let raw = e.raw_text.as_deref().unwrap_or_default();
    let raw = remove(raw, |lower| {
        ["<task-notification>", "</task-notification>"]
            .into_iter()
            .find(|t| lower.starts_with(t))
            .map(str::len)
    });
    let remainder = remove(&raw, |lower| {
        [
            "task-id",
            "tool-use-id",
            "tool_use_id",
            "status",
            "summary",
            "output-file",
            "output_file",
        ]
        .into_iter()
        .find_map(|name| {
            let body = lower
                .strip_prefix('<')?
                .strip_prefix(name)?
                .strip_prefix('>')?;
            let close = format!("</{name}>");
            let end = body.find(&close)?;
            Some(lower.len() - body.len() + end + close.len())
        })
    });
    let ids = if e.task_ids.len() > 1 {
        json!(e.task_ids)
    } else {
        json!(e.task_ids.first())
    };
    sha1(
        &json!([
            ids,
            e.tool_use_id,
            e.status,
            e.summary,
            e.output_file,
            trim(&remainder)
        ])
        .to_string(),
    )
}

/// `text.replace(pattern, "")`, where `matches` gives the length of a match at the
/// start of the lower-cased rest.
fn remove(text: &str, matches: impl Fn(&str) -> Option<usize>) -> String {
    let lower = text.to_ascii_lowercase();
    let (mut out, mut at) = (String::new(), 0);
    while let Some(i) = lower[at..].find('<') {
        out.push_str(&text[at..at + i]);
        at += i;
        match matches(&lower[at..]) {
            Some(len) => at += len,
            None => {
                out.push('<');
                at += 1;
            }
        }
    }
    out.push_str(&text[at..]);
    out
}

fn sha1(text: &str) -> String {
    Sha1::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Port of `normalizeTaskNotificationCallIdSegment`.
fn call_id_segment(segment: &str) -> Option<String> {
    let mut out = String::new();
    let mut replaced = false;
    for c in trim(segment).chars() {
        let keep = c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-');
        if keep {
            out.push(c);
        } else if !replaced {
            out.push('_');
        }
        replaced = !keep;
    }
    (!out.is_empty()).then_some(out)
}

/// Port of `buildTaskNotificationCallId`.
fn call_id(e: &Envelope) -> String {
    if let Some(id) = e.notification_id.as_ref().filter(|id| !id.is_empty()) {
        return id.clone();
    }
    let segment = e
        .message_id
        .as_deref()
        .and_then(call_id_segment)
        .or_else(|| e.task_ids.first().and_then(|id| call_id_segment(id)));
    if let Some(segment) = segment {
        return format!("task_notification_{segment}");
    }
    let seed: Vec<&str> = [&e.status, &e.summary, &e.output_file, &e.raw_text]
        .into_iter()
        .flatten()
        .map(String::as_str)
        .collect();
    let seed = seed.join("|");
    let digest = sha1(if seed.is_empty() {
        "task_notification"
    } else {
        &seed
    });
    format!("task_notification_{}", &digest[..12])
}

/// Port of `toTaskNotificationToolCall`: the notification's row in the conversation.
pub(crate) fn tool_call(e: &Envelope) -> Value {
    let status = e.status.as_deref().map(str::to_lowercase);
    let label = match (&e.summary, &status) {
        (Some(summary), _) => summary.clone(),
        (None, Some(status)) => format!("Background task {status}"),
        (None, None) => "Background task notification".into(),
    };
    let mut detail = json!({"type": "plain_text", "label": label, "icon": "wrench"});
    if let Some(text) = e.raw_text.as_ref().or(e.summary.as_ref()) {
        detail["text"] = json!(text);
    }
    let mut metadata = json!({"synthetic": true, "source": "claude_task_notification"});
    for (key, value) in [
        ("taskId", e.task_ids.first()),
        ("toolUseId", e.tool_use_id.as_ref()),
        ("status", e.status.as_ref()),
        ("outputFile", e.output_file.as_ref()),
    ] {
        if let Some(value) = value.filter(|v| !v.is_empty()) {
            metadata[key] = json!(value);
        }
    }
    let (status, error) = match status.as_deref() {
        Some("failed" | "error") => (
            "failed",
            json!({"message": e.summary.as_deref().unwrap_or("Background task failed")}),
        ),
        Some("canceled" | "cancelled") => ("canceled", Value::Null),
        _ => ("completed", Value::Null),
    };
    json!({
        "type": "tool_call",
        "callId": call_id(e),
        "name": "task_notification",
        "detail": detail,
        "metadata": metadata,
        "status": status,
        "error": error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = "<task-notification>\n<task-id>a1</task-id>\n<tool-use-id>t1</tool-use-id>\n<status>completed</status>\n<summary>Agent \"x\" finished</summary>\n</task-notification>";

    #[test]
    fn only_claude_codes_own_record_is_an_outcome() {
        let mut user = json!({"type": "user", "message": {"content": BODY}});
        assert_eq!(outcome(&user), None);
        user["origin"] = json!({"kind": "task-notification"});
        let e = outcome(&user).unwrap();
        assert_eq!(e.task_ids, ["a1"]);
        assert_eq!(e.tool_use_id.as_deref(), Some("t1"));
        assert_eq!(e.status.as_deref(), Some("completed"));
        let queued = |content: String| json!({"type": "queue-operation", "operation": "enqueue", "content": content});
        assert!(outcome(&queued(BODY.into())).is_some());
        assert_eq!(outcome(&queued(format!("see {BODY}"))), None);
    }

    #[test]
    fn a_repeated_notification_keeps_its_own_id() {
        let mut ids = ReplayIds::default();
        let mut id = |mut record: Value| {
            ids.assign(&mut record);
            tool_call(&from_history_record_with_id(&record))["callId"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let user = json!({"type": "user", "uuid": "u1", "message": {"content": BODY}});
        let queued = json!({"type": "queue-operation", "operation": "enqueue", "content": BODY});
        let first = id(user.clone());
        assert_eq!(first, id(queued));
        assert_ne!(first, id(user));
    }

    fn from_history_record_with_id(record: &Value) -> Envelope {
        Envelope {
            notification_id: record["notificationId"].as_str().map(String::from),
            ..from_history_record(record).unwrap()
        }
    }
}
