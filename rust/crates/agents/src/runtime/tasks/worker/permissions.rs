//! Shadow of the Claude SDK worker's permission decisions: providers/claude/agent.ts
//! (`handlePermissionRequest`, `respondToPermission`, `bypassApprovesAsk`) and
//! rs-worker-permissions.ts (the ACP prompt and the reply's mapping). TypeScript stays
//! authoritative; the worker's recorder (rs-permission-shadow.ts) sends each decision with its
//! input, and this module recomputes and counts how they compared. Nothing here changes what
//! the session does.
//!
//! An `ask` frame is one SDK `canUseTool` call: bypass approved it, or the Claude session made
//! a Paseo permission request and the worker an ACP prompt from it (`session/request_permission`
//! or a form `elicitation/create`). An `answer` frame is the user's ACP reply, the worker's
//! response from it, and the SDK result the session returned. `retained` is whether a command
//! this session granted for itself covers the ask: Claude Code keeps that rule, so a retained
//! ask that still reaches the worker means it did not.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::super::PermissionComparison;

#[derive(Deserialize)]
struct Frame {
    input: Input,
    expected: Value,
}

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum Input {
    Ask {
        /// The Paseo request id; none when bypass approved the ask.
        id: Option<String>,
        mode: Option<String>,
        plan_resume_mode: Option<String>,
        tool_name: String,
        input: Value,
        #[serde(default)]
        options: Map<String, Value>,
        #[serde(default)]
        mcp_server_names: Vec<String>,
    },
    Answer {
        id: String,
        plan_resume_mode: Option<String>,
        /// The ACP reply; none when the worker could not show the prompt.
        result: Option<Value>,
    },
}

/// What the worker showed for a request, kept until its answer.
enum Prompt {
    /// The ACP request failed (a malformed question): the worker denies.
    Failed,
    Questions(Vec<Question>),
    Tool {
        actions: Vec<Value>,
        grant: Option<Value>,
    },
}

struct Question {
    question: String,
    field: String,
}

struct Pending {
    request: Value,
    prompt: Prompt,
}

/// Per worker session: the pending requests, the commands granted for the session, and the
/// counts.
#[derive(Default)]
pub(super) struct Shadow {
    pending: HashMap<String, Pending>,
    granted: HashSet<String>,
    counts: PermissionComparison,
}

impl Shadow {
    pub(super) fn compare(&mut self, update: &Value) {
        let Ok(frame) = Frame::deserialize(update) else {
            self.counts.invalid += 1;
            tracing::warn!("invalid Claude permission frame");
            return;
        };
        let Some(actual) = self.apply(frame.input) else {
            self.counts.invalid += 1;
            tracing::warn!("Claude permission answer for an unknown request");
            return;
        };
        let expected = frame.expected;
        let counts = &mut self.counts;
        counts.compared += 1;
        let differs: Vec<&str> = actual
            .iter()
            .filter(|(k, v)| expected.get(k.as_str()) != Some(v))
            .map(|(k, _)| k.as_str())
            .chain(
                expected
                    .as_object()
                    .into_iter()
                    .flat_map(|e| e.keys())
                    .filter(|k| !actual.contains_key(k.as_str()))
                    .map(String::as_str),
            )
            .collect();
        if differs.is_empty() {
            counts.matched += 1;
            tracing::debug!("Claude permission: Rust matched TypeScript");
            return;
        }
        counts.mismatched += 1;
        for field in &differs {
            match *field {
                "bypass" => counts.bypass_mismatches += 1,
                "retained" => counts.retention_mismatches += 1,
                "request" => counts.request_mismatches += 1,
                "prompt" => counts.prompt_mismatches += 1,
                "response" => counts.response_mismatches += 1,
                "outcome" => counts.outcome_mismatches += 1,
                _ => {}
            }
        }
        // Field names only: the values carry commands, questions and answers.
        tracing::warn!(
            fields = ?differs,
            "Claude permission: Rust and TypeScript disagree"
        );
    }

    pub(super) fn counts(&self) -> PermissionComparison {
        self.counts.clone()
    }

