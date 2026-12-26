use serde_json::{Value, json};

fn js_round(x: f64) -> f64 {
    let floor = x.floor();
    if x - floor >= 0.5 { floor + 1.0 } else { floor }
}

fn number_string(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x == 0.0 {
        return "0".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if x < 0.0 {
        return format!("-{}", number_string(-x));
    }
    let sci = format!("{x:e}");
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let n = exp + 1;
    if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let e = n - 1;
        let sign = if e < 0 { "-" } else { "+" };
        if k == 1 {
            format!("{digits}e{sign}{}", e.abs())
        } else {
            format!("{}.{}e{sign}{}", &digits[..1], &digits[1..], e.abs())
        }
    }
}

fn to_fixed(x: f64, digits: usize) -> String {
    if x.abs().is_nan() || x.abs() >= 1e21 {
        return number_string(x);
    }
    if x < 0.0 {
        return format!("-{}", to_fixed(-x, digits));
    }
    let exact = format!("{:.1100}", x.abs());
    let (int_part, frac) = exact.split_once('.').unwrap_or((&exact, ""));
    let mut kept: Vec<u8> = int_part.bytes().chain(frac.bytes().take(digits)).collect();
    if frac.as_bytes().get(digits).is_some_and(|d| *d >= b'5') {
        let mut i = kept.len();
        loop {
            if i == 0 {
                kept.insert(0, b'1');
                break;
            }
            i -= 1;
            if kept[i] == b'9' {
                kept[i] = b'0';
            } else {
                kept[i] += 1;
                break;
            }
        }
    }
    let point = kept.len() - digits;
    let (whole, fraction) = kept.split_at(point);
    let whole = String::from_utf8_lossy(whole);
    if digits == 0 {
        whole.into_owned()
    } else {
        format!("{whole}.{}", String::from_utf8_lossy(fraction))
    }
}

fn is_undefined_marker(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|o| o.len() == 1 && o.get("$undefined") == Some(&Value::Bool(true)))
}

fn is_number_marker(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|o| o.len() == 1 && o.contains_key("$num"))
}

fn object(value: Option<&Value>) -> Option<&Value> {
    value.filter(|v| v.is_object() && !is_undefined_marker(v) && !is_number_marker(v))
}

fn prop<'a>(value: &'a Value, key: &str) -> Result<Option<&'a Value>, String> {
    if value.is_null() {
        return Err(format!(
            "TypeError: Cannot read properties of null (reading '{key}')"
        ));
    }
    if is_undefined_marker(value) {
        return Err(format!(
            "TypeError: Cannot read properties of undefined (reading '{key}')"
        ));
    }
    Ok(object(Some(value))
        .and_then(|v| v.as_object()?.get(key))
        .filter(|v| !is_undefined_marker(v)))
}

fn opt_prop<'a>(value: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    object(value)?
        .as_object()?
        .get(key)
        .filter(|v| !is_undefined_marker(v))
}

fn has_key(value: &Value, key: &str) -> Result<bool, String> {
    if is_undefined_marker(value) {
        return Err(format!(
            "TypeError: Cannot use 'in' operator to search for '{key}' in undefined"
        ));
    }
    if let Some(n) = num(Some(value)).filter(|_| is_number_marker(value)) {
        return Err(format!(
            "TypeError: Cannot use 'in' operator to search for '{key}' in {}",
            number_string(n)
        ));
    }
    match value {
        Value::Object(map) => Ok(map.contains_key(key)),
        Value::Array(_) => Ok(false),
        Value::Null => Err(format!(
            "TypeError: Cannot use 'in' operator to search for '{key}' in null"
        )),
        Value::String(s) => Err(format!(
            "TypeError: Cannot use 'in' operator to search for '{key}' in {s}"
        )),
        Value::Bool(b) => Err(format!(
            "TypeError: Cannot use 'in' operator to search for '{key}' in {b}"
        )),
        Value::Number(n) => Err(format!(
            "TypeError: Cannot use 'in' operator to search for '{key}' in {}",
            number_string(n.as_f64().unwrap_or(f64::NAN))
        )),
    }
}

