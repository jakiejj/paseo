use serde_json::Value;

const QUESTION_TOOLS: [&str; 2] = ["AskUserQuestion", "ExitPlanMode"];
const CLAUDE_OWN_CHECK_TYPES: [&str; 5] = [
    "safetyCheck",
    "workingDir",
    "mode",
    "classifier",
    "asyncAgent",
];
const CONFIGURED_ASK_CODES: [&str; 2] = ["outside_reads_blocked", "org_ask_ceiling"];

fn is_undefined(v: &Value) -> bool {
    v.as_object()
        .is_some_and(|m| m.len() == 1 && m.get("$undefined") == Some(&Value::Bool(true)))
}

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

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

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