    /// Rust's decision for one frame, in the shape of its `expected`; `None` for an answer to a
    /// request this session never saw.
    fn apply(&mut self, input: Input) -> Option<Map<String, Value>> {
        let mut out = Map::new();
        match input {
            Input::Ask {
                id,
                mode,
                plan_resume_mode,
                tool_name,
                input,
                options,
                mcp_server_names,
            } => {
                let retained = tool_name == "Bash"
                    && input["command"]
                        .as_str()
                        .is_some_and(|c| self.granted.contains(c));
                out.insert("retained".into(), json!(retained));
                let bypass = mode.as_deref() == Some("bypassPermissions")
                    && bypass_approves(&tool_name, &options);
                out.insert("bypass".into(), json!(bypass));
                if bypass {
                    return Some(out);
                }
                let ask = Ask {
                    id: id.unwrap_or_default(),
                    tool: &tool_name,
                    input: &input,
                    options: &options,
                    servers: &mcp_server_names,
                    plan_resume_mode: plan_resume_mode.as_deref(),
                };
                let request = ask.request();
                let (prompt, shown) = prompt(&request);
                out.insert("request".into(), request.clone());
                out.insert("prompt".into(), prompt.unwrap_or(Value::Null));
                self.pending.insert(
                    ask.id,
                    Pending {
                        request,
                        prompt: shown,
                    },
                );
            }
            Input::Answer {
                id,
                plan_resume_mode,
                result,
            } => {
                let pending = self.pending.remove(&id)?;
                let response = match (&pending.prompt, result) {
                    (Prompt::Failed, _) | (_, None) => json!({"behavior": "deny"}),
                    (prompt, Some(result)) => answer(prompt, &result),
                };
                let outcome = respond(&pending.request, &response, plan_resume_mode.as_deref());
                self.retain(&outcome);
                out.insert("response".into(), response);
                out.insert("outcome".into(), outcome);
            }
        }
        Some(out)
    }

    /// Claude Code keeps an allowed session rule for the rest of the session.
    fn retain(&mut self, outcome: &Value) {
        let result = &outcome["result"];
        if result["behavior"] != "allow" {
            return;
        }
        for update in result["updatedPermissions"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if update["type"] != "addRules"
                || update["behavior"] != "allow"
                || update["destination"] != "session"
            {
                continue;
            }
            for rule in update["rules"].as_array().into_iter().flatten() {
                if rule["toolName"] == "Bash"
                    && let Some(content) = rule["ruleContent"].as_str().filter(|c| !c.is_empty())
                {
                    self.granted.insert(content.into());
                }
            }
        }
    }
}

/// JavaScript truthiness.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `typeof v === "object" && v !== null`: objects and arrays.
fn is_metadata(v: &Value) -> bool {
    v.is_object() || v.is_array()
}

/// `{...v}`: an object's entries, an array's by index, nothing for anything else.
fn spread(v: &Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m.clone(),
        Value::Array(a) => a
            .iter()
            .enumerate()
            .map(|(i, x)| (i.to_string(), x.clone()))
            .collect(),
        _ => Map::new(),
    }
}

/// `readNonEmptyString`: the string itself when it has non-whitespace.
fn non_empty(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.trim().is_empty())
}

/// Port of bypass-approval.ts `bypassApprovesAsk`.
fn bypass_approves(tool: &str, options: &Map<String, Value>) -> bool {
    const OWN_CHECKS: [&str; 5] = [
        "safetyCheck",
        "workingDir",
        "mode",
        "classifier",
        "asyncAgent",
    ];
    const CONFIGURED_ASKS: [&str; 2] = ["outside_reads_blocked", "org_ask_ceiling"];
    if matches!(tool, "AskUserQuestion" | "ExitPlanMode") || truthy(options.get("matchedAskRule")) {
        return false;
    }
    if options.get("requiresUserInteraction") == Some(&Value::Bool(true)) {
        return false;
    }
    if options
        .get("decisionReasonCode")
        .and_then(Value::as_str)
        .is_some_and(|c| CONFIGURED_ASKS.contains(&c))
    {
        return false;
    }
    options
        .get("decisionReasonType")
        .and_then(Value::as_str)
        .is_some_and(|t| OWN_CHECKS.contains(&t))
}

