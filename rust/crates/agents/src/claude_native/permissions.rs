//! Everything Claude asks the user, decided the way the TypeScript session decides it. A
//! `can_use_tool` ask is approved by Bypass, shown as an ACP prompt, or denied when it cannot
//! be shown; the reply becomes the CLI's answer. Ports: agent.ts `decidePermission`,
//! `respondToPermission`, `resolveDeniedPermission`, `recordDeniedPermissionTimeline` and the
//! request builders, with rs-worker-permissions.ts in `permissions/request.rs`. Pure: the
//! transport does the I/O, and the runtime's shadow of the worker's decisions uses the same
//! functions.

mod bypass;
mod request;

use std::collections::HashSet;

use serde_json::{Map, Value, json};

pub(crate) use bypass::bypass_approves;
pub(crate) use request::{Request, permission_request};

use super::timeline::tool_fields;

/// `DENY_MESSAGE` of the answer the SDK gives when Paseo has no message: the request denied
/// without a reason (`resolveDeniedPermission`).
const DENIED: &str = "Permission request denied";
/// The deny message a denied request's timeline row shows (`recordDeniedPermissionTimeline`).
const DENIED_ROW: &str = "Permission denied";
/// The error an ask the turn was cancelled under answers with (`rejectAllPendingPermissions`).
pub(crate) const CANCELED: &str = "Permission request canceled";
/// The error an ask the CLI withdrew answers with: the SDK's abort of `canUseTool`.
pub(crate) const ABORTED: &str = "Permission request aborted";

/// The SDK's `canUseTool` options for a CLI `can_use_tool` request (`processControlRequest`
/// in the bundled SDK): the names the decisions read, in the SDK's camelCase. The MCP server
/// is its name.
pub(crate) fn sdk_options(cli: &Value) -> Map<String, Value> {
    const KEYS: [(&str, &str); 5] = [
        ("permission_suggestions", "suggestions"),
        ("decision_reason", "decisionReason"),
        ("suppress_always_allow_rule", "suppressAlwaysAllowRule"),
        ("tool_use_id", "toolUseID"),
        ("matched_ask_rule", "matchedAskRule"),
    ];
    let mut options = Map::new();
    for (wire, sdk) in KEYS {
        if let Some(v) = cli.get(wire).filter(|v| !v.is_null()) {
            options.insert(sdk.into(), v.clone());
        }
    }
    // The SDK reads these two only when they are strings, and the bypass check on them.
    for (wire, sdk) in [
        ("decision_reason_type", "decisionReasonType"),
        ("decision_reason_code", "decisionReasonCode"),
    ] {
        if let Some(v) = cli.get(wire).filter(|v| v.is_string()) {
            options.insert(sdk.into(), v.clone());
        }
    }
    if let Some(v) = cli
        .get("requires_user_interaction")
        .filter(|v| v.is_boolean())
    {
        options.insert("requiresUserInteraction".into(), v.clone());
    }
    if let Some(name) = cli["mcp_server"]["name"].as_str() {
        options.insert("mcpServer".into(), json!(name));
    }
    options
}

