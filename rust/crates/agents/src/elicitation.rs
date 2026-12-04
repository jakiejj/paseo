//! ACP form elicitations (`elicitation/create`) shown as question permission
//! items. claude-agent-acp asks AskUserQuestion this way (fields
//! `question_<n>` plus a free-text `question_<n>_custom`), codex-acp asks its
//! user-input questions this way (fields named by question id plus a
//! `<id>_note` free-text field). Any other form whose fields are all strings,
//! single selects or multi selects is shown the same way; forms with other
//! field types, or larger than the caps below, are not supported.

use std::collections::{BTreeMap, HashSet};

use serde::de::{Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::{Map, Value, json};

/// The options of the question item: answer with `answers`, or skip.
pub const SUBMIT: &str = "submit";
pub const DISMISS: &str = "dismiss";

/// Where [`property_order`] leaves the form's field order in the params.
pub const ORDER_KEY: &str = "_paseo_property_order";

/// Caps on a form Paseo shows: questions, schema properties, options per
/// question, and bytes per string (field names, titles, labels, message).
const MAX_QUESTIONS: usize = 20;
const MAX_PROPERTIES: usize = 2 * MAX_QUESTIONS;
const MAX_OPTIONS: usize = 100;
const MAX_TEXT: usize = 4096;
/// Bytes per answer.
pub const MAX_ANSWER: usize = 8192;

#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    /// What the form shows (the option's `title`).
    pub label: String,
    /// What goes in the reply (the option's `const`).
    pub value: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Question {
    /// The form field the answer goes in.
    pub field: String,
    /// The free-text field for an answer that is not an option.
    pub custom_field: Option<String>,
    pub question: String,
    pub header: Option<String>,
    pub options: Vec<Choice>,
    pub multi_select: bool,
}

/// The keys of `params.requestedSchema.properties` in the order the agent
/// sent them, from the raw `elicitation/create` message (`serde_json::Value`
/// sorts object keys). `None` when the line has no such object.
pub fn property_order(line: &str) -> Option<Vec<String>> {
    #[derive(serde::Deserialize)]
    struct Msg {
        params: Params,
    }
    #[derive(serde::Deserialize)]
    struct Params {
        #[serde(rename = "requestedSchema")]
        schema: Schema,
    }
    #[derive(serde::Deserialize)]
    struct Schema {
        properties: Keys,
    }
    struct Keys(Vec<String>);
    impl<'de> serde::Deserialize<'de> for Keys {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = Keys;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("an object")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Keys, A::Error> {
                    let mut keys = vec![];
                    while let Some((k, IgnoredAny)) = m.next_entry::<String, IgnoredAny>()? {
                        keys.push(k);
                    }
                    Ok(Keys(keys))
                }
            }
            d.deserialize_map(V)
        }
    }
    let msg: Msg = serde_json::from_str(line).ok()?;
    Some(msg.params.schema.properties.0)
}

fn long(s: &str) -> bool {
    s.len() > MAX_TEXT
}