struct Ask<'a> {
    id: String,
    tool: &'a str,
    input: &'a Value,
    options: &'a Map<String, Value>,
    servers: &'a [String],
    plan_resume_mode: Option<&'a str>,
}

impl Ask<'_> {
    fn question_tool(&self) -> bool {
        self.tool == "AskUserQuestion" && self.input["questions"].is_array()
    }

    /// The Paseo permission request (`handlePermissionRequest`), without the tool call detail.
    fn request(&self) -> Value {
        let kind = if self.tool == "ExitPlanMode" {
            "plan"
        } else if self.question_tool() {
            "question"
        } else {
            "tool"
        };
        let mut metadata = Map::new();
        if truthy(self.options.get("suppressAlwaysAllowRule")) {
            metadata.insert("suppressAlwaysAllowRule".into(), json!(true));
        }
        if let Some(id) = self.options.get("toolUseID").filter(|v| truthy(Some(v))) {
            metadata.insert("toolUseId".into(), id.clone());
        }
        if self.tool == "ExitPlanMode"
            && let Some(plan) = self.input["plan"].as_str()
        {
            metadata.insert("planText".into(), json!(plan));
        }
        let mut request = Map::new();
        request.insert("id".into(), json!(self.id));
        request.insert("provider".into(), json!("claude"));
        request.insert("name".into(), json!(self.tool));
        let servers: Vec<String> = match self.options.get("mcpServer").and_then(Value::as_str) {
            Some(server) => vec![server.into()],
            None => self.servers.to_vec(),
        };
        if let Some((server, tool)) = mcp_tool(self.tool, &servers) {
            request.insert("mcp".into(), json!({"server": server, "tool": tool}));
        }
        request.insert("kind".into(), json!(kind));
        let reason = self
            .options
            .get("decisionReason")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let Some(reason) = Some(strip_ansi(reason)).filter(|r| !r.trim().is_empty()) {
            request.insert("description".into(), json!(reason.trim()));
        }
        request.extend(self.question_summary());
        request.insert("input".into(), self.normalized_input());
        if let Some(suggestions) = self.options.get("suggestions") {
            request.insert("suggestions".into(), suggestions.clone());
        }
        if kind == "plan" {
            request.insert("actions".into(), plan_actions(self.plan_resume_mode));
        }
        if !metadata.is_empty() {
            request.insert("metadata".into(), Value::Object(metadata));
        }
        Value::Object(request)
    }

    /// `normalizeClaudeAskUserQuestionRequestInput`: every question allows an "Other" answer.
    fn normalized_input(&self) -> Value {
        if !self.question_tool() {
            return self.input.clone();
        }
        let mut input = spread(self.input);
        let questions: Vec<Value> = self.input["questions"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|q| {
                if !is_metadata(q) {
                    return q.clone();
                }
                let mut q = spread(q);
                q.insert("allowOther".into(), json!(true));
                Value::Object(q)
            })
            .collect();
        input.insert("questions".into(), Value::Array(questions));
        Value::Object(input)
    }

    /// `buildClaudeQuestionPermissionSummary`: the first question as title, its labels as
    /// description.
    fn question_summary(&self) -> Map<String, Value> {
        let mut out = Map::new();
        if !self.question_tool() {
            return out;
        }
        let first = self.input["questions"]
            .as_array()
            .and_then(|q| q.iter().find(|q| is_metadata(q)));
        let Some(first) = first else { return out };
        let title = first["question"]
            .as_str()
            .map(str::trim)
            .unwrap_or_default();
        if title.is_empty() {
            return out;
        }
        out.insert("title".into(), json!(title));
        let labels: Vec<&str> = first["options"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|o| match o {
                Value::String(s) => s.trim(),
                o if is_metadata(o) => o["label"].as_str().map(str::trim).unwrap_or_default(),
                _ => "",
            })
            .filter(|l| !l.is_empty())
            .collect();
        if !labels.is_empty() {
            out.insert("description".into(), json!(labels.join(" / ")));
        }
        out
    }
}