/// The request as the worker shows it: `handlePermissionRequest`'s `AgentPermissionRequest`,
/// without the tool call detail (only the runtime-facing fields).
fn request_json(
    id: &str,
    tool: &str,
    input: &Value,
    options: &Map<String, Value>,
    servers: &[String],
    plan_resume_mode: Option<&str>,
) -> Value {
    let truthy = |v: Option<&Value>| match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    };
    let question_tool = tool == "AskUserQuestion" && input["questions"].is_array();
    let kind = if tool == "ExitPlanMode" {
        "plan"
    } else if question_tool {
        "question"
    } else {
        "tool"
    };
    let mut metadata = Map::new();
    if truthy(options.get("suppressAlwaysAllowRule")) {
        metadata.insert("suppressAlwaysAllowRule".into(), json!(true));
    }
    if let Some(id) = options.get("toolUseID").filter(|v| truthy(Some(v))) {
        metadata.insert("toolUseId".into(), id.clone());
    }
    if tool == "ExitPlanMode"
        && let Some(plan) = input["plan"].as_str()
    {
        metadata.insert("planText".into(), json!(plan));
    }
    let mut request = Map::new();
    request.insert("id".into(), json!(id));
    request.insert("provider".into(), json!("claude"));
    request.insert("name".into(), json!(tool));
    let scope: Vec<String> = match options.get("mcpServer").and_then(Value::as_str) {
        Some(server) => vec![server.into()],
        None => servers.to_vec(),
    };
    if let Some((server, name)) = mcp_tool(tool, &scope) {
        request.insert("mcp".into(), json!({"server": server, "tool": name}));
    }
    request.insert("kind".into(), json!(kind));
    // `readNonEmptyString(stripAnsi(decisionReason ?? ""))?.trim()`
    let reason = strip_ansi(
        options
            .get("decisionReason")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    if !js_trim(&reason).is_empty() {
        request.insert("description".into(), json!(js_trim(&reason)));
    }
    if question_tool {
        request.extend(question_summary(input));
        request.insert("input".into(), question_input_normalized(input));
    } else {
        request.insert("input".into(), input.clone());
    }
    if let Some(Value::Array(suggestions)) = options.get("suggestions") {
        request.insert("suggestions".into(), Value::Array(suggestions.clone()));
    }
    if kind == "plan" {
        request.insert("actions".into(), plan_actions(plan_resume_mode));
    }
    if !metadata.is_empty() {
        request.insert("metadata".into(), Value::Object(metadata));
    }
    Value::Object(request)
}

/// `buildClaudeQuestionPermissionSummary`: the first question as the title, its option labels
/// as the description.
fn question_summary(input: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(questions) = input["questions"].as_array() else {
        return out;
    };
    let Some(question) = questions.iter().find(|q| is_metadata(q)) else {
        return out;
    };
    let title = js_trim_or_empty(question["question"].as_str());
    if title.is_empty() {
        return out;
    }
    out.insert("title".into(), json!(title));
    let labels: Vec<String> = question["options"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|option| match option {
            Value::String(s) => js_trim(s),
            o if is_metadata(o) => js_trim_or_empty(o["label"].as_str()),
            _ => String::new(),
        })
        .filter(|label| !label.is_empty())
        .collect();
    if !labels.is_empty() {
        out.insert("description".into(), json!(labels.join(" / ")));
    }
    out
}

/// `normalizeClaudeAskUserQuestionRequestInput`: every question allows an "Other" answer.
fn question_input_normalized(input: &Value) -> Value {
    let Some(questions) = input["questions"].as_array() else {
        return input.clone();
    };
    let mut out = input.as_object().cloned().unwrap_or_default();
    let questions: Vec<Value> = questions
        .iter()
        .map(|q| {
            if !is_metadata(q) {
                return q.clone();
            }
            let mut q = spread(q);
            q.insert("allowOther".into(), json!(true));
            Value::Object(q)
        })
        .collect();
    out.insert("questions".into(), Value::Array(questions));
    Value::Object(out)
}

/// `buildClaudePlanPermissionActions`.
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

/// `normalizeClaudeAskUserQuestionUpdatedInput`: the request's questions with the answers
/// keyed by full question text, without the UI's `allowOther`.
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

/// `readClaudeMcpTool` (tool-call-mapper.ts): the server and tool of an `mcp__` name, the
/// longest configured server prefix winning.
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

/// `strip-ansi` 7 (ansi-regex 6): OSC sequences up to the first string terminator, and CSI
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

/// JavaScript `String.prototype.trim`: the WhiteSpace and LineTerminator set, which includes
/// U+FEFF and not U+0085.
pub(crate) fn js_trim(s: &str) -> String {
    s.trim_matches(|c: char| {
        matches!(
            c,
            '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
                ..='\u{200a}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202f}'
                    | '\u{205f}'
                    | '\u{3000}'
                    | '\u{feff}'
        )
    })
    .to_string()
}