fn num(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::Object(o) if o.len() == 1 => match o.get("$num")?.as_str()? {
            "NaN" => Some(f64::NAN),
            "Infinity" => Some(f64::INFINITY),
            "-Infinity" => Some(f64::NEG_INFINITY),
            "-0" => Some(-0.0),
            _ => None,
        },
        _ => None,
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None => false,
        Some(v) if is_undefined_marker(v) => false,
        Some(v) if is_number_marker(v) => num(Some(v)).is_some_and(|n| n != 0.0 && !n.is_nan()),
        Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

fn js_number(n: f64) -> Value {
    if n.is_nan() {
        json!({"$num": "NaN"})
    } else if n.is_infinite() {
        json!({"$num": if n > 0.0 { "Infinity" } else { "-Infinity" }})
    } else if n == 0.0 && n.is_sign_negative() {
        json!({"$num": "-0"})
    } else {
        super::js::json_number(n)
    }
}

fn amount(value: Option<&Value>) -> Option<f64> {
    num(value).filter(|v| v.is_finite() && *v >= 0.0)
}

fn metric_value(label: &str, value: &str, tone: Option<&str>) -> Value {
    match tone {
        Some(tone) => json!({"label": label, "value": value, "tone": tone}),
        None => json!({"label": label, "value": value}),
    }
}

pub fn format_metric_duration(ms: f64) -> Result<Option<String>, String> {
    if !ms.is_finite() || ms < 0.0 {
        return Ok(None);
    }
    if ms > 0.0 && ms < 50.0 {
        return Ok(Some("<0.1s".into()));
    }
    let tenths = js_round(ms / 100.0);
    if tenths < 600.0 {
        return Ok(Some(format!("{}s", to_fixed(tenths / 10.0, 1))));
    }
    let seconds = js_round(ms / 1000.0);
    Ok(Some(format!(
        "{}m {}s",
        number_string((seconds / 60.0).floor()),
        number_string(seconds % 60.0)
    )))
}

pub fn format_metric_tokens(tokens: f64) -> Result<String, String> {
    if !tokens.is_finite() || tokens <= 0.0 {
        return Ok("0".into());
    }
    let count = js_round(tokens);
    if count < 1000.0 {
        return Ok(number_string(count));
    }
    let tenths_of_thousands = js_round(count / 100.0);
    if tenths_of_thousands < 10_000.0 {
        return Ok(format!("{}K", to_fixed(tenths_of_thousands / 10.0, 1)));
    }
    Ok(format!(
        "{}M",
        to_fixed(js_round(count / 100_000.0) / 10.0, 1)
    ))
}

pub fn format_token_pair(input: f64, output: f64) -> Result<String, String> {
    Ok(format!(
        "{} ↑ · {} ↓",
        format_metric_tokens(input)?,
        format_metric_tokens(output)?
    ))
}

pub fn format_metric_cost(usd: f64) -> Result<Option<String>, String> {
    if !usd.is_finite() || usd <= 0.0 {
        return Ok(None);
    }
    if usd < 0.0005 {
        return Ok(Some("<$0.001".into()));
    }
    Ok(Some(if usd < 0.9995 {
        format!("${}", to_fixed(usd, 3))
    } else {
        format!("${}", to_fixed(usd, 2))
    }))
}

fn cache_hit_percent(
    input: Option<f64>,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
) -> Option<f64> {
    let counts = [input, cache_read, cache_write];
    if counts
        .iter()
        .any(|c| !c.is_some_and(|c| c.is_finite() && c >= 0.0))
    {
        return None;
    }
    let (input, cache_read, cache_write) = (input?, cache_read?, cache_write?);
    let prompt = input + cache_read + cache_write;
    (prompt > 0.0).then(|| js_round((cache_read / prompt) * 100.0))
}

pub fn compute_cache_hit_percent(tokens: Value) -> Result<Option<f64>, String> {
    let input = num(prop(&tokens, "input")?);
    let cache_read = num(prop(&tokens, "cacheRead")?);
    let cache_write = num(prop(&tokens, "cacheWrite")?);
    Ok(cache_hit_percent(input, cache_read, cache_write))
}

fn cache_hit_tone(percent: f64) -> Option<&'static str> {
    (percent >= 50.0).then_some("ok")
}

pub fn tokens_metric(tokens: Value) -> Result<Vec<Value>, String> {
    let input = num(prop(&tokens, "input")?);
    let output = num(prop(&tokens, "output")?);
    let total = match (input, output) {
        (Some(i), Some(o)) => i + o,
        _ => f64::NAN,
    };
    if total <= 0.0 {
        return Ok(vec![]);
    }
    let pair = format_token_pair(input.unwrap_or(f64::NAN), output.unwrap_or(f64::NAN))?;
    Ok(vec![metric_value("Tokens", &pair, None)])
}