fn plan_actions(resume: Option<&str>) -> Value {
    let mut actions = vec![
        json!({"id": "reject", "label": "Reject", "behavior": "deny", "variant": "danger", "intent": "dismiss"}),
        json!({"id": "implement", "label": "Implement", "behavior": "allow", "variant": "primary", "intent": "implement"}),
    ];
    let label = match resume {
        Some("bypassPermissions") => Some("Bypass"),
        Some("auto") => Some("Auto mode"),
        _ => None,
    };
    if let Some(label) = label {
        actions.push(json!({
            "id": "implement_resume",
            "label": format!("Implement with {label}"),
            "behavior": "allow",
            "variant": "secondary",
            "intent": "implement_resume",
        }));
    }
    Value::Array(actions)
}

/// Port of tool-call-mapper.ts `readClaudeMcpTool`.
fn mcp_tool(name: &str, servers: &[String]) -> Option<(String, String)> {
    let qualified = name.strip_prefix("mcp__")?;
    let configured = servers
        .iter()
        .map(|server| {
            let safe: String = server
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            (server, format!("{safe}__"))
        })
        .filter(|(_, prefix)| qualified.starts_with(prefix.as_str()))
        // The longest prefix wins; the first of equal ones.
        .fold(None::<(&String, String)>, |best, next| match best {
            Some(b) if b.1.len() >= next.1.len() => Some(b),
            _ => Some(next),
        });
    if let Some((server, prefix)) = configured {
        let tool = &qualified[prefix.len()..];
        return (!tool.is_empty()).then(|| (server.clone(), tool.into()));
    }
    let separator = qualified.find("__")?;
    let tool = &qualified[separator + 2..];
    (separator > 0 && !tool.is_empty()).then(|| (qualified[..separator].into(), tool.into()))
}

/// strip-ansi 7 (ansi-regex 6): OSC sequences up to the first string terminator, and CSI
/// sequences.
fn strip_ansi(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        match osc(&chars, i).or_else(|| csi(&chars, i)) {
            Some(end) => i = end,
            None => {
                out.push(chars[i]);
                i += 1;
            }
        }
    }
    out
}

fn osc(c: &[char], i: usize) -> Option<usize> {
    if c.get(i) != Some(&'\u{1b}') || c.get(i + 1) != Some(&']') {
        return None;
    }
    let mut j = i + 2;
    while j < c.len() {
        match c[j] {
            '\u{7}' | '\u{9c}' => return Some(j + 1),
            '\u{1b}' if c.get(j + 1) == Some(&'\\') => return Some(j + 2),
            _ => j += 1,
        }
    }
    None
}

fn csi(c: &[char], i: usize) -> Option<usize> {
    if !matches!(c.get(i), Some('\u{1b}' | '\u{9b}')) {
        return None;
    }
    let mut j = i + 1;
    while matches!(c.get(j), Some('[' | ']' | '(' | ')' | '#' | ';' | '?')) {
        j += 1;
    }
    // Every end of `(?:\d{1,4}(?:[;:]\d{0,4})*)?`, longest first, as the regex backtracks.
    let mut ends = vec![j];
    let mut k = j;
    let digits = |from: usize, max: usize| {
        let mut n = 0;
        while n < max && c.get(from + n).is_some_and(char::is_ascii_digit) {
            n += 1;
        }
        n
    };
    let first = digits(k, 4);
    if first > 0 {
        ends.extend((1..=first).map(|n| k + n));
        k += first;
        while matches!(c.get(k), Some(';' | ':')) {
            let n = digits(k + 1, 4);
            ends.extend((0..=n).map(|m| k + 1 + m));
            k += 1 + n;
        }
    }
    let is_final = |ch: char| {
        ch.is_ascii_digit()
            || matches!(ch, 'A'..='P' | 'R'..='T' | 'Z' | 'c'..='n' | 'q'..='u' | 'y' | '=' | '>' | '<' | '~')
    };
    ends.sort_unstable();
    ends.into_iter()
        .rev()
        .find(|&e| c.get(e).copied().is_some_and(is_final))
        .map(|e| e + 1)
}

fn bash_command(command: &str) -> bool {
    let word = |w: &str| {
        !w.is_empty()
            && w.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'-'))
    };
    command.split(' ').all(word)
}