fn js_trim_or_empty(s: Option<&str>) -> String {
    s.map(js_trim).unwrap_or_default()
}

/// `readNonEmptyString`: the string itself when it has non-whitespace.
fn non_empty(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !js_trim(s).is_empty())
}

/// `isMetadata`: a non-null object, arrays included.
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

/// What a `can_use_tool` ask becomes (`handlePermissionRequest`).
pub(crate) enum Asked {
    /// Bypass approves it: the SDK's result now (`decidePermission`), without `toolUseID`.
    Approved(Value),
    /// Shown to the user: the ACP request to send, `sessionId` included.
    Prompt {
        method: &'static str,
        params: Value,
        request: Value,
    },
    /// The worker cannot show it: denied now, with the timeline row it settles.
    Denied {
        result: Value,
        request: Value,
        timeline: Option<Value>,
    },
}

/// The ask's question, as `canUseTool` receives it.
pub(crate) struct Asking<'a> {
    /// The Paseo request id.
    pub id: &'a str,
    /// The CLI's request id, which the answer goes back under.
    pub cli_id: &'a str,
    pub tool: &'a str,
    pub input: &'a Value,
    /// The SDK's options (`sdk_options`).
    pub options: &'a Map<String, Value>,
    /// The session's mode.
    pub mode: Option<&'a str>,
}

/// Where the ask happens: its session, MCP server names and working directory.
pub(crate) struct Scope<'a> {
    pub session_id: &'a str,
    pub servers: &'a [String],
    pub cwd: &'a str,
}

/// `respondToPermission`'s answer to a reply.
pub(crate) struct Answer {
    /// The Paseo response (`AgentPermissionResponse`) the reply became.
    pub response: Value,
    /// `{result, mode?}`, or `{error}` when the ask stays pending.
    pub outcome: Value,
    /// The timeline row the answer settles.
    pub timeline: Option<Value>,
}

struct Pending {
    request: Value,
    /// `None` when the worker could not show the request: it is denied, and its answer is
    /// the plain denial.
    prompt: Option<Request>,
    /// The ACP request id, once sent.
    acp_id: u64,
}

/// One session's permission state: the asks awaiting an answer, the commands it granted for
/// itself, and the mode a plan returns to.
#[derive(Default)]
pub(crate) struct Ledger {
    /// Pending by CLI request id, in the order the asks came (`withdraw_all` keeps it).
    pending: Vec<(String, Pending)>,
    /// Commands granted "for this session": Claude Code keeps the rule for the session.
    granted: HashSet<String>,
    /// `planResumeMode`: the mode a plan approval can return to.
    plan_resume: Option<String>,
}

impl Ledger {
    /// `setMode` in agent.ts: entering plan remembers the mode it came from.
    pub(crate) fn set_mode(&mut self, previous: Option<&str>, mode: &str) {
        if mode == "plan" {
            if previous != Some("plan") {
                self.plan_resume = previous.map(String::from);
            }
        } else {
            self.plan_resume = Some(mode.into());
        }
    }

    /// `observePermissionMode`: a mode the CLI reports, at init or in a status.
    pub(crate) fn observe_mode(&mut self, mode: &str) {
        if mode != "plan" {
            self.plan_resume = Some(mode.into());
        }
    }

    #[cfg(test)]
    pub(crate) fn plan_resume_mode(&self) -> Option<&str> {
        self.plan_resume.as_deref()
    }

    /// Sets the plan's return mode as the session has it at a moment.
    pub(crate) fn set_plan_resume(&mut self, mode: Option<&str>) {
        self.plan_resume = mode.map(String::from);
    }

    /// `retained`: a command this session granted for itself covers the ask.
    pub(crate) fn retained(&self, tool: &str, input: &Value) -> bool {
        tool == "Bash"
            && input["command"]
                .as_str()
                .is_some_and(|c| self.granted.contains(c))
    }