pub fn cache_metric(tokens: Value, label: String) -> Result<Vec<Value>, String> {
    let Some(percent) = compute_cache_hit_percent(tokens)? else {
        return Ok(vec![]);
    };
    let tone = cache_hit_tone(percent);
    let value = format!("{}%", number_string(percent));
    Ok(vec![metric_value(&label, &value, tone)])
}

pub fn cost_metric(usd: Option<f64>) -> Result<Vec<Value>, String> {
    let value = match usd {
        Some(usd) => format_metric_cost(usd)?,
        None => None,
    };
    Ok(value
        .map(|value| vec![metric_value("Cost", &value, None)])
        .unwrap_or_default())
}

fn turn_tokens(result: &Value) -> Option<(f64, f64, f64, f64)> {
    let usage = prop(result, "usage").ok().flatten();
    let input = amount(opt_prop(usage, "input_tokens"));
    let output = amount(opt_prop(usage, "output_tokens"));
    let (input, output) = (input?, output?);
    Some((
        input,
        output,
        amount(opt_prop(usage, "cache_read_input_tokens")).unwrap_or(0.0),
        amount(opt_prop(usage, "cache_creation_input_tokens")).unwrap_or(0.0),
    ))
}

fn session_tokens(result: &Value) -> Option<(f64, f64)> {
    let model_usage = prop(result, "modelUsage").ok().flatten();
    let entries: Vec<Value> = match model_usage {
        None | Some(Value::Null) => vec![],
        Some(Value::Object(map)) => map.values().cloned().collect(),
        Some(Value::Array(items)) => items.clone(),
        Some(Value::String(s)) => s.chars().map(|c| Value::String(c.into())).collect(),
        Some(_) => vec![],
    };
    let (mut input, mut output) = (0.0, 0.0);
    for usage in &entries {
        let model_input = amount(opt_prop(Some(usage), "inputTokens"))?;
        let model_output = amount(opt_prop(Some(usage), "outputTokens"))?;
        input += model_input;
        output += model_output;
    }
    Some((input, output))
}

#[derive(Default)]
pub struct ClaudeResultMeter {
    total_cost_usd: Option<f64>,
}

impl ClaudeResultMeter {
    pub fn new() -> Result<Self, String> {
        Ok(Self::default())
    }

    pub fn query_started(&mut self) -> Result<(), String> {
        self.total_cost_usd = None;
        Ok(())
    }

    pub fn observe(&mut self, result: Value, model: Option<String>) -> Result<Value, String> {
        let total = amount(prop(&result, "total_cost_usd")?);
        let previous = self.total_cost_usd;
        if let Some(total) = total.filter(|t| *t > 0.0) {
            self.total_cost_usd = Some(total);
        }
        let turn_cost = match (total, previous) {
            (Some(total), Some(previous)) if total >= previous => Some(total - previous),
            _ => None,
        };
        let tokens = turn_tokens(&result).map(|(input, output, cache_read, cache_write)| {
            json!({"input": input, "output": output, "cacheRead": cache_read, "cacheWrite": cache_write})
        });
        let steps = amount(opt_prop(Some(&result), "num_turns"));
        let mut turn: Vec<Value> = vec![];
        if let Some(model) = model.filter(|m| !m.is_empty()) {
            turn.push(metric_value("Model", &model, None));
        }
        turn.extend(duration_metric(
            "Elapsed",
            amount(opt_prop(Some(&result), "duration_ms")),
        )?);
        turn.extend(duration_metric(
            "Model time",
            amount(opt_prop(Some(&result), "duration_api_ms")),
        )?);
        let ttft = if has_key(&result, "ttft_ms")? {
            amount(opt_prop(Some(&result), "ttft_ms"))
        } else {
            None
        };
        turn.extend(duration_metric("TTFT", ttft)?);
        if let Some(steps) = steps.filter(|s| *s > 1.0) {
            turn.push(metric_value("Steps", &number_string(steps), None));
        }
        if let Some(tokens) = &tokens {
            turn.extend(tokens_metric(tokens.clone())?);
            turn.extend(cache_metric(tokens.clone(), "Cache".into())?);
        }
        turn.extend(cost_metric(turn_cost)?);
        if result["subtype"] != "success" {
            return Ok(json!({"turn": turn, "session": null}));
        }
        let mut session: Vec<Value> = vec![];
        if let Some((input, output)) = session_tokens(&result) {
            session.extend(tokens_metric(json!({"input": input, "output": output}))?);
        }
        if let Some(tokens) = &tokens {
            session.extend(cache_metric(tokens.clone(), "Cache (last turn)".into())?);
        }
        session.extend(cost_metric(total)?);
        Ok(json!({"turn": turn, "session": session}))
    }
}