/// rs-worker-permissions.ts `sessionGrant`: an exact, literal Bash command the SDK suggested,
/// scoped to the session.
fn session_grant(request: &Value) -> Option<Value> {
    let command = request["input"]["command"].as_str()?;
    let suggestions = request["suggestions"].as_array()?;
    if request["kind"] != "tool"
        || request["name"] != "Bash"
        || truthy(request.get("mcp"))
        || request["actions"].as_array().is_some_and(|a| !a.is_empty())
        || request["metadata"]["suppressAlwaysAllowRule"] == true
        || !bash_command(command)
        || suggestions.len() != 1
    {
        return None;
    }
    let grant = suggestions[0].as_object()?;
    let keys = ["type", "behavior", "destination", "rules"];
    let rule = grant.get("rules")?.as_array().filter(|r| r.len() == 1)?[0].as_object()?;
    let ok = grant.len() == keys.len()
        && keys.iter().all(|k| grant.contains_key(*k))
        && grant["type"] == "addRules"
        && grant["behavior"] == "allow"
        && matches!(
            grant["destination"].as_str(),
            Some("localSettings" | "session")
        )
        && rule.len() == 2
        && rule.get("toolName") == Some(&json!("Bash"))
        && rule.get("ruleContent").and_then(Value::as_str) == Some(command);
    if !ok {
        return None;
    }
    let mut grant = grant.clone();
    grant.insert("destination".into(), json!("session"));
    Some(Value::Object(grant))
}

/// `title ?? name`.
fn title(request: &Value) -> Value {
    match request.get("title") {
        Some(t) if !t.is_null() => t.clone(),
        _ => request["name"].clone(),
    }
}

/// rs-worker-permissions.ts `permissionRequest`: the ACP request (`{method, params}` without
/// `sessionId`), or `None` when the worker cannot show it and denies.
fn prompt(request: &Value) -> (Option<Value>, Prompt) {
    let tool_call_id = match &request["metadata"]["toolUseId"] {
        Value::Null => request["id"].clone(),
        id => id.clone(),
    };
    if request["kind"] == "question" {
        let Some(questions) = parse_questions(&request["input"]["questions"]) else {
            return (None, Prompt::Failed);
        };
        let mut properties = Map::new();
        let mut shown = vec![];
        for (index, q) in questions.iter().enumerate() {
            let field = format!("question_{index}");
            let one_of: Vec<Value> = q
                .options
                .iter()
                .map(|(label, description)| {
                    let mut o = json!({"const": label, "title": label});
                    if let Some(d) = description {
                        o["description"] = json!(d);
                    }
                    o
                })
                .collect();
            let select = json!({"type": "string", "oneOf": one_of});
            let mut property = Map::new();
            if let Some(h) = &q.header {
                property.insert("title".into(), json!(h));
            }
            property.insert("description".into(), json!(q.question));
            if q.multi_select {
                property.insert("type".into(), json!("array"));
                property.insert("items".into(), select);
            } else {
                property.extend(select.as_object().cloned().unwrap_or_default());
            }
            properties.insert(field.clone(), Value::Object(property));
            properties.insert(format!("{field}_custom"), json!({"type": "string"}));
            shown.push(Question {
                question: q.question.clone(),
                field,
            });
        }
        let prompt = json!({
            "method": "elicitation/create",
            "params": {
                "toolCallId": tool_call_id,
                "mode": "form",
                "message": title(request),
                "requestedSchema": {"type": "object", "properties": properties},
            },
        });
        return (Some(prompt), Prompt::Questions(shown));
    }
    let grant = session_grant(request);
    let actions = match request["actions"].as_array() {
        Some(a) if !a.is_empty() => a.clone(),
        _ => vec![
            json!({"id": "allow_once", "label": "Allow once", "behavior": "allow"}),
            json!({"id": "reject_once", "label": "Deny", "behavior": "deny"}),
        ],
    };
    let mut options: Vec<Value> = actions
        .iter()
        .map(|a| {
            let kind = if a["behavior"] == "allow" {
                "allow_once"
            } else {
                "reject_once"
            };
            let mut o = Map::new();
            for (key, from) in [("optionId", "id"), ("name", "label")] {
                if let Some(v) = a.get(from) {
                    o.insert(key.into(), v.clone());
                }
            }
            o.insert("kind".into(), json!(kind));
            Value::Object(o)
        })
        .collect();
    if grant.is_some() {
        options.push(json!({
            "optionId": "allow_for_session",
            "name": "Allow this command for this session",
            "kind": "allow_always",
        }));
    }
    let mut tool_call = json!({
        "toolCallId": tool_call_id,
        "title": title(request),
        "tool_name": request["name"],
    });
    if let Some(input) = request.get("input") {
        tool_call["rawInput"] = input.clone();
    }
    let prompt = json!({
        "method": "session/request_permission",
        "params": {"toolCall": tool_call, "options": options},
    });
    (Some(prompt), Prompt::Tool { actions, grant })
}