    /// `canUseTool` (`decidePermission`). An ask the worker cannot show stays pending until it
    /// is answered or withdrawn: the caller withdraws it at once.
    pub(crate) fn ask(&mut self, ask: Asking, scope: Scope) -> Result<Asked, String> {
        if ask.mode == Some("bypassPermissions")
            && bypass_approves(ask.tool.into(), Value::Object(ask.options.clone()))?
        {
            return Ok(Asked::Approved(
                json!({"behavior": "allow", "updatedInput": ask.input}),
            ));
        }
        let request = request_json(
            ask.id,
            ask.tool,
            ask.input,
            ask.options,
            scope.servers,
            self.plan_resume.as_deref(),
        );
        let prompt = permission_request(scope.session_id, &request);
        let shown = prompt.as_ref().map(|p| (p.method, p.params.clone()));
        let timeline = match shown {
            Some(_) => None,
            None => self.denied_row(&request, &json!({"behavior": "deny"}), scope.cwd),
        };
        self.pending.retain(|(id, _)| id != ask.cli_id);
        self.pending.push((
            ask.cli_id.into(),
            Pending {
                request: request.clone(),
                prompt,
                acp_id: 0,
            },
        ));
        Ok(match shown {
            Some((method, params)) => Asked::Prompt {
                method,
                params,
                request,
            },
            None => Asked::Denied {
                result: json!({"behavior": "deny", "message": DENIED}),
                request,
                timeline,
            },
        })
    }

    /// The ACP request id a prompt went out under, for a withdrawal.
    pub(crate) fn sent(&mut self, cli_id: &str, acp_id: u64) {
        if let Some(p) = self.get_mut(cli_id) {
            p.acp_id = acp_id;
        }
    }

    fn get(&self, cli_id: &str) -> Option<&Pending> {
        self.pending
            .iter()
            .find(|(id, _)| id == cli_id)
            .map(|(_, p)| p)
    }

    fn get_mut(&mut self, cli_id: &str) -> Option<&mut Pending> {
        self.pending
            .iter_mut()
            .find(|(id, _)| id == cli_id)
            .map(|(_, p)| p)
    }

    fn take(&mut self, cli_id: &str) -> Option<Pending> {
        let at = self.pending.iter().position(|(id, _)| id == cli_id)?;
        Some(self.pending.remove(at).1)
    }

    /// The prompt again, for a reply that could not be delivered.
    pub(crate) fn reprompt(&self, cli_id: &str) -> Option<(&'static str, Value)> {
        self.get(cli_id)
            .and_then(|p| p.prompt.as_ref())
            .map(|p| (p.method, p.params.clone()))
    }

    /// `respondToPermission`: the user's reply (`reply` is the ACP result, `None` when there is
    /// none) as the SDK's result. `None` when the ask is not pending.
    pub(crate) fn answer(
        &mut self,
        cli_id: &str,
        reply: Option<&Value>,
        cwd: &str,
    ) -> Option<Answer> {
        let pending = self.get(cli_id)?;
        let response = match (&pending.prompt, reply) {
            (Some(prompt), Some(reply)) => prompt.answer(reply),
            _ => json!({"behavior": "deny"}),
        };
        let outcome = respond(&pending.request, &response, self.plan_resume.as_deref());
        if outcome.get("error").is_some() {
            return Some(Answer {
                response,
                outcome,
                timeline: None,
            });
        }
        // A plan's approval row is recorded as it is allowed; a denial records its row.
        let timeline = if response["behavior"] == "allow" {
            (pending.request["kind"] == "plan")
                .then(|| plan_row(&pending.request))
                .flatten()
        } else {
            self.denied_row(&pending.request, &response, cwd)
        };
        self.take(cli_id)?;
        self.retain(&outcome["result"]);
        Some(Answer {
            response,
            outcome,
            timeline,
        })
    }

