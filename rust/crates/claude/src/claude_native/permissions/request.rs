//! Port of `rs-worker-permissions.ts`: the ACP request a Claude permission request becomes
//! (`permissionRequest`), and the CLI answer its reply turns into (the request's `answer`).
//! The closure over the request is the data in `Request`. Pure.

use serde_json::{Map, Value, json};

/// What the worker shows for one permission request, and how its reply is answered.
pub struct Request {
    pub method: &'static str,
    pub params: Value,
    answer: Answer,
}

enum Answer {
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

struct ParsedQuestion {
    question: String,
    header: Option<String>,
    multi_select: bool,
    options: Vec<(String, Option<String>)>,
}

/// `request.key` for an object; `undefined` (None) for anything else.
fn get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.as_object().and_then(|m| m.get(key))
}

/// `v ?? fallback`: a missing or null value is nullish.
fn nullish(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| !v.is_null())
}

/// JavaScript truthiness of an optional value.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `request.title ?? request.name`.
fn title(request: &Value) -> Option<Value> {
    nullish(get(request, "title"))
        .or_else(|| get(request, "name"))
        .cloned()
}

/// Adds `key` only when the TypeScript value is defined: JSON drops an `undefined` property.
fn put(object: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(value) = value {
        object.insert(key.into(), value);
    }
}

/// `permissionRequest(sessionId, request)`, or `None` when the worker cannot show it (a
/// throw in TypeScript, which the worker answers with a plain denial).
pub fn permission_request(session_id: &str, request: &Value) -> Option<Request> {
    if request.is_null() {
        return None;
    }
    // `request.metadata?.toolUseId ?? request.id`
    let tool_call_id = nullish(get(request, "metadata").and_then(|m| get(m, "toolUseId")))
        .or_else(|| get(request, "id"))
        .cloned();
    if get(request, "kind") == Some(&json!("question")) {
        let questions = parse_questions(get(request, "input").and_then(|i| get(i, "questions")))?;
        let mut properties = Map::new();
        let mut shown = vec![];
        for (index, q) in questions.iter().enumerate() {
            let field = format!("question_{index}");
            let one_of: Vec<Value> = q
                .options
                .iter()
                .map(|(label, description)| {
                    let mut o = Map::new();
                    o.insert("const".into(), json!(label));
                    o.insert("title".into(), json!(label));
                    put(
                        &mut o,
                        "description",
                        description.as_ref().map(|d| json!(d)),
                    );
                    Value::Object(o)
                })
                .collect();
            let select = json!({"type": "string", "oneOf": one_of});
            let mut property = Map::new();
            put(&mut property, "title", q.header.as_ref().map(|h| json!(h)));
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
        let mut params = Map::new();
        params.insert("sessionId".into(), json!(session_id));
        put(&mut params, "toolCallId", tool_call_id);
        params.insert("mode".into(), json!("form"));
        put(&mut params, "message", title(request));
        params.insert(
            "requestedSchema".into(),
            json!({"type": "object", "properties": properties}),
        );
        return Some(Request {
            method: "elicitation/create",
            params: Value::Object(params),
            answer: Answer::Questions(shown),
        });
    }
    let grant = session_grant(request);
    // `request.actions?.length ? request.actions : [...]`
    let actions = match get(request, "actions") {
        Some(Value::Array(a)) if !a.is_empty() => a.clone(),
        _ => vec![
            json!({"id": "allow_once", "label": "Allow once", "behavior": "allow"}),
            json!({"id": "reject_once", "label": "Deny", "behavior": "deny"}),
        ],
    };
    let mut options: Vec<Value> = actions
        .iter()
        .map(|action| {
            let kind = if action["behavior"] == "allow" {
                "allow_once"
            } else {
                "reject_once"
            };
            let mut o = Map::new();
            put(&mut o, "optionId", get(action, "id").cloned());
            put(&mut o, "name", get(action, "label").cloned());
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
    let mut tool_call = Map::new();
    put(&mut tool_call, "toolCallId", tool_call_id);
    put(&mut tool_call, "title", title(request));
    put(&mut tool_call, "tool_name", get(request, "name").cloned());
    put(&mut tool_call, "rawInput", get(request, "input").cloned());
    let mut params = Map::new();
    params.insert("sessionId".into(), json!(session_id));
    params.insert("toolCall".into(), Value::Object(tool_call));
    params.insert("options".into(), Value::Array(options));
    Some(Request {
        method: "session/request_permission",
        params: Value::Object(params),
        answer: Answer::Tool { actions, grant },
    })
}

impl Request {
    /// `answer(result)`: the CLI's answer for the user's ACP reply.
    pub fn answer(&self, result: &Value) -> Value {
        match &self.answer {
            Answer::Questions(questions) => answer_questions(questions, result),
            Answer::Tool { actions, grant } => answer_tool(actions, grant.as_ref(), result),
        }
    }
}

/// `sessionGrant`: an exact, literal Bash command the SDK suggested, scoped to the session.
fn session_grant(request: &Value) -> Option<Value> {
    let command = get(request, "input")
        .and_then(|i| get(i, "command"))?
        .as_str()?;
    if get(request, "kind") != Some(&json!("tool"))
        || get(request, "name") != Some(&json!("Bash"))
        || truthy(get(request, "mcp"))
        || has_length(get(request, "actions"))
        || get(request, "metadata").and_then(|m| get(m, "suppressAlwaysAllowRule"))
            == Some(&json!(true))
        || !bash_command(command)
    {
        return None;
    }
    let suggestions = get(request, "suggestions")?.as_array()?;
    if suggestions.len() != 1 {
        return None;
    }
    // `bashGrant`: a strict object with exactly these keys.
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

/// `request.actions?.length` is truthy.
fn has_length(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::String(s)) => !s.is_empty(),
        _ => false,
    }
}

/// `/^[a-zA-Z0-9_./-]+(?: [a-zA-Z0-9_./-]+)*$/`.
fn bash_command(command: &str) -> bool {
    let word = |w: &str| {
        !w.is_empty()
            && w.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'-'))
    };
    command.split(' ').all(word)
}