struct ParsedQuestion {
    question: String,
    header: Option<String>,
    multi_select: bool,
    options: Vec<(String, Option<String>)>,
}

/// The worker's zod schema for AskUserQuestion questions: at least one, each with its text and
/// options; optional fields must have their type when present.
fn parse_questions(v: &Value) -> Option<Vec<ParsedQuestion>> {
    let optional_str = |v: Option<&Value>| -> Option<Option<String>> {
        match v {
            None => Some(None),
            Some(Value::String(s)) => Some(Some(s.clone())),
            Some(_) => None,
        }
    };
    let items = v.as_array().filter(|a| !a.is_empty())?;
    items
        .iter()
        .map(|q| {
            let q = q.as_object()?;
            let options = q
                .get("options")?
                .as_array()?
                .iter()
                .map(|o| {
                    let o = o.as_object()?;
                    Some((
                        o.get("label")?.as_str()?.to_string(),
                        optional_str(o.get("description"))?,
                    ))
                })
                .collect::<Option<Vec<_>>>()?;
            let multi_select = match q.get("multiSelect") {
                None => false,
                Some(Value::Bool(b)) => *b,
                Some(_) => return None,
            };
            Some(ParsedQuestion {
                question: q.get("question")?.as_str()?.to_string(),
                header: optional_str(q.get("header"))?,
                multi_select,
                options,
            })
        })
        .collect()
}