    /// Withdraws an ask: the CLI withdrew it, or the turn was cancelled. Returns the ACP id
    /// the prompt went out under.
    pub(crate) fn withdraw(&mut self, cli_id: &str) -> Option<u64> {
        self.take(cli_id).map(|p| p.acp_id)
    }

    /// Every ask still pending, withdrawn: their CLI and ACP ids.
    pub(crate) fn withdraw_all(&mut self) -> Vec<(String, u64)> {
        self.pending
            .drain(..)
            .map(|(cli, p)| (cli, p.acp_id))
            .collect()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Claude Code keeps an allowed session rule for the rest of the session.
    fn retain(&mut self, result: &Value) {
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

    /// `recordDeniedPermissionTimeline`: a denied call's failed row, or a plan's row when its
    /// approval was rejected.
    fn denied_row(&self, request: &Value, response: &Value, cwd: &str) -> Option<Value> {
        let message = response["message"].as_str().unwrap_or(DENIED_ROW);
        match request["kind"].as_str() {
            Some("tool") => tool_row(request, message, cwd),
            Some("plan") => plan_row(request),
            _ => None,
        }
    }
}

/// The SDK's result for an answer: `canUseTool`'s result, with the tool use it answers.
pub(crate) fn sdk_result(mut result: Value, tool_use_id: Option<&Value>) -> Value {
    if let Some(id) = tool_use_id {
        result["toolUseID"] = id.clone();
    }
    result
}

/// The call an ask belongs to: its tool use id, else the request's own id
/// (`toolCallId ?? request.id` in rs-worker-permissions.ts).
fn tool_call_id(request: &Value) -> Value {
    match request["metadata"]["toolUseId"].as_str() {
        Some(id) => json!(id),
        None => request["id"].clone(),
    }
}

/// A denied tool call's failed row (`mapClaudeFailedToolCall`, settled as the worker's
/// `tool_call_update`).
fn tool_row(request: &Value, message: &str, cwd: &str) -> Option<Value> {
    let name = request["name"].as_str()?;
    let input = if request["input"].is_null() {
        json!({})
    } else {
        request["input"].clone()
    };
    let (kind, raw_input) = tool_fields(name, &input, cwd);
    Some(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": tool_call_id(request),
        "title": name,
        "_meta": {"claudeCode": {"toolName": name}},
        "status": "failed",
        "kind": kind,
        "rawInput": raw_input,
        "rawOutput": {"message": message},
    }))
}

/// A plan's approval row: `plan_approval`, completed whether approved or rejected
/// (`mapClaudeToolCall` settles a failed plan as completed).
fn plan_row(request: &Value) -> Option<Value> {
    let plan = request["input"]["plan"].as_str()?;
    Some(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": tool_call_id(request),
        "title": "plan_approval",
        "_meta": {"claudeCode": {"toolName": "plan_approval"}},
        "status": "completed",
        "kind": "other",
        "rawInput": {"plan": plan},
    }))
}

