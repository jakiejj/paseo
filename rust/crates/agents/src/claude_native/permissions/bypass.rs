//! Port of `bypassApprovesAsk` (`bypass-approval.ts`): whether Bypass approves an ask
//! without showing it. The options are the SDK's `canUseTool` options as JSON; a
//! non-object throws the same TypeErrors as the TypeScript. Pure.

use serde_json::Value;

/// `QUESTION_TOOLS`.
const QUESTION_TOOLS: [&str; 2] = ["AskUserQuestion", "ExitPlanMode"];
/// `CLAUDE_OWN_CHECK_TYPES`: Claude Code's own checks.
const CLAUDE_OWN_CHECK_TYPES: [&str; 5] = [
    "safetyCheck",
    "workingDir",
    "mode",
    "classifier",
    "asyncAgent",
];
/// `CONFIGURED_ASK_CODES`: settings the user or organization chose.
const CONFIGURED_ASK_CODES: [&str; 2] = ["outside_reads_blocked", "org_ask_ceiling"];

/// The `undefined` marker the bridge uses for a JS `undefined` inside a JSON value.
fn is_undefined(v: &Value) -> bool {
    v.as_object()
        .is_some_and(|m| m.len() == 1 && m.get("$undefined") == Some(&Value::Bool(true)))
}

/// `options.key`: a property read throws for `null` and `undefined` only.
fn read<'a>(options: &'a Value, key: &str) -> Result<Option<&'a Value>, String> {
    match options {
        _ if is_undefined(options) => Err(format!(
            "TypeError: Cannot read properties of undefined (reading '{key}')"
        )),
        Value::Null => Err(format!(
            "TypeError: Cannot read properties of null (reading '{key}')"
        )),
        Value::Object(m) => Ok(m.get(key)),
        _ => Ok(None),
    }
}

/// `key in options` with its value: the `in` operator throws for any non-object.
fn has<'a>(options: &'a Value, key: &str) -> Result<Option<&'a Value>, String> {
    match options {
        Value::Object(m) => Ok(m.get(key)),
        Value::Array(_) => Ok(None),
        _ => Err(format!(
            "TypeError: Cannot use 'in' operator to search for '{key}' in {}",
            text(options)
        )),
    }
}

/// `String(value)` for the primitives that reach the `in` error message.
fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e21 => format!("{}", f as i64),
            Some(f) => format!("{f}"),
            None => n.to_string(),
        },
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".into(),
        _ => "[object Object]".into(),
    }
}

/// JavaScript truthiness of an optional JSON value.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// Port of `bypassApprovesAsk` (bypass-approval.ts).
pub fn bypass_approves(tool_name: String, options: Value) -> Result<bool, String> {
    if QUESTION_TOOLS.contains(&tool_name.as_str()) {
        return Ok(false);
    }
    if truthy(read(&options, "matchedAskRule")?) {
        return Ok(false);
    }
    if has(&options, "requiresUserInteraction")? == Some(&Value::Bool(true)) {
        return Ok(false);
    }
    if let Some(Value::String(code)) = has(&options, "decisionReasonCode")?
        && CONFIGURED_ASK_CODES.contains(&code.as_str())
    {
        return Ok(false);
    }
    Ok(matches!(
        has(&options, "decisionReasonType")?,
        Some(Value::String(t)) if CLAUDE_OWN_CHECK_TYPES.contains(&t.as_str())
    ))
}