/// The worker's `answer`: the user's ACP reply as a Paseo permission response.
fn answer(prompt: &Prompt, result: &Value) -> Value {
    let deny = json!({"behavior": "deny"});
    match prompt {
        Prompt::Failed => deny,
        Prompt::Questions(questions) => {
            let Some(content) = (result["action"] == "accept")
                .then(|| result["content"].as_object())
                .flatten()
            else {
                return deny;
            };
            let strings = |v: &Value| match v {
                Value::String(_) => true,
                Value::Array(a) => a.iter().all(Value::is_string),
                _ => false,
            };
            if !content.values().all(strings) {
                return deny;
            }
            let mut answers = Map::new();
            for q in questions {
                let mut parts = vec![];
                for key in [q.field.clone(), format!("{}_custom", q.field)] {
                    match content.get(&key) {
                        Some(Value::String(s)) => parts.push(s.as_str()),
                        Some(Value::Array(a)) => parts.extend(a.iter().filter_map(Value::as_str)),
                        _ => {}
                    }
                }
                let answer = parts
                    .into_iter()
                    .filter(|p| !p.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ");
                if !answer.is_empty() {
                    answers.insert(q.question.clone(), json!(answer));
                }
            }
            if answers.is_empty() {
                return deny;
            }
            json!({"behavior": "allow", "updatedInput": {"answers": answers}})
        }
        Prompt::Tool { actions, grant } => {
            let Some(option) = (result["outcome"]["outcome"] == "selected")
                .then(|| result["outcome"]["optionId"].as_str())
                .flatten()
            else {
                return deny;
            };
            if let Some(grant) = grant
                && option == "allow_for_session"
            {
                return json!({"behavior": "allow", "updatedPermissions": [grant]});
            }
            match actions.iter().find(|a| a["id"] == option) {
                Some(a) if a["behavior"] == "allow" => {
                    json!({"behavior": "allow", "selectedActionId": a["id"]})
                }
                _ => deny,
            }
        }
    }
}

/// `resolveClaudeAskUserQuestionAnswers`: the answers the response delivers, keyed by full
/// question text; `None` without a question list and an answers map.
fn resolve_answers(
    updated: Option<&Value>,
    fallback: Option<&Value>,
) -> Option<Map<String, Value>> {
    let object = |v: Option<&Value>| v.filter(|v| is_metadata(v)).map(spread).unwrap_or_default();
    let base = object(updated);
    let fallback = object(fallback);
    let questions = base
        .get("questions")
        .filter(|q| q.is_array())
        .or_else(|| fallback.get("questions").filter(|q| q.is_array()))?
        .as_array()?;
    let answers = spread(base.get("answers").filter(|a| is_metadata(a))?);
    let mut out = Map::new();
    for q in questions.iter().filter(|q| q.is_object()) {
        let Some(text) = non_empty(&q["question"]) else {
            continue;
        };
        let header = non_empty(&q["header"]);
        let answer = answers
            .get(text)
            .and_then(non_empty)
            .or_else(|| header.and_then(|h| answers.get(h)).and_then(non_empty));
        if let Some(answer) = answer {
            out.insert(text.into(), json!(answer));
        }
    }
    Some(out)
}

/// `normalizeClaudeAskUserQuestionUpdatedInput`.
fn question_input(updated: Option<&Value>, fallback: Option<&Value>) -> Value {
    let object = |v: Option<&Value>| v.filter(|v| is_metadata(v)).map(spread).unwrap_or_default();
    let mut merged = object(fallback);
    merged.extend(object(updated));
    if let Some(Value::Array(questions)) = merged.get_mut("questions") {
        for q in questions.iter_mut() {
            if let Value::Object(q) = q {
                q.remove("allowOther");
            }
        }
    }
    if let Some(answers) = resolve_answers(updated, fallback).filter(|a| !a.is_empty()) {
        merged.insert("answers".into(), Value::Object(answers));
    }
    Value::Object(merged)
}

/// agent.ts `respondToPermission`: the SDK's result and any mode the session switches to, or
/// the error that leaves the request pending.
fn respond(request: &Value, response: &Value, plan_resume_mode: Option<&str>) -> Value {
    let input = request.get("input").filter(|v| !v.is_null());
    let updated = response.get("updatedInput").filter(|v| !v.is_null());
    let kind = request["kind"].as_str().unwrap_or_default();
    if response["behavior"] != "allow" {
        let mut result = json!({
            "behavior": "deny",
            "message": response.get("message").filter(|m| !m.is_null()).cloned()
                .unwrap_or_else(|| json!("Permission request denied")),
        });
        if let Some(interrupt) = response.get("interrupt").filter(|v| !v.is_null()) {
            result["interrupt"] = interrupt.clone();
        }
        return json!({"result": result});
    }
    if kind == "question" && resolve_answers(updated, input).is_none_or(|a| a.is_empty()) {
        return json!({"error": "question_answer_required"});
    }
    let mut outcome = Map::new();
    if kind == "plan" {
        let resume = response["selectedActionId"] == "implement_resume"
            && matches!(plan_resume_mode, Some("bypassPermissions" | "auto"));
        let mode = if resume {
            plan_resume_mode.unwrap_or_default()
        } else {
            "acceptEdits"
        };
        outcome.insert("mode".into(), json!(mode));
    }
    let updated_input = if kind == "question" {
        question_input(updated, input)
    } else {
        updated.or(input).cloned().unwrap_or_else(|| json!({}))
    };
    let mut result = json!({"behavior": "allow", "updatedInput": updated_input});
    let updates: Vec<Value> = response["updatedPermissions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|u| {
            is_metadata(u)
                && matches!(
                    u["type"].as_str(),
                    Some("addRules" | "replaceRules" | "removeRules")
                )
                && u["rules"].is_array()
                && u["behavior"].is_string()
                && u["destination"].is_string()
        })
        .cloned()
        .collect();
    if !updates.is_empty() {
        result["updatedPermissions"] = Value::Array(updates);
    }
    outcome.insert("result".into(), result);
    Value::Object(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The worker's recorded decisions, one session per `session` number.
    #[test]
    fn claude_provider_parity_permissions() {
        let cases = include_str!("../../../../tests/fixtures/claude-permissions.jsonl");
        let mut shadows: HashMap<u64, Shadow> = HashMap::new();
        let mut kinds = HashSet::new();
        for (n, line) in cases.lines().enumerate() {
            let mut frame: Value = serde_json::from_str(line).expect("recorded frame");
            let session = frame["session"].as_u64().expect("session number");
            let shadow = shadows.entry(session).or_default();
            let input = Input::deserialize(frame["input"].take())
                .unwrap_or_else(|e| panic!("frame {}: {e}", n + 1));
            let actual = shadow.apply(input).expect("known request");
            assert_eq!(
                Value::Object(actual),
                frame["expected"],
                "frame {}: {line}",
                n + 1
            );
            if let Some(kind) = frame["expected"]["request"]["kind"].as_str() {
                kinds.insert(kind.to_string());
            }
        }
        assert_eq!(
            kinds,
            HashSet::from(["tool", "question", "plan"].map(String::from))
        );
    }

    #[test]
    fn a_session_grant_covers_the_same_command_only_until_the_session_ends() {
        let ask = |id: &str, command: &str| {
            json!({"sessionUpdate": "paseo_claude_permission",
                "input": {"type": "ask", "id": id, "mode": "default", "planResumeMode": "default",
                    "toolName": "Bash", "input": {"command": command},
                    "options": {"suggestions": [{"type": "addRules", "behavior": "allow",
                        "destination": "localSettings",
                        "rules": [{"toolName": "Bash", "ruleContent": command}]}]},
                    "mcpServerNames": []},
                "expected": {}})
        };
        let mut shadow = Shadow::default();
        let decide = |shadow: &mut Shadow, frame: Value| {
            shadow
                .apply(Input::deserialize(&frame["input"]).expect("frame input"))
                .expect("known request")
        };
        let first = decide(&mut shadow, ask("p1", "npm test"));
        assert_eq!(first["retained"], false);
        let options = &first["prompt"]["params"]["options"];
        assert_eq!(options[2]["optionId"], "allow_for_session");
        let answered = decide(
            &mut shadow,
            json!({"input": {"type": "answer", "id": "p1", "planResumeMode": "default",
                "result": {"outcome": {"outcome": "selected", "optionId": "allow_for_session"}}}}),
        );
        assert_eq!(
            answered["outcome"]["result"]["updatedPermissions"][0]["destination"],
            "session"
        );
        assert_eq!(decide(&mut shadow, ask("p2", "npm test"))["retained"], true);
        assert_eq!(decide(&mut shadow, ask("p3", "ls"))["retained"], false);
        let mut fresh = Shadow::default();
        assert_eq!(decide(&mut fresh, ask("p1", "npm test"))["retained"], false);
    }

    #[test]
    fn counts_each_comparison_by_kind() {
        let mut shadow = Shadow::default();
        let bypass = json!({"type": "ask", "mode": "bypassPermissions", "planResumeMode": null,
            "toolName": "Bash", "input": {"command": "rm -rf dist"},
            "options": {"decisionReasonType": "safetyCheck"}, "mcpServerNames": []});
        shadow.compare(&json!({"input": bypass, "expected": {"bypass": true, "retained": false}}));
        // TypeScript prompted where Rust would bypass.
        shadow.compare(&json!({"input": bypass, "expected": {"bypass": false, "retained": false}}));
        shadow.compare(&json!({"input": 1}));
        shadow.compare(&json!({"input": {"type": "answer", "id": "nope"}, "expected": {}}));
        let c = shadow.counts();
        assert_eq!(
            (
                c.compared,
                c.matched,
                c.mismatched,
                c.bypass_mismatches,
                c.invalid
            ),
            (2, 1, 1, 1, 2)
        );
    }

    #[test]
    fn strips_ansi_as_strip_ansi_does() {
        assert_eq!(strip_ansi("\u{1b}[1mBold\u{1b}[0m"), "Bold");
        assert_eq!(strip_ansi("\u{1b}[38;5;196mred\u{1b}[m"), "red");
        assert_eq!(
            strip_ansi("\u{1b}]8;;https://x\u{7}link\u{1b}]8;;\u{7}"),
            "link"
        );
        assert_eq!(strip_ansi("\u{1b}[12345m"), "m");
        assert_eq!(strip_ansi("plain"), "plain");
    }
}
