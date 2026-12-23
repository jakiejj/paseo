//! `can_use_tool` requests as the runtime sees them and the CLI's answers
//! (`rs-worker-permissions.ts`). Pure.

use std::collections::HashSet;

use serde_json::{Map, Value, json};

use crate::acp::RpcError;

/// A `can_use_tool` request as the runtime sees it, and how to answer the CLI.
pub(super) struct Permission {
    pub(super) method: &'static str,
    pub(super) params: Value,
    input: Value,
    tool_use_id: Value,
    kind: Kind,
}

enum Kind {
    Tool { grant: Option<Value> },
    Question { questions: Vec<Value> },
}

const DENY_MESSAGE: &str = "The user denied this request";

impl Permission {
    pub(super) fn new(session_id: &str, req: &Value) -> Result<Self, String> {
        let name = req["tool_name"].as_str().unwrap_or_default();
        let input = if req["input"].is_object() {
            req["input"].clone()
        } else {
            json!({})
        };
        let tool_use_id = req["tool_use_id"].clone();
        let title = req["title"]
            .as_str()
            .or_else(|| req["display_name"].as_str())
            .unwrap_or(name);
        if name == "AskUserQuestion" {
            let questions = input["questions"]
                .as_array()
                .filter(|q| {
                    !q.is_empty()
                        && q.iter()
                            .all(|q| q["question"].is_string() && q["options"].is_array())
                })
                .ok_or("invalid AskUserQuestion input")?
                .clone();
            let mut properties = Map::new();
            for (index, q) in questions.iter().enumerate() {
                let field = format!("question_{index}");
                let one_of: Vec<_> = q["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|o| json!({"const": o["label"], "title": o["label"], "description": o.get("description")}))
                    .collect();
                let select = json!({"type": "string", "oneOf": one_of});
                let mut property = json!({"title": q.get("header"), "description": q["question"]});
                if q["multiSelect"] == true {
                    property["type"] = json!("array");
                    property["items"] = select;
                } else {
                    property["type"] = json!("string");
                    property["oneOf"] = select["oneOf"].clone();
                }
                properties.insert(field.clone(), property);
                properties.insert(format!("{field}_custom"), json!({"type": "string"}));
            }
            return Ok(Self {
                method: "elicitation/create",
                params: json!({
                    "sessionId": session_id,
                    "toolCallId": tool_use_id,
                    "mode": "form",
                    "message": title,
                    "requestedSchema": {"type": "object", "properties": properties},
                }),
                input,
                tool_use_id,
                kind: Kind::Question { questions },
            });
        }
        let grant = session_grant(name, &input, req);
        let mut options = vec![
            json!({"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"}),
            json!({"optionId": "reject_once", "name": "Deny", "kind": "reject_once"}),
        ];
        if grant.is_some() {
            options.push(json!({
                "optionId": "allow_for_session",
                "name": "Allow this command for this session",
                "kind": "allow_always",
            }));
        }
        Ok(Self {
            method: "session/request_permission",
            params: json!({
                "sessionId": session_id,
                "toolCall": {
                    "toolCallId": tool_use_id,
                    "title": title,
                    "tool_name": name,
                    "rawInput": input,
                },
                "options": options,
            }),
            input,
            tool_use_id,
            kind: Kind::Tool { grant },
        })
    }

    /// The CLI's `can_use_tool` answer for the runtime's reply.
    pub(super) fn answer(&self, result: &Result<Value, RpcError>) -> Value {
        // A tool policy's refusal says what the agent is told (`crate::tool_policy`).
        let message = result
            .as_ref()
            .ok()
            .and_then(|r| r["_meta"]["paseo"]["denyMessage"].as_str())
            .unwrap_or(DENY_MESSAGE);
        let deny = json!({"behavior": "deny", "message": message, "toolUseID": self.tool_use_id});
        let Ok(result) = result else { return deny };
        match &self.kind {
            Kind::Tool { grant } => {
                let outcome = &result["outcome"];
                if outcome["outcome"] != "selected" {
                    return deny;
                }
                let mut allow = json!({"behavior": "allow", "updatedInput": self.input, "toolUseID": self.tool_use_id});
                match outcome["optionId"].as_str() {
                    Some("allow_once") => allow,
                    Some("allow_for_session") if grant.is_some() => {
                        allow["updatedPermissions"] = json!([grant]);
                        allow
                    }
                    _ => deny,
                }
            }
            Kind::Question { questions } => {
                if result["action"] != "accept" {
                    return deny;
                }
                let content = &result["content"];
                let mut answers = Map::new();
                for (index, q) in questions.iter().enumerate() {
                    let field = format!("question_{index}");
                    let mut parts = vec![];
                    for v in [&content[&field], &content[format!("{field}_custom")]] {
                        match v {
                            Value::String(s) if !s.is_empty() => parts.push(s.clone()),
                            Value::Array(a) => parts.extend(
                                a.iter()
                                    .filter_map(|s| s.as_str())
                                    .filter(|s| !s.is_empty())
                                    .map(String::from),
                            ),
                            _ => {}
                        }
                    }
                    if !parts.is_empty()
                        && let Some(question) = q["question"].as_str()
                    {
                        answers.insert(question.into(), json!(parts.join(", ")));
                    }
                }
                if answers.is_empty() {
                    return deny;
                }
                let mut input = self.input.clone();
                input["answers"] = Value::Object(answers);
                json!({"behavior": "allow", "updatedInput": input, "toolUseID": self.tool_use_id})
            }
        }
    }

    /// The answer when the turn is cancelled under the request.
    pub(super) fn cancelled(&self) -> Value {
        json!({"behavior": "deny", "message": DENY_MESSAGE, "interrupt": true, "toolUseID": self.tool_use_id})
    }
}

/// `sessionGrant`: offer "allow for this session" only for the SDK's exact,
/// single literal Bash command, scoped to this session.
fn session_grant(name: &str, input: &Value, req: &Value) -> Option<Value> {
    let command = input["command"].as_str()?;
    let literal = !command.is_empty()
        && command.split(' ').all(|w| {
            !w.is_empty()
                && w.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_./-".contains(&b))
        });
    let suggestions = req["permission_suggestions"].as_array()?;
    if name != "Bash"
        || !req["mcp_server"].is_null()
        || req["suppress_always_allow_rule"] == true
        || !literal
        || suggestions.len() != 1
    {
        return None;
    }
    let s = suggestions[0].as_object()?;
    let keys: HashSet<&str> = s.keys().map(String::as_str).collect();
    let rules = s.get("rules")?.as_array()?;
    let rule = rules.first()?.as_object()?;
    let rule_keys: HashSet<&str> = rule.keys().map(String::as_str).collect();
    let valid = keys == HashSet::from(["type", "behavior", "destination", "rules"])
        && s["type"] == "addRules"
        && s["behavior"] == "allow"
        && matches!(s["destination"].as_str(), Some("localSettings" | "session"))
        && rules.len() == 1
        && rule_keys == HashSet::from(["toolName", "ruleContent"])
        && rule["toolName"] == "Bash"
        && rule["ruleContent"] == command;
    valid.then(|| {
        let mut grant = Value::Object(s.clone());
        grant["destination"] = json!("session");
        grant
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_bash_suggestion_becomes_a_session_grant() {
        let suggestion = json!({"type": "addRules", "behavior": "allow", "destination": "localSettings",
            "rules": [{"toolName": "Bash", "ruleContent": "npm test"}]});
        let req = json!({"tool_name": "Bash", "input": {"command": "npm test"},
            "tool_use_id": "t1", "permission_suggestions": [suggestion]});
        let p = Permission::new("s", &req).unwrap();
        assert_eq!(p.params["options"].as_array().unwrap().len(), 3);
        let answer = p.answer(&Ok(
            json!({"outcome": {"outcome": "selected", "optionId": "allow_for_session"}}),
        ));
        assert_eq!(answer["updatedPermissions"][0]["destination"], "session");
        assert_eq!(answer["behavior"], "allow");
        // A redirection is not a literal command.
        let req = json!({"tool_name": "Bash", "input": {"command": "npm test > x"},
            "tool_use_id": "t1", "permission_suggestions": [suggestion]});
        let p = Permission::new("s", &req).unwrap();
        assert_eq!(p.params["options"].as_array().unwrap().len(), 2);
        let cancelled = p.answer(&Ok(json!({"outcome": {"outcome": "cancelled"}})));
        assert_eq!(cancelled["behavior"], "deny");
    }

    #[test]
    fn question_answers_join_choices_and_custom_text() {
        let req = json!({"tool_name": "AskUserQuestion", "tool_use_id": "q", "input": {"questions": [
            {"question": "Which?", "multiSelect": true, "options": [{"label": "A"}, {"label": "B"}]}]}});
        let p = Permission::new("s", &req).unwrap();
        assert_eq!(p.method, "elicitation/create");
        let answer = p.answer(&Ok(json!({"action": "accept",
            "content": {"question_0": ["A", "B"], "question_0_custom": "C"}})));
        assert_eq!(answer["updatedInput"]["answers"]["Which?"], "A, B, C");
    }
}