/// agent.ts `respondToPermission`: the SDK's result for the reply, and the mode a plan
/// switches to, or the error that leaves the request pending.
fn respond(request: &Value, response: &Value, plan_resume_mode: Option<&str>) -> Value {
    let input = request.get("input").filter(|v| !v.is_null());
    let updated = response.get("updatedInput").filter(|v| !v.is_null());
    let kind = request["kind"].as_str().unwrap_or_default();
    if response["behavior"] != "allow" {
        let mut result = json!({
            "behavior": "deny",
            "message": response.get("message").filter(|m| !m.is_null()).cloned()
                .unwrap_or_else(|| json!(DENIED)),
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
    use std::collections::HashMap;

    use super::*;

    /// The worker's recorded decisions, driven through the native path: each ask's CLI request
    /// is rebuilt from the recorded SDK options and mapped back by `sdk_options`, and each
    /// reply is answered by the ledger.
    #[test]
    fn native_path_replays_the_worker_fixture() {
        let cases = include_str!("../../tests/fixtures/claude-permissions.jsonl");
        let mut ledgers: HashMap<u64, Ledger> = HashMap::new();
        let mut kinds = HashSet::new();
        for (n, line) in cases.lines().enumerate() {
            let frame: Value = serde_json::from_str(line).expect("recorded frame");
            let ledger = ledgers
                .entry(frame["session"].as_u64().expect("session"))
                .or_default();
            let input = &frame["input"];
            let expected = &frame["expected"];
            let id = input["id"]
                .as_str()
                .map_or_else(|| format!("permission-{n}"), String::from);
            ledger.set_plan_resume(input["planResumeMode"].as_str());
            match input["type"].as_str() {
                Some("ask") => {
                    let options = recorded_options(&input["options"]);
                    let cli = cli_request(input, &options);
                    assert_eq!(
                        Value::Object(sdk_options(&cli)),
                        Value::Object(options.clone())
                    );
                    let servers: Vec<String> = input["mcpServerNames"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect();
                    let mut actual = Map::new();
                    actual.insert(
                        "retained".into(),
                        json!(ledger.retained(
                            input["toolName"].as_str().unwrap_or_default(),
                            &input["input"]
                        )),
                    );
                    let asked = ledger
                        .ask(
                            Asking {
                                id: &id,
                                cli_id: &id,
                                tool: input["toolName"].as_str().unwrap_or_default(),
                                input: &input["input"],
                                options: &options,
                                mode: input["mode"].as_str(),
                            },
                            Scope {
                                session_id: "session",
                                servers: &servers,
                                cwd: "",
                            },
                        )
                        .expect("a recorded ask decides");
                    match asked {
                        Asked::Approved(_) => actual.insert("bypass".into(), json!(true)),
                        Asked::Prompt {
                            method,
                            mut params,
                            request,
                        } => {
                            if let Some(p) = params.as_object_mut() {
                                p.remove("sessionId");
                            }
                            actual.insert("bypass".into(), json!(false));
                            actual.insert("request".into(), request);
                            actual.insert(
                                "prompt".into(),
                                json!({"method": method, "params": params}),
                            )
                        }
                        Asked::Denied { request, .. } => {
                            actual.insert("bypass".into(), json!(false));
                            actual.insert("request".into(), request);
                            actual.insert("prompt".into(), Value::Null)
                        }
                    };
                    for (key, want) in expected.as_object().expect("expected") {
                        assert_eq!(actual.get(key), Some(want), "frame {}: {key}", n + 1);
                    }
                    if let Some(kind) = expected["request"]["kind"].as_str() {
                        kinds.insert(kind.to_string());
                    }
                }
                Some("answer") => {
                    let answer = ledger
                        .answer(
                            &id,
                            input["result"]
                                .as_object()
                                .map(|_| &input["result"])
                                .or(None),
                            "",
                        )
                        .expect("a recorded answer is pending");
                    assert_eq!(answer.response, expected["response"], "frame {}", n + 1);
                    assert_eq!(answer.outcome, expected["outcome"], "frame {}", n + 1);
                }
                _ => panic!("frame {}: unknown input", n + 1),
            }
        }
        assert_eq!(
            kinds,
            HashSet::from(["tool", "question", "plan"].map(String::from))
        );
    }

    /// The SDK options the fixture records, as the SDK's `canUseTool` passes them.
    fn recorded_options(v: &Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap_or_default()
    }

    /// The CLI's `can_use_tool` request that the recorded SDK options came from.
    fn cli_request(input: &Value, options: &Map<String, Value>) -> Value {
        let mut cli = json!({"tool_name": input["toolName"], "input": input["input"]});
        for (sdk, wire) in [
            ("suggestions", "permission_suggestions"),
            ("toolUseID", "tool_use_id"),
            ("decisionReason", "decision_reason"),
            ("decisionReasonType", "decision_reason_type"),
            ("decisionReasonCode", "decision_reason_code"),
            ("matchedAskRule", "matched_ask_rule"),
            ("requiresUserInteraction", "requires_user_interaction"),
            ("suppressAlwaysAllowRule", "suppress_always_allow_rule"),
        ] {
            if let Some(v) = options.get(sdk) {
                cli[wire] = v.clone();
            }
        }
        if let Some(name) = options.get("mcpServer").and_then(Value::as_str) {
            cli["mcp_server"] = json!({"name": name, "source": "project"});
        }
        cli
    }

    #[test]
    fn a_denied_call_settles_its_row_and_a_plan_settles_as_completed() {
        let mut ledger = Ledger::default();
        let options = Map::new();
        let bash = Asking {
            id: "p1",
            cli_id: "c1",
            tool: "Bash",
            input: &json!({"command": "ls"}),
            options: &options,
            mode: Some("default"),
        };
        let Ok(Asked::Prompt { .. }) = ledger.ask(bash, scope()) else {
            panic!("a Bash ask is shown")
        };
        let answer = ledger
            .answer("c1", Some(&json!({"outcome": {"outcome": "selected", "optionId": "reject_once"}, "_meta": {"paseo": {"denyMessage": "Not here."}}})), "/w")
            .expect("pending");
        assert_eq!(
            answer.outcome["result"],
            json!({"behavior": "deny", "message": "Not here."})
        );
        assert_eq!(answer.timeline.as_ref().unwrap()["status"], "failed");
        assert_eq!(
            answer.timeline.as_ref().unwrap()["rawOutput"],
            json!({"message": "Not here."})
        );
        assert!(ledger.is_empty());

        let plan = json!({"plan": "1. Build"});
        let plan_input = Asking {
            id: "p2",
            cli_id: "c2",
            tool: "ExitPlanMode",
            input: &plan,
            options: &options,
            mode: Some("plan"),
        };
        ledger.set_mode(Some("bypassPermissions"), "plan");
        let Ok(Asked::Prompt { params, .. }) = ledger.ask(plan_input, scope()) else {
            panic!("a plan is shown")
        };
        assert_eq!(params["toolCall"]["title"], "ExitPlanMode");
        let answer = ledger
            .answer(
                "c2",
                Some(&json!({"outcome": {"outcome": "selected", "optionId": "implement_resume"}})),
                "/w",
            )
            .expect("pending");
        assert_eq!(answer.outcome["mode"], "bypassPermissions");
        assert_eq!(answer.timeline.unwrap()["title"], "plan_approval");
    }

    #[test]
    fn a_question_without_a_deliverable_answer_stays_pending() {
        let mut ledger = Ledger::default();
        let options = Map::new();
        let input = json!({"questions": [{"question": "  ", "options": [{"label": "A"}]}]});
        let ask = Asking {
            id: "q1",
            cli_id: "q1",
            tool: "AskUserQuestion",
            input: &input,
            options: &options,
            mode: Some("default"),
        };
        assert!(matches!(ledger.ask(ask, scope()), Ok(Asked::Prompt { .. })));
        let reply = json!({"action": "accept", "content": {"question_0": "A"}});
        let answer = ledger.answer("q1", Some(&reply), "/w").expect("pending");
        assert_eq!(answer.outcome, json!({"error": "question_answer_required"}));
        assert!(!ledger.is_empty(), "the ask stays pending");
        assert!(ledger.reprompt("q1").is_some());
    }

    #[test]
    fn mode_changes_keep_the_mode_a_plan_returns_to() {
        let mut ledger = Ledger::default();
        ledger.set_mode(Some("default"), "plan");
        assert_eq!(ledger.plan_resume_mode(), Some("default"));
        ledger.set_mode(Some("plan"), "auto");
        assert_eq!(ledger.plan_resume_mode(), Some("auto"));
        ledger.observe_mode("plan");
        assert_eq!(ledger.plan_resume_mode(), Some("auto"));
    }

    fn scope() -> Scope<'static> {
        Scope {
            session_id: "s",
            servers: &[],
            cwd: "/w",
        }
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