/// `questionsSchema.parse`: at least one question, each with its text and options; optional
/// fields must have their type when present.
fn parse_questions(v: Option<&Value>) -> Option<Vec<ParsedQuestion>> {
    let optional_str = |v: Option<&Value>| -> Option<Option<String>> {
        match v {
            None => Some(None),
            Some(Value::String(s)) => Some(Some(s.clone())),
            Some(_) => None,
        }
    };
    let items = v?.as_array().filter(|a| !a.is_empty())?;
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

/// `refusal(result)`: the denial, with the message a tool policy gave in
/// `_meta.paseo.denyMessage` when it is a non-empty string.
fn refusal(result: &Value) -> Value {
    let message = get(result, "_meta")
        .filter(|m| m.is_object())
        .and_then(|m| get(m, "paseo"))
        .filter(|p| p.is_object())
        .and_then(|p| get(p, "denyMessage"))
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty());
    match message {
        Some(message) => json!({"behavior": "deny", "message": message}),
        None => json!({"behavior": "deny"}),
    }
}

/// The question prompt's answer: `{action: "accept", content}` with string or string-list
/// values, joined per question from its choices and its free text.
fn answer_questions(questions: &[Question], result: &Value) -> Value {
    if result["action"] != "accept" {
        return refusal(result);
    }
    let Some(content) = get(result, "content").and_then(Value::as_object) else {
        return refusal(result);
    };
    let strings = |v: &Value| match v {
        Value::String(_) => true,
        Value::Array(a) => a.iter().all(Value::is_string),
        _ => false,
    };
    if !content.values().all(strings) {
        return refusal(result);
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
        // Assigning a string to `__proto__` does nothing, so the key never lands.
        if !answer.is_empty() && q.question != "__proto__" {
            answers.insert(q.question.clone(), json!(answer));
        }
    }
    if answers.is_empty() {
        return refusal(result);
    }
    json!({"behavior": "allow", "updatedInput": {"answers": answers}})
}

/// The tool prompt's answer: the chosen option, a session grant or an action that allows.
fn answer_tool(actions: &[Value], grant: Option<&Value>, result: &Value) -> Value {
    let option = if result["outcome"]["outcome"] == "selected" {
        result["outcome"]["optionId"].as_str()
    } else {
        None
    };
    let Some(option) = option else {
        return refusal(result);
    };
    if let Some(grant) = grant
        && option == "allow_for_session"
    {
        return json!({"behavior": "allow", "updatedPermissions": [grant]});
    }
    match actions.iter().find(|a| a["id"].as_str() == Some(option)) {
        Some(a) if a["behavior"] == "allow" => {
            json!({"behavior": "allow", "selectedActionId": a["id"]})
        }
        _ => refusal(result),
    }
}

/// Port entry for the request adapter (`requestParams`): `{method, params}`.
#[cfg(test)]
pub fn request_params(session_id: String, request: Value) -> Result<Value, String> {
    let r =
        permission_request(&session_id, &request).ok_or("permission request cannot be shown")?;
    Ok(json!({"method": r.method, "params": r.params}))
}

/// Port entry for the request adapter (`answerFor`): the answer for a reply.
#[cfg(test)]
pub fn answer_for(request: Value, result: Value) -> Result<Value, String> {
    let r = permission_request("session", &request).ok_or("permission request cannot be shown")?;
    Ok(r.answer(&result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_prompt_maps_its_options_and_answers_by_action() {
        let request = json!({"id": "p1", "provider": "claude", "name": "Bash",
            "kind": "tool", "input": {"command": "npm test"},
            "suggestions": [{"type": "addRules", "behavior": "allow", "destination": "localSettings",
                "rules": [{"toolName": "Bash", "ruleContent": "npm test"}]}]});
        let params = request_params("s".into(), request.clone()).unwrap();
        assert_eq!(params["method"], "session/request_permission");
        assert_eq!(
            params["params"]["options"][2]["optionId"],
            "allow_for_session"
        );
        let answer = answer_for(
            request,
            json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}}),
        );
        assert_eq!(
            answer.unwrap(),
            json!({"behavior": "allow", "selectedActionId": "allow_once"})
        );
    }
}