fn duration_metric(label: &str, ms: Option<f64>) -> Result<Vec<Value>, String> {
    let value = match ms {
        Some(ms) => format_metric_duration(ms)?,
        None => None,
    };
    Ok(value
        .filter(|v| !v.is_empty())
        .map(|value| vec![metric_value(label, &value, None)])
        .unwrap_or_default())
}

fn js_trim(s: &str) -> &str {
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
}

fn read_trimmed_string(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?;
    let trimmed = js_trim(text);
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn extract_context_window_size(model_usage: Option<&Value>, model_id: Option<&str>) -> Option<f64> {
    let entry = model_id
        .filter(|m| !m.is_empty())
        .and_then(|m| opt_prop(object(model_usage), m));
    num(opt_prop(object(entry), "contextWindow")).filter(|w| w.is_finite() && *w > 0.0)
}

#[derive(Clone, Copy)]
struct StreamRequestInputUsage {
    input_tokens: f64,
    cache_creation_input_tokens: f64,
    cache_read_input_tokens: f64,
}

fn read_usage_count(usage: Option<&Value>, key: &str) -> Option<f64> {
    num(opt_prop(usage, key)).filter(|v| v.is_finite() && *v >= 0.0)
}

fn read_stream_request_input_usage(event: &Value) -> Option<StreamRequestInputUsage> {
    let usage = object(opt_prop(object(opt_prop(Some(event), "message")), "usage"))?;
    let input_tokens = read_usage_count(Some(usage), "input_tokens")?;
    Some(StreamRequestInputUsage {
        input_tokens,
        cache_creation_input_tokens: read_usage_count(Some(usage), "cache_creation_input_tokens")
            .unwrap_or(0.0),
        cache_read_input_tokens: read_usage_count(Some(usage), "cache_read_input_tokens")
            .unwrap_or(0.0),
    })
}

fn merge_stream_delta_input_usage(
    current: StreamRequestInputUsage,
    event: &Value,
) -> StreamRequestInputUsage {
    let Some(usage) = object(opt_prop(Some(event), "usage")) else {
        return current;
    };
    StreamRequestInputUsage {
        input_tokens: read_usage_count(Some(usage), "input_tokens").unwrap_or(current.input_tokens),
        cache_creation_input_tokens: read_usage_count(Some(usage), "cache_creation_input_tokens")
            .unwrap_or(current.cache_creation_input_tokens),
        cache_read_input_tokens: read_usage_count(Some(usage), "cache_read_input_tokens")
            .unwrap_or(current.cache_read_input_tokens),
    }
}

fn read_stream_request_output_tokens(event: &Value) -> Option<f64> {
    let output = opt_prop(object(opt_prop(Some(event), "usage")), "output_tokens");
    num(output).filter(|v| v.is_finite() && *v >= 0.0)
}

fn read_last_usage_iteration(usage: Option<&Value>) -> Option<&Value> {
    let iterations = opt_prop(object(usage), "iterations")?.as_array()?;
    iterations.iter().rev().find_map(|item| object(Some(item)))
}

fn read_usage_token_total(usage: &Value) -> Option<f64> {
    let count = |key: &str| {
        num(opt_prop(Some(usage), key))
            .filter(|v| v.is_finite())
            .unwrap_or(0.0)
    };
    let total = count("input_tokens")
        + count("cache_creation_input_tokens")
        + count("cache_read_input_tokens")
        + count("output_tokens");
    (total > 0.0).then_some(total)
}

fn read_active_usage_tokens(usage: Option<&Value>) -> Option<f64> {
    read_usage_token_total(read_last_usage_iteration(usage)?)
}

fn read_legacy_result_usage_tokens(usage: Option<&Value>) -> Option<f64> {
    read_usage_token_total(object(usage)?)
}

#[derive(Default)]
pub struct ClaudeContextUsageState {
    context_window_max_tokens: Option<f64>,
    stream_request_input_usage: Option<StreamRequestInputUsage>,
    stream_request_output_tokens: Option<f64>,
    compacted_context_window_used_tokens: Option<f64>,
    completed_result_turns: u64,
}

impl ClaudeContextUsageState {
    pub fn new(initial_context_window_max_tokens: Option<f64>) -> Result<Self, String> {
        Ok(Self {
            context_window_max_tokens: initial_context_window_max_tokens,
            ..Self::default()
        })
    }

    pub fn begin_turn(&mut self) -> Result<(), String> {
        self.stream_request_input_usage = None;
        self.stream_request_output_tokens = None;
        self.compacted_context_window_used_tokens = None;
        Ok(())
    }

    pub fn set_initial_context_window_max_tokens(
        &mut self,
        context_window_max_tokens: Option<f64>,
    ) -> Result<(), String> {
        self.context_window_max_tokens = context_window_max_tokens;
        Ok(())
    }

    pub fn record_model_usage(
        &mut self,
        model_usage: Value,
        model_id: Option<String>,
    ) -> Result<Option<f64>, String> {
        if let Some(window) = extract_context_window_size(Some(&model_usage), model_id.as_deref()) {
            self.context_window_max_tokens = Some(window);
        }
        Ok(self.context_window_max_tokens)
    }

    pub fn build_stream_usage_event(&mut self, event: Value) -> Result<Option<Value>, String> {
        if object(Some(&event)).is_none() {
            return Ok(None);
        }
        let event_type = read_trimmed_string(opt_prop(Some(&event), "type"));
        match event_type.as_deref() {
            Some("message_start") => {
                let Some(input) = read_stream_request_input_usage(&event) else {
                    return Ok(None);
                };
                self.stream_request_input_usage = Some(input);
                self.stream_request_output_tokens = Some(0.0);
            }
            Some("message_delta") => {
                let Some(output) = read_stream_request_output_tokens(&event) else {
                    return Ok(None);
                };
                self.stream_request_output_tokens = Some(output);
                if let Some(current) = self.stream_request_input_usage {
                    self.stream_request_input_usage =
                        Some(merge_stream_delta_input_usage(current, &event));
                }
            }
            _ => return Ok(None),
        }
        Ok(self
            .stream_used_tokens()
            .map(|used| self.create_usage_updated_event(used)))
    }

    pub fn build_result_usage(
        &mut self,
        message: Value,
        model_id: Option<String>,
    ) -> Result<Value, String> {
        let result = self.result_usage(&message, model_id);
        self.compacted_context_window_used_tokens = None;
        self.completed_result_turns += 1;
        result
    }

    fn result_usage(&mut self, message: &Value, model_id: Option<String>) -> Result<Value, String> {
        let usage = prop(message, "usage")?;
        if !truthy(usage) {
            return Ok(json!({"$undefined": true}));
        }
        let mut out = serde_json::Map::new();
        if let Some(cost) = prop(message, "total_cost_usd")? {
            out.insert("totalCostUsd".into(), cost.clone());
        }
        let model_window = self.record_model_usage(
            prop(message, "modelUsage")?.cloned().unwrap_or(Value::Null),
            model_id,
        )?;
        if let Some(window) = self.context_window_max_tokens {
            out.insert("contextWindowMaxTokens".into(), js_number(window));
        } else if let Some(window) = model_window {
            out.insert("contextWindowMaxTokens".into(), js_number(window));
        }
        let active = read_active_usage_tokens(usage).or_else(|| {
            (self.completed_result_turns == 0)
                .then(|| read_legacy_result_usage_tokens(usage))
                .flatten()
        });
        let used = self
            .stream_used_tokens()
            .or(active)
            .or(self.compacted_context_window_used_tokens);
        if let Some(used) = used {
            out.insert("contextWindowUsedTokens".into(), js_number(used));
        }
        Ok(Value::Object(out))
    }

    fn stream_used_tokens(&self) -> Option<f64> {
        let input = self.stream_request_input_usage?;
        let output = self.stream_request_output_tokens?;
        let total = input.input_tokens
            + input.cache_creation_input_tokens
            + input.cache_read_input_tokens
            + output;
        (total > 0.0).then_some(total)
    }

    fn create_usage_updated_event(&self, used: f64) -> Value {
        let mut usage = json!({"contextWindowUsedTokens": js_number(used)});
        if let Some(window) = self.context_window_max_tokens {
            usage["contextWindowMaxTokens"] = js_number(window);
        }
        json!({"type": "usage_updated", "provider": "claude", "usage": usage})
    }

    pub fn build_compaction_usage_event(
        &mut self,
        post_tokens: Option<f64>,
    ) -> Result<Value, String> {
        self.stream_request_input_usage = None;
        self.stream_request_output_tokens = None;
        self.compacted_context_window_used_tokens = post_tokens;
        let mut usage = serde_json::Map::new();
        if let Some(window) = self.context_window_max_tokens {
            usage.insert("contextWindowMaxTokens".into(), js_number(window));
        }
        if let Some(post) = post_tokens {
            usage.insert("contextWindowUsedTokens".into(), js_number(post));
        }
        Ok(json!({"type": "usage_updated", "provider": "claude", "usage": usage}))
    }
}

pub fn publish_usage(usage: Option<Value>) -> Result<Option<Value>, String> {
    let used = opt_prop(usage.as_ref(), "contextWindowUsedTokens");
    let size = opt_prop(usage.as_ref(), "contextWindowMaxTokens");
    let (Some(used), Some(size)) = (used, size) else {
        return Ok(None);
    };
    let mut update = json!({"sessionUpdate": "usage_update", "used": used, "size": size});
    if let Some(cost) = opt_prop(usage.as_ref(), "totalCostUsd") {
        update["cost"] = json!({"amount": cost, "currency": "USD"});
    }
    Ok(Some(update))
}

pub fn read_compaction_metadata(source: Value) -> Result<Option<Value>, String> {
    let Some(source) = object(Some(&source)) else {
        return Ok(None);
    };
    for key in ["compact_metadata", "compactMetadata", "compactionMetadata"] {
        let Some(metadata) = object(opt_prop(Some(source), key)) else {
            continue;
        };
        let nullish = |key: &str| opt_prop(Some(metadata), key).filter(|v| !v.is_null());
        let mut out = serde_json::Map::new();
        if let Some(trigger) = opt_prop(Some(metadata), "trigger").and_then(Value::as_str) {
            out.insert("trigger".into(), json!(trigger));
        }
        let pre = num(nullish("preTokens").or(nullish("pre_tokens")));
        let post = num(nullish("postTokens").or(nullish("post_tokens")));
        if let Some(pre) = pre {
            out.insert("preTokens".into(), js_number(pre));
        }
        if let Some(post) = post {
            out.insert("postTokens".into(), js_number(post));
        }
        return Ok(Some(Value::Object(out)));
    }
    Ok(None)
}

pub fn read_claude_parent_tool_use_id(message: Value) -> Result<Option<String>, String> {
    if !has_key(&message, "parent_tool_use_id")? {
        return Ok(None);
    }
    let heartbeat = prop(&message, "type")? == Some(&json!("tool_progress"))
        && prop(&message, "heartbeat")? == Some(&Value::Bool(true));
    if heartbeat {
        return Ok(None);
    }
    Ok(opt_prop(Some(&message), "parent_tool_use_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from))
}

pub struct Usage {
    state: ClaudeContextUsageState,
    meter: ClaudeResultMeter,
    runtime_model: Option<String>,
}

impl Default for Usage {
    fn default() -> Self {
        Self {
            state: ClaudeContextUsageState::new(None).unwrap_or_default(),
            meter: ClaudeResultMeter::new().unwrap_or_default(),
            runtime_model: None,
        }
    }
}

impl Usage {
    pub fn begin_turn(&mut self) {
        let _ = self.state.begin_turn();
    }

    pub fn query_started(&mut self) {
        let _ = self.meter.query_started();
    }

    pub fn configure_model(&mut self, catalog_window: Option<f64>) {
        let _ = self
            .state
            .set_initial_context_window_max_tokens(catalog_window);
        self.runtime_model = None;
    }

    pub fn observe_init(&mut self, model: &str, catalog_window: Option<f64>) {
        if self.runtime_model.as_deref() != Some(model)
            && let Some(window) = catalog_window
        {
            let _ = self
                .state
                .set_initial_context_window_max_tokens(Some(window));
        }
        self.runtime_model = Some(model.to_string());
    }

    pub fn observe_result(
        &mut self,
        msg: &Value,
        configured_model: Option<&str>,
    ) -> Result<(), String> {
        let model = self
            .runtime_model
            .clone()
            .or(configured_model.map(String::from));
        self.meter.observe(msg.clone(), model).map(drop)
    }

    pub fn updates(
        &mut self,
        msg: &Value,
        configured_model: Option<&str>,
    ) -> Result<Vec<Value>, String> {
        if read_claude_parent_tool_use_id(msg.clone())?.is_some() {
            return Ok(vec![]);
        }
        let model = self
            .runtime_model
            .clone()
            .or(configured_model.map(String::from));
        let mut out = vec![];
        match msg["type"].as_str().unwrap_or_default() {
            "system" if msg["subtype"] == "compact_boundary" => {
                let post = read_compaction_metadata(msg.clone())?
                    .and_then(|metadata| num(opt_prop(Some(&metadata), "postTokens")));
                let event = self.state.build_compaction_usage_event(post)?;
                out.extend(publish_usage(Some(event["usage"].clone()))?);
            }
            "stream_event" => {
                if let Some(event) = self.state.build_stream_usage_event(msg["event"].clone())? {
                    out.extend(publish_usage(Some(event["usage"].clone()))?);
                }
            }
            "result" => {
                let usage = self.state.build_result_usage(msg.clone(), model.clone())?;
                out.extend(publish_usage(Some(usage))?);
                let metrics = self.meter.observe(msg.clone(), model)?;
                if let Some(session) = metrics["session"].as_array().filter(|s| !s.is_empty()) {
                    out.push(json!({"sessionUpdate": "paseo_session_metrics", "metrics": session}));
                }
            }
            _ => {}
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(fields: Value) -> Value {
        let mut base = json!({
            "type": "result",
            "subtype": "success",
            "session_id": "metrics-session",
            "duration_ms": 9_000,
            "duration_api_ms": 6_000,
            "ttft_ms": 800,
            "is_error": false,
            "num_turns": 3,
            "result": "done",
            "stop_reason": "end_turn",
            "total_cost_usd": 0.05,
            "usage": {
                "input_tokens": 1_000,
                "output_tokens": 600,
                "cache_read_input_tokens": 3_000,
                "cache_creation_input_tokens": 0
            },
            "modelUsage": {
                "claude-sonnet-4-6": {"inputTokens": 1_000, "outputTokens": 600},
                "claude-haiku-4-5": {"inputTokens": 500, "outputTokens": 100}
            },
            "permission_denials": [],
            "uuid": "result-1"
        });
        for (key, value) in fields.as_object().into_iter().flatten() {
            base[key] = value.clone();
        }
        base
    }

    fn metric(label: &str, value: &str, tone: Option<&str>) -> Value {
        metric_value(label, value, tone)
    }

    #[test]
    fn a_turn_reports_its_model_timing_steps_tokens_and_cache_and_the_session_its_totals() {
        let mut meter = ClaudeResultMeter::new().expect("the port returns Ok here");
        meter.query_started().expect("the port returns Ok here");
        let got = meter
            .observe(result(json!({})), Some("claude-sonnet-4-6".into()))
            .expect("the port returns Ok here");
        assert_eq!(
            got["turn"],
            json!([
                metric("Model", "claude-sonnet-4-6", None),
                metric("Elapsed", "9.0s", None),
                metric("Model time", "6.0s", None),
                metric("TTFT", "0.8s", None),
                metric("Steps", "3", None),
                metric("Tokens", "1.0K ↑ · 600 ↓", None),
                metric("Cache", "75%", Some("ok")),
            ])
        );
        assert_eq!(
            got["session"],
            json!([
                metric("Tokens", "1.5K ↑ · 700 ↓", None),
                metric("Cache (last turn)", "75%", Some("ok")),
                metric("Cost", "$0.050", None),
            ])
        );
    }

    #[test]
    fn a_turns_cost_is_the_change_in_the_querys_running_total() {
        let mut meter = ClaudeResultMeter::new().expect("the port returns Ok here");
        meter.query_started().expect("the port returns Ok here");
        meter
            .observe(result(json!({"total_cost_usd": 0.05})), None)
            .expect("the port returns Ok here");
        let cost = |meter: &mut ClaudeResultMeter, fields: Value| {
            let got = meter
                .observe(result(fields), None)
                .expect("the port returns Ok here");
            got["turn"]
                .as_array()
                .expect("the port returns Ok here")
                .iter()
                .find(|m| m["label"] == "Cost")
                .map(|m| {
                    m["value"]
                        .as_str()
                        .expect("the port returns Ok here")
                        .to_string()
                })
        };
        assert_eq!(
            cost(&mut meter, json!({"total_cost_usd": 0.08})).as_deref(),
            Some("$0.030")
        );
        assert_eq!(
            cost(
                &mut meter,
                json!({"subtype": "error_during_execution", "total_cost_usd": 0})
            ),
            None
        );
        assert_eq!(
            cost(&mut meter, json!({"total_cost_usd": 0.1})).as_deref(),
            Some("$0.020")
        );
        assert_eq!(cost(&mut meter, json!({"total_cost_usd": 0.01})), None);
        assert_eq!(
            cost(&mut meter, json!({"total_cost_usd": 0.015})).as_deref(),
            Some("$0.005")
        );
        meter.query_started().expect("the port returns Ok here");
        assert_eq!(cost(&mut meter, json!({"total_cost_usd": 0.2})), None);
    }

    #[test]
    fn an_error_result_does_not_replace_the_sessions_totals() {
        let mut meter = ClaudeResultMeter::new().expect("the port returns Ok here");
        let got = meter
            .observe(
                result(json!({"subtype": "error_during_execution", "total_cost_usd": 0})),
                None,
            )
            .expect("the port returns Ok here");
        assert_eq!(got["session"], Value::Null);
    }

    #[test]
    fn missing_or_malformed_values_hide_only_their_metrics() {
        let mut meter = ClaudeResultMeter::new().expect("the port returns Ok here");
        let mut fields = result(json!({
            "duration_api_ms": -1,
            "num_turns": 1,
            "usage": {"output_tokens": 5},
            "modelUsage": {"broken": {}},
        }));
        fields
            .as_object_mut()
            .expect("the port returns Ok here")
            .remove("ttft_ms");
        fields["total_cost_usd"] = json!(null);
        let got = meter
            .observe(fields, None)
            .expect("the port returns Ok here");
        assert_eq!(
            got,
            json!({"turn": [metric("Elapsed", "9.0s", None)], "session": []})
        );
    }

    #[test]
    fn a_null_result_throws_as_the_source_does() {
        let mut meter = ClaudeResultMeter::new().expect("the port returns Ok here");
        assert_eq!(
            meter.observe(Value::Null, None),
            Err("TypeError: Cannot read properties of null (reading 'total_cost_usd')".into())
        );
        assert_eq!(
            meter.observe(json!(0), None),
            Err("TypeError: Cannot use 'in' operator to search for 'ttft_ms' in 0".into())
        );
    }

    #[test]
    fn js_number_formatting_matches_the_source() {
        assert_eq!(to_fixed(2.5, 0), "3");
        assert_eq!(to_fixed(0.0625, 3), "0.063");
        assert_eq!(to_fixed(1.0, 1), "1.0");
        assert_eq!(to_fixed(-0.0, 1), "0.0");
        assert_eq!(js_round(-2.5), -2.0);
        assert_eq!(js_round(2.5), 3.0);
        assert_eq!(number_string(1e21), "1e+21");
        assert_eq!(number_string(1e-7), "1e-7");
        assert_eq!(number_string(0.000001), "0.000001");
        assert_eq!(number_string(123456.5), "123456.5");
    }

    #[test]
    fn formatters_follow_the_source_thresholds() {
        assert_eq!(
            format_metric_duration(0.0)
                .expect("the port returns Ok here")
                .as_deref(),
            Some("0.0s")
        );
        assert_eq!(
            format_metric_duration(49.0)
                .expect("the port returns Ok here")
                .as_deref(),
            Some("<0.1s")
        );
        assert_eq!(
            format_metric_duration(59_900.0)
                .expect("the port returns Ok here")
                .as_deref(),
            Some("59.9s")
        );
        assert_eq!(
            format_metric_duration(60_000.0)
                .expect("the port returns Ok here")
                .as_deref(),
            Some("1m 0s")
        );
        assert_eq!(
            format_metric_duration(599_000.0)
                .expect("the port returns Ok here")
                .as_deref(),
            Some("9m 59s")
        );
        assert_eq!(
            format_metric_tokens(999.0).expect("the port returns Ok here"),
            "999"
        );
        assert_eq!(
            format_metric_tokens(1000.0).expect("the port returns Ok here"),
            "1.0K"
        );
        assert_eq!(
            format_metric_tokens(1_000_000.0).expect("the port returns Ok here"),
            "1.0M"
        );
        assert_eq!(
            format_metric_cost(0.0004)
                .expect("the port returns Ok here")
                .as_deref(),
            Some("<$0.001")
        );
        assert_eq!(
            format_metric_cost(0.9999)
                .expect("the port returns Ok here")
                .as_deref(),
            Some("$1.00")
        );
        assert_eq!(
            format_metric_cost(0.05)
                .expect("the port returns Ok here")
                .as_deref(),
            Some("$0.050")
        );
    }
}