/// The questions of a form request (`elicitation/create` params), or `None`
/// when it is not a form Paseo can show. `tool_input` is the asking tool
/// call's input: AskUserQuestion's `questions` there carry the full question
/// text and header, and their order.
pub fn parse(params: &Value, tool_input: Option<&Value>) -> Option<Vec<Question>> {
    if params.get("mode").and_then(Value::as_str).unwrap_or("form") != "form" {
        return None;
    }
    let props = params["requestedSchema"]["properties"].as_object()?;
    if props.is_empty() || props.len() > MAX_PROPERTIES || props.keys().any(|k| long(k)) {
        return None;
    }
    let message = params["message"].as_str().filter(|m| !m.is_empty());
    if message.is_some_and(long) {
        return None;
    }

    // Free-text companions of a select field.
    let mut custom: BTreeMap<String, String> = BTreeMap::new();
    for (key, p) in props {
        let codex = &p["_meta"]["codex"];
        let base = match codex["questionId"].as_str() {
            Some(q) if codex["role"] == "user_note" => Some(q.to_string()),
            _ => ["_custom", "_note"]
                .iter()
                .find_map(|s| key.strip_suffix(s))
                .map(String::from),
        };
        if let Some(base) = base
            && base != *key
            && props.get(&base).is_some_and(|b| !select(b).0.is_empty())
            && p["type"] == "string"
            && !custom.values().any(|b| *b == base)
        {
            custom.insert(key.clone(), base);
        }
    }
    // The agent's order; `question_10` after `question_9` when every field
    // is numbered (the order may be unknown).
    let mut keys: Vec<&String> = props.keys().filter(|k| !custom.contains_key(*k)).collect();
    if keys.iter().all(|k| numbered(k).is_some()) {
        keys.sort_by_key(|k| numbered(k));
    } else if let Some(order) = params[ORDER_KEY].as_array() {
        let rank = |k: &String| order.iter().position(|o| o == k.as_str());
        keys.sort_by_key(|k| (rank(k).is_none(), rank(k)));
    }
    if keys.len() > MAX_QUESTIONS {
        return None;
    }

    // AskUserQuestion's own questions, matched to fields by id or index.
    let tool: Vec<&Value> = tool_input
        .and_then(|i| i["questions"].as_array())
        .map(|q| q.iter().collect())
        .unwrap_or_default();
    let mut from_tool: Vec<(&String, Option<&Value>)> = keys.iter().map(|k| (*k, None)).collect();
    if tool.len() == keys.len() {
        let mut ordered = vec![];
        for (i, q) in tool.iter().enumerate() {
            let id = q["id"].as_str().map(String::from);
            let key = id
                .filter(|id| props.contains_key(id))
                .unwrap_or_else(|| format!("question_{i}"));
            match keys.iter().find(|k| ***k == key) {
                Some(k) => ordered.push((*k, Some(*q))),
                None => break,
            }
        }
        if ordered.len() == keys.len() {
            from_tool = ordered;
        }
    }

    let single = keys.len() == 1;
    let questions = from_tool
        .into_iter()
        .map(|(key, tool_q)| {
            let p = &props[key];
            let (options, multi_select) = select(p);
            let free = options.is_empty();
            if free && p["type"] != "string" {
                return None;
            }
            let custom_field = custom
                .iter()
                .find(|(_, b)| *b == key)
                .map(|(c, _)| c.clone());
            let title = str_of(&p["title"]);
            let description = str_of(&p["description"]);
            // claude-agent-acp titles a field with the header and describes
            // it with the question (none for a lone question: the message).
            let claude = custom_field
                .as_ref()
                .is_some_and(|c| c.ends_with("_custom"));
            let (title, description) = if claude {
                (
                    description.or_else(|| message.filter(|_| single).map(String::from)),
                    title,
                )
            } else {
                (title, description)
            };
            let (question, header) = match tool_q.and_then(|q| str_of(&q["question"])) {
                Some(q) => (q, tool_q.and_then(|t| str_of(&t["header"]))),
                None => match (title, description) {
                    (Some(t), d) => (t, d),
                    (None, Some(d)) => (d, None),
                    (None, None) => (
                        message
                            .filter(|_| single)
                            .unwrap_or(key.as_str())
                            .to_string(),
                        None,
                    ),
                },
            };
            Some(Question {
                field: key.clone(),
                custom_field,
                question,
                header,
                options,
                multi_select,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let too_big = |q: &Question| {
        q.options.len() > MAX_OPTIONS
            || long(&q.question)
            || q.header.as_deref().is_some_and(long)
            || q.options.iter().any(|o| {
                long(&o.label) || long(&o.value) || o.description.as_deref().is_some_and(long)
            })
    };
    (!questions.iter().any(too_big)).then_some(questions)
}

/// The options of a select field and whether it is a multi select; no
/// options for a plain string field (or an unsupported one). Each option is
/// labelled by its title (`enumNames` for a legacy enum), or by its value
/// when titles are missing or two options share one.
fn select(p: &Value) -> (Vec<Choice>, bool) {
    let multi = p["type"] == "array";
    let src = if multi { &p["items"] } else { p };
    let mut out = vec![];
    for key in ["oneOf", "anyOf"] {
        for o in src[key].as_array().into_iter().flatten() {
            if let Some(value) = o["const"].as_str() {
                out.push(Choice {
                    label: str_of(&o["title"]).unwrap_or_else(|| value.to_string()),
                    value: value.to_string(),
                    description: str_of(&o["description"]),
                });
            }
        }
    }
    let names = src["enumNames"].as_array();
    for (i, e) in src["enum"].as_array().into_iter().flatten().enumerate() {
        if let Some(value) = e.as_str() {
            let name = names.and_then(|n| n.get(i)).and_then(str_of);
            out.push(Choice {
                label: name.unwrap_or_else(|| value.to_string()),
                value: value.to_string(),
                description: None,
            });
        }
    }
    let mut seen = HashSet::new();
    if !out.iter().all(|c| seen.insert(c.label.clone())) {
        for c in &mut out {
            c.label = c.value.clone();
        }
    }
    (out, multi)
}

fn str_of(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(String::from)
}

/// `Some(n)` for `question_<n>`.
fn numbered(key: &str) -> Option<u64> {
    key.strip_prefix("question_")
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))?
        .parse()
        .ok()
}

/// The questions as the item's `detail.questions`: `[{field, question,
/// header?, options:[{label, description?}], multi_select, allow_other}]`.
pub fn detail_questions(questions: &[Question]) -> Vec<Value> {
    questions
        .iter()
        .map(|q| {
            let options: Vec<Value> = q
                .options
                .iter()
                .map(|c| match &c.description {
                    Some(d) => json!({"label": c.label, "description": d}),
                    None => json!({"label": c.label}),
                })
                .collect();
            let mut v = json!({
                "field": q.field,
                "question": q.question,
                "options": options,
                "multi_select": q.multi_select,
                "allow_other": q.custom_field.is_some() || q.options.is_empty(),
            });
            if let Some(h) = &q.header {
                v["header"] = json!(h);
            }
            v
        })
        .collect()
}

/// Where the answers go, aligned with [`detail_questions`]: `[{field,
/// custom_field?, values?}]`, `values` being the options' reply values
/// when one differs from its label.
pub fn fields(questions: &[Question]) -> Vec<Value> {
    questions
        .iter()
        .map(|q| {
            let mut v = json!({"field": q.field});
            if let Some(c) = &q.custom_field {
                v["custom_field"] = json!(c);
            }
            if q.options.iter().any(|c| c.label != c.value) {
                v["values"] = json!(q.options.iter().map(|c| &c.value).collect::<Vec<_>>());
            }
            v
        })
        .collect()
}

/// The position of the question `key` names: its field name, question text
/// or header, in that order of preference.
fn question_index(questions: &[Value], fields: &[Value], key: &str) -> Option<usize> {
    fields
        .iter()
        .position(|f| f["field"] == key)
        .or_else(|| questions.iter().position(|q| q["question"] == key))
        .or_else(|| questions.iter().position(|q| q["header"] == key))
}

/// The answers of a question item's `data`, one per question in order:
/// the trimmed text answered (keyed as `accept_content` takes them), `None`
/// when left blank.
pub fn answer_list(data: &Value, answers: &BTreeMap<String, String>) -> Vec<Option<String>> {
    let questions = data["detail"]["questions"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let fields = data["fields"].as_array().map_or(&[][..], Vec::as_slice);
    let mut out = vec![None; questions.len()];
    for (key, text) in answers {
        let text = text.trim();
        if let Some(slot) = question_index(questions, fields, key).and_then(|i| out.get_mut(i))
            && !text.is_empty()
        {
            *slot = Some(text.to_string());
        }
    }
    out
}

/// The `content` of an `accept` reply from a question item's `data` and the
/// answers keyed by field name, question text or header (in that order of
/// preference). A select answer that is not an option goes in the free-text
/// field. A multi-select answer is the chosen labels joined with `", "`,
/// then any free text (as the app's question form sends it): the leading
/// parts that are labels are picks (a label may itself contain `", "`, the
/// longest match wins) and the rest is free text. Free text that starts
/// with `"<label>, "` reads as that pick plus the rest; nothing in the
/// joined string can tell the two apart.
pub fn accept_content(data: &Value, answers: &BTreeMap<String, String>) -> Result<Value, String> {
    let questions = data["detail"]["questions"].as_array();
    let fields = data["fields"].as_array();
    let (Some(questions), Some(fields)) = (questions, fields) else {
        return Err("this permission is not a question".into());
    };
    if answers.len() > questions.len() {
        return Err("more answers than questions".into());
    }
    let mut content = Map::new();
    let mut seen = HashSet::new();
    for (key, text) in answers {
        if text.len() > MAX_ANSWER {
            return Err(format!("the answer to {key:?} is too long"));
        }
        let i =
            question_index(questions, fields, key).ok_or_else(|| format!("no question {key:?}"))?;
        if !seen.insert(i) {
            return Err(format!("question {key:?} answered twice"));
        }
        let (Some(q), Some(field)) = (
            questions.get(i),
            fields.get(i).and_then(|f| f["field"].as_str()),
        ) else {
            return Err("this permission is not a question".into());
        };
        let custom = fields[i]["custom_field"].as_str();
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let labels: Vec<&str> = q["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| o["label"].as_str())
            .collect();
        let values = fields[i]["values"].as_array();
        let value_of = |label: &str| -> Value {
            let at = labels.iter().position(|l| *l == label);
            at.and_then(|at| values.and_then(|v| v.get(at)).cloned())
                .unwrap_or_else(|| json!(label))
        };
        let mut put_custom = |t: String| match custom {
            Some(c) => {
                content.insert(c.to_string(), json!(t));
                Ok(())
            }
            None => Err(format!("{t:?} is not an option of {key:?}")),
        };
        if q["multi_select"] == true {
            let (picks, rest) = split_picks(text, &labels);
            if let Some(rest) = rest {
                put_custom(rest)?;
            }
            if !picks.is_empty() {
                let picks: Vec<Value> = picks.into_iter().map(value_of).collect();
                content.insert(field.to_string(), Value::Array(picks));
            }
        } else if labels.is_empty() {
            content.insert(field.to_string(), json!(text));
        } else if labels.contains(&text) {
            content.insert(field.to_string(), value_of(text));
        } else {
            put_custom(text.to_string())?;
        }
    }
    Ok(Value::Object(content))
}

/// Split `"A, B, typed text"` into the leading option labels and the free
/// text after them. A label may itself contain `", "`: the longest run of
/// parts that is a label wins.
fn split_picks<'a>(text: &str, labels: &[&'a str]) -> (Vec<&'a str>, Option<String>) {
    if let Some(l) = labels.iter().find(|l| **l == text) {
        return (vec![l], None);
    }
    let parts: Vec<&str> = text.split(", ").collect();
    // No label spans more parts than this.
    let span = labels
        .iter()
        .map(|l| l.matches(", ").count() + 1)
        .max()
        .unwrap_or(0);
    let mut picks = vec![];
    let mut i = 0;
    while i < parts.len() {
        let hit = (i + 1..=parts.len().min(i + span)).rev().find_map(|j| {
            let joined = parts[i..j].join(", ");
            labels.iter().find(|l| **l == joined).map(|l| (j, *l))
        });
        let Some((j, l)) = hit else { break };
        if !picks.contains(&l) {
            picks.push(l);
        }
        i = j;
    }
    let rest = (i < parts.len()).then(|| parts[i..].join(", "));
    (picks, rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claude_params() -> Value {
        json!({"mode": "form", "sessionId": "s", "toolCallId": "q1", "message": "Please answer the following questions.",
        "requestedSchema": {"type": "object", "properties": {
            "question_0": {"type": "string", "title": "Path", "description": "Which path?",
                "oneOf": [{"const": "Narrow", "title": "Narrow", "description": "One file"}, {"const": "Wide", "title": "Wide"}]},
            "question_0_custom": {"type": "string", "title": "Other"},
            "question_1": {"type": "array", "title": "Langs", "description": "Which languages?",
                "items": {"anyOf": [{"const": "Rust", "title": "Rust"}, {"const": "Go, mostly", "title": "Go, mostly"}]}},
            "question_1_custom": {"type": "string", "title": "Other"},
        }}})
    }

    fn data_of(qs: &[Question]) -> Value {
        json!({"detail": {"questions": detail_questions(qs)}, "fields": fields(qs)})
    }

    fn answers(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn claude_form_uses_the_tool_questions() -> Result<(), String> {
        let tool = json!({"questions": [
            {"question": "Which path?", "header": "Path", "options": [], "multiSelect": false},
            {"question": "Which languages?", "header": "Langs", "options": [], "multiSelect": true},
        ]});
        let qs = parse(&claude_params(), Some(&tool)).ok_or("no form")?;
        assert_eq!(qs.len(), 2);
        assert_eq!(qs[0].question, "Which path?");
        assert_eq!(qs[0].header.as_deref(), Some("Path"));
        assert_eq!(qs[0].custom_field.as_deref(), Some("question_0_custom"));
        assert!(qs[1].multi_select);
        let d = detail_questions(&qs);
        assert_eq!(
            d[0]["options"][0],
            json!({"label": "Narrow", "description": "One file"})
        );
        assert_eq!(d[0]["allow_other"], true);
        assert_eq!(d[0]["field"], "question_0");

        let data = data_of(&qs);
        let both = answers(&[("Which path?", "Wide"), ("Langs", "Rust, Go, mostly, Zig")]);
        assert_eq!(
            accept_content(&data, &both)?,
            json!({"question_0": "Wide", "question_1": ["Rust", "Go, mostly"], "question_1_custom": "Zig"})
        );
        let typed = answers(&[("Which path?", "Neither")]);
        assert_eq!(
            accept_content(&data, &typed)?,
            json!({"question_0_custom": "Neither"})
        );
        // Keyed by field name.
        let by_field = answers(&[("question_0", "Narrow")]);
        assert_eq!(
            accept_content(&data, &by_field)?,
            json!({"question_0": "Narrow"})
        );
        let unknown = answers(&[("Nope?", "x")]);
        assert!(accept_content(&data, &unknown).is_err());
        let twice = answers(&[("question_0", "Wide"), ("Path", "Wide")]);
        assert!(accept_content(&data, &twice).is_err());
        // In question order, whichever way each is keyed.
        let mixed = answers(&[("Langs", " Rust, Go "), ("question_0", "Narrow")]);
        assert_eq!(
            answer_list(&data, &mixed),
            vec![Some("Narrow".into()), Some("Rust, Go".into())]
        );
        let blank = answers(&[("Which path?", "  ")]);
        assert_eq!(answer_list(&data, &blank), vec![None, None]);
        Ok(())
    }

    #[test]
    fn claude_form_without_tool_input_reads_header_and_question() -> Result<(), String> {
        let qs = parse(&claude_params(), None).ok_or("no form")?;
        assert_eq!(qs[0].question, "Which path?");
        assert_eq!(qs[0].header.as_deref(), Some("Path"));
        // A lone question's text is the message.
        let one = json!({"mode": "form", "message": "Which path?", "requestedSchema": {"properties": {
            "question_0": {"type": "string", "title": "Path", "oneOf": [{"const": "A", "title": "A"}]},
            "question_0_custom": {"type": "string", "title": "Other"}}}});
        let qs = parse(&one, None).ok_or("no form")?;
        assert_eq!(qs[0].question, "Which path?");
        assert_eq!(qs[0].header.as_deref(), Some("Path"));
        Ok(())
    }

    #[test]
    fn codex_form_keeps_the_agent_order() -> Result<(), String> {
        let line = r#"{"jsonrpc":"2.0","id":3,"method":"elicitation/create","params":{"mode":"form",
            "message":"Codex needs your input to continue.",
            "requestedSchema":{"type":"object","required":["q_b","q_a"],"properties":{
            "q_b":{"type":"string","title":"Pick a color","description":"Color",
                "oneOf":[{"const":"Red","title":"Red"},{"const":"None of the above","title":"None of the above"}]},
            "q_b_note":{"type":"string","title":"Additional answer or note",
                "_meta":{"codex":{"questionId":"q_b","role":"user_note"}}},
            "q_a":{"type":"string","title":"Your name"}}}}}"#;
        let order = property_order(line).ok_or("no order")?;
        assert_eq!(order, vec!["q_b", "q_b_note", "q_a"]);
        let msg: Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
        let mut params = msg["params"].clone();
        params[ORDER_KEY] = json!(order);
        let qs = parse(&params, None).ok_or("no form")?;
        assert_eq!(qs.len(), 2);
        assert_eq!(qs[0].question, "Pick a color");
        assert_eq!(qs[0].header.as_deref(), Some("Color"));
        assert_eq!(qs[0].custom_field.as_deref(), Some("q_b_note"));
        assert_eq!(qs[1].field, "q_a");
        assert!(qs[1].options.is_empty());
        let a = answers(&[("Your name", "Mo"), ("Pick a color", "Teal")]);
        assert_eq!(
            accept_content(&data_of(&qs), &a)?,
            json!({"q_a": "Mo", "q_b_note": "Teal"})
        );
        // Without the order the keys sort.
        params[ORDER_KEY] = Value::Null;
        assert_eq!(parse(&params, None).ok_or("no form")?[0].field, "q_a");
        Ok(())
    }

    #[test]
    fn numbered_fields_sort_naturally() -> Result<(), String> {
        let mut props = Map::new();
        for n in [10, 2, 1] {
            props.insert(
                format!("question_{n}"),
                json!({"type": "string", "title": format!("Q{n}")}),
            );
        }
        let mut params = json!({"mode": "form", "requestedSchema": {"properties": props}});
        params[ORDER_KEY] = json!(["question_10", "question_2", "question_1"]);
        let qs = parse(&params, None).ok_or("no form")?;
        let order: Vec<&str> = qs.iter().map(|q| q.field.as_str()).collect();
        assert_eq!(order, vec!["question_1", "question_2", "question_10"]);
        Ok(())
    }

    #[test]
    fn options_show_titles_and_reply_with_values() -> Result<(), String> {
        let params = json!({"mode": "form", "requestedSchema": {"properties": {
            "size": {"type": "string", "title": "Size",
                "oneOf": [{"const": "s", "title": "Small"}, {"const": "l", "title": "Large"}]},
            "tags": {"type": "array", "title": "Tags",
                "items": {"anyOf": [{"const": "a", "title": "Alpha"}, {"const": "b", "title": "Beta"}]}},
            "legacy": {"type": "string", "title": "Legacy", "enum": ["x", "y"], "enumNames": ["Ex", "Why"]},
            "clash": {"type": "string", "title": "Clash",
                "oneOf": [{"const": "1", "title": "Same"}, {"const": "2", "title": "Same"}]},
        }}});
        let qs = parse(&params, None).ok_or("no form")?;
        let labels = |f: &str| -> Vec<String> {
            let q = qs.iter().find(|q| q.field == f);
            q.map(|q| q.options.iter().map(|c| c.label.clone()).collect())
                .unwrap_or_default()
        };
        assert_eq!(labels("size"), vec!["Small", "Large"]);
        assert_eq!(labels("legacy"), vec!["Ex", "Why"]);
        assert_eq!(labels("clash"), vec!["1", "2"]);
        let a = answers(&[
            ("Size", "Large"),
            ("Tags", "Beta, Alpha"),
            ("Legacy", "Why"),
            ("Clash", "2"),
        ]);
        assert_eq!(
            accept_content(&data_of(&qs), &a)?,
            json!({"size": "l", "tags": ["b", "a"], "legacy": "y", "clash": "2"})
        );
        Ok(())
    }

    #[test]
    fn multi_select_free_text_after_the_picks() -> Result<(), String> {
        let qs = parse(&claude_params(), None).ok_or("no form")?;
        let data = data_of(&qs);
        let cases = [
            // Free text that mentions a label stays free text.
            (
                "Zig, then Rust",
                json!({"question_1_custom": "Zig, then Rust"}),
            ),
            (
                "Rust, Zig, Rust",
                json!({"question_1": ["Rust"], "question_1_custom": "Zig, Rust"}),
            ),
            ("Go, mostly", json!({"question_1": ["Go, mostly"]})),
            ("Go, rarely", json!({"question_1_custom": "Go, rarely"})),
        ];
        for (text, want) in cases {
            let got = accept_content(&data, &answers(&[("question_1", text)]))?;
            assert_eq!(got, want, "{text}");
        }
        Ok(())
    }

    #[test]
    fn duplicate_question_texts_answer_by_field() -> Result<(), String> {
        let params = json!({"mode": "form", "requestedSchema": {"properties": {
            "a": {"type": "string", "title": "Why?"},
            "b": {"type": "string", "title": "Why?"},
        }}});
        let qs = parse(&params, None).ok_or("no form")?;
        let a = answers(&[("a", "one"), ("b", "two")]);
        assert_eq!(
            accept_content(&data_of(&qs), &a)?,
            json!({"a": "one", "b": "two"})
        );
        Ok(())
    }

    #[test]
    fn oversized_forms_and_answers() -> Result<(), String> {
        let many = |n: usize| -> Value {
            let props: Map<String, Value> = (0..n)
                .map(|i| (format!("f{i}"), json!({"type": "string"})))
                .collect();
            json!({"mode": "form", "requestedSchema": {"properties": props}})
        };
        assert!(parse(&many(MAX_QUESTIONS), None).is_some());
        assert_eq!(parse(&many(MAX_QUESTIONS + 1), None), None);
        let options: Vec<Value> = (0..=MAX_OPTIONS).map(|i| json!(format!("o{i}"))).collect();
        let wide = json!({"mode": "form", "requestedSchema": {"properties": {
            "c": {"type": "string", "enum": options}}}});
        assert_eq!(parse(&wide, None), None);
        let long_title = json!({"mode": "form", "requestedSchema": {"properties": {
            "c": {"type": "string", "title": "x".repeat(MAX_TEXT + 1)}}}});
        assert_eq!(parse(&long_title, None), None);

        let qs = parse(&many(2), None).ok_or("no form")?;
        let data = data_of(&qs);
        let huge = "x".repeat(MAX_ANSWER + 1);
        assert!(accept_content(&data, &answers(&[("f0", &huge)])).is_err());
        let extra = answers(&[("f0", "a"), ("f1", "b"), ("f2", "c")]);
        assert!(accept_content(&data, &extra).is_err());
        Ok(())
    }

    #[test]
    fn unsupported_forms() -> Result<(), String> {
        let number = json!({"mode": "form", "requestedSchema": {"type": "object", "properties": {
            "n": {"type": "number"}}}});
        assert_eq!(parse(&number, None), None);
        let url = json!({"mode": "url", "url": "https://example.com"});
        assert_eq!(parse(&url, None), None);
        let no_custom = json!({"mode": "form", "requestedSchema": {"type": "object", "properties": {
            "c": {"type": "string", "enum": ["a", "b"]}}}});
        let qs = parse(&no_custom, None).ok_or("no form")?;
        let typed = answers(&[("c", "z")]);
        assert!(accept_content(&data_of(&qs), &typed).is_err());
        Ok(())
    }
}
