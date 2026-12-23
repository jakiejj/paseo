//! `GET /backend-api/wham/usage` body → report. Port of `responseSchema` (with zod's coercion
//! rules) and the window, spend-limit and credit mapping in `fetchUsage`.

use paseo_plugin::usage::{
    AvailableReport, BalanceUnit, Tone, UsageBalance, UsageReport, UsageWindow,
};
use serde_json::{Map, Value};

use super::js::{encode_uri_component, iso_from_millis, number_to_string, to_number};

type Obj = Map<String, Value>;

fn invalid(path: &str, expected: &str) -> String {
    format!("Invalid Codex usage response at {path}: expected {expected}")
}

fn coerce(value: &Value, path: &str) -> Result<f64, String> {
    let n = to_number(value);
    if n.is_finite() {
        Ok(n)
    } else {
        Err(invalid(path, "a finite number"))
    }
}

/// `number.optional()`: a missing key is absent; anything else is coerced, `null` to 0.
fn optional_number(obj: &Obj, key: &str, path: &str) -> Result<Option<f64>, String> {
    obj.get(key)
        .map(|v| coerce(v, &format!("{path}.{key}")))
        .transpose()
}

/// `number.nullish()`: missing and `null` are absent.
fn nullish_number(obj: &Obj, key: &str, path: &str) -> Result<Option<f64>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => coerce(v, &format!("{path}.{key}")).map(Some),
    }
}

/// `z.string().optional()`.
fn optional_string(obj: &Obj, key: &str, path: &str) -> Result<Option<String>, String> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(invalid(&format!("{path}.{key}"), "a string")),
    }
}

/// `z.object(...).nullish()`.
fn nullish_object<'a>(obj: &'a Obj, key: &str, path: &str) -> Result<Option<&'a Obj>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(o)) => Ok(Some(o)),
        Some(_) => Err(invalid(&format!("{path}.{key}"), "an object")),
    }
}

struct Slot {
    used_percent: Option<f64>,
    reset_at: Option<f64>,
    limit_window_seconds: Option<f64>,
}

#[derive(Default)]
struct RateLimit {
    primary: Option<Slot>,
    secondary: Option<Slot>,
}

struct AdditionalLimit {
    limit_name: Option<String>,
    metered_feature: Option<String>,
    rate_limit: Option<RateLimit>,
}

struct IndividualLimit {
    balance: Option<UsageBalance>,
    used_percent: Option<f64>,
    remaining_percent: Option<f64>,
    reset_at: Option<f64>,
}

struct Response {
    plan_type: Option<String>,
    rate_limit: Option<RateLimit>,
    additional_rate_limits: Vec<AdditionalLimit>,
    code_review_rate_limit: Option<RateLimit>,
    individual_limit: Option<IndividualLimit>,
    credit_balance: Option<f64>,
}

fn parse_slot(obj: &Obj, path: &str) -> Result<Slot, String> {
    Ok(Slot {
        used_percent: optional_number(obj, "used_percent", path)?,
        reset_at: optional_number(obj, "reset_at", path)?,
        limit_window_seconds: nullish_number(obj, "limit_window_seconds", path)?,
    })
}

fn parse_rate_limit(obj: &Obj, key: &str, path: &str) -> Result<Option<RateLimit>, String> {
    let Some(rate) = nullish_object(obj, key, path)? else {
        return Ok(None);
    };
    let path = format!("{path}.{key}");
    let slot = |name: &str| -> Result<Option<Slot>, String> {
        nullish_object(rate, name, &path)?
            .map(|o| parse_slot(o, &format!("{path}.{name}")))
            .transpose()
    };
    Ok(Some(RateLimit {
        primary: slot("primary_window")?,
        secondary: slot("secondary_window")?,
    }))
}

fn parse_response(value: &Value) -> Result<Response, String> {
    let root = value
        .as_object()
        .ok_or_else(|| invalid("the root", "an object"))?;
    let p = "response";
    optional_string(root, "email", p)?;
    let additional_rate_limits = match root.get("additional_rate_limits") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let path = format!("{p}.additional_rate_limits[{i}]");
                let obj = item
                    .as_object()
                    .ok_or_else(|| invalid(&path, "an object"))?;
                Ok(AdditionalLimit {
                    limit_name: optional_string(obj, "limit_name", &path)?,
                    metered_feature: optional_string(obj, "metered_feature", &path)?,
                    rate_limit: parse_rate_limit(obj, "rate_limit", &path)?,
                })
            })
            .collect::<Result<_, String>>()?,
        Some(_) => return Err(invalid("response.additional_rate_limits", "an array")),
    };
    let individual_limit = match nullish_object(root, "spend_control", p)? {
        None => None,
        Some(spend) => {
            let path = "response.spend_control";
            match nullish_object(spend, "individual_limit", path)? {
                None => None,
                Some(limit) => {
                    let path = "response.spend_control.individual_limit";
                    Some(IndividualLimit {
                        balance: spend_balance(limit),
                        used_percent: nullish_number(limit, "used_percent", path)?,
                        remaining_percent: nullish_number(limit, "remaining_percent", path)?,
                        reset_at: nullish_number(limit, "reset_at", path)?,
                    })
                }
            }
        }
    };
    let credit_balance = match nullish_object(root, "credits", p)? {
        None => None,
        Some(credits) => optional_number(credits, "balance", "response.credits")?,
    };
    Ok(Response {
        plan_type: optional_string(root, "plan_type", p)?,
        rate_limit: parse_rate_limit(root, "rate_limit", p)?,
        additional_rate_limits,
        code_review_rate_limit: parse_rate_limit(root, "code_review_rate_limit", p)?,
        individual_limit,
        credit_balance,
    })
}

/// `toneFromUsedPct`.
fn tone_from_used_pct(used: Option<f64>) -> Tone {
    match used {
        None => Tone::Default,
        Some(u) if u > 90.0 => Tone::Danger,
        Some(u) if u >= 70.0 => Tone::Warning,
        Some(_) => Tone::Ok,
    }
}

/// `balanceToneFromRemaining`.
fn balance_tone_from_remaining(remaining: f64) -> Tone {
    if remaining <= 0.0 {
        Tone::Danger
    } else {
        Tone::Ok
    }
}

/// Unix seconds → ISO timestamp; JavaScript throws on an out-of-range date and so do we.
fn reset_iso(seconds: Option<f64>) -> Result<Option<String>, String> {
    seconds
        .map(|s| iso_from_millis(s * 1000.0).ok_or_else(|| "Invalid time value".to_owned()))
        .transpose()
}

struct Name {
    id: String,
    label: String,
    short_label: String,
}

/// `durationWindowName`.
fn duration_window_name(seconds: f64) -> Name {
    if seconds == 604_800.0 {
        return Name {
            id: "weekly".into(),
            label: "Weekly".into(),
            short_label: "wk".into(),
        };
    }
    let id = if seconds == 18_000.0 {
        "five_hour".into()
    } else {
        format!("{}s", number_to_string(seconds))
    };
    const UNITS: [(f64, &str, &str); 4] = [
        (86_400.0, "day", "d"),
        (3_600.0, "hour", "h"),
        (60.0, "minute", "m"),
        (1.0, "second", "s"),
    ];
    let (size, unit, short) = UNITS
        .into_iter()
        .find(|(size, _, _)| seconds % size == 0.0)
        .unwrap_or(UNITS[3]);
    let amount = number_to_string(seconds / size);
    Name {
        id,
        label: format!("{amount}-{unit}"),
        short_label: format!("{amount}{short}"),
    }
}

/// The wire type is whole seconds; a fractional length keeps its label but no duration.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn whole_seconds(d: f64) -> Option<u64> {
    (d.fract() == 0.0 && d > 0.0 && d < 1.8e19).then_some(d as u64)
}

struct Scope {
    id: String,
    label: String,
}

/// `windowFromReportedDuration`. Codex does not always report a length; a slot is then an
/// unknown limit, never evidence of a five-hour or weekly period.
fn window_from_slot(
    slot: &Slot,
    primary: bool,
    scope: Option<&Scope>,
    summary: bool,
) -> Result<UsageWindow, String> {
    let duration = slot
        .limit_window_seconds
        .filter(|d| d.is_finite() && *d > 0.0);
    let name = match duration {
        Some(d) => duration_window_name(d),
        None if primary => Name {
            id: "unknown_primary".into(),
            label: "Primary limit".into(),
            short_label: String::new(),
        },
        None => Name {
            id: "unknown_secondary".into(),
            label: "Secondary limit".into(),
            short_label: String::new(),
        },
    };
    let (id, label, short_label) = match scope {
        Some(scope) => (
            format!("{}:{}", scope.id, name.id),
            format!("{} · {}", scope.label, name.label),
            if name.short_label.is_empty() {
                scope.label.clone()
            } else {
                format!("{} {}", scope.label, name.short_label)
            },
        ),
        None => (name.id, name.label, name.short_label),
    };
    let used = slot.used_percent;
    Ok(UsageWindow {
        id,
        label,
        short_label: Some(short_label),
        summary,
        used_pct: used,
        remaining_pct: used.map(|u| (100.0 - u).max(0.0)),
        resets_at: reset_iso(slot.reset_at)?,
        duration_seconds: duration.and_then(whole_seconds),
        tone: Some(tone_from_used_pct(used)),
        ..UsageWindow::default()
    })
}

fn usage_windows(
    rate: Option<&RateLimit>,
    scope: Option<&Scope>,
    summary: bool,
) -> Result<Vec<UsageWindow>, String> {
    let Some(rate) = rate else {
        return Ok(Vec::new());
    };
    [(&rate.primary, true), (&rate.secondary, false)]
        .into_iter()
        .filter_map(|(slot, primary)| slot.as_ref().map(|s| (s, primary)))
        .map(|(slot, primary)| window_from_slot(slot, primary, scope, summary))
        .collect()
}

/// Absolute spend can be present without a percentage. Keep malformed extras out of the
/// balance without losing the vendor's windows.
fn spend_balance(obj: &Obj) -> Option<UsageBalance> {
    let (id, label, unit) = match obj
        .get("unit")?
        .as_str()?
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "credit" | "credits" => (
            "individual_limit_credits",
            "Spend credits",
            BalanceUnit::Credits,
        ),
        "usd" => ("individual_limit_usd", "Spend limit", BalanceUnit::Usd),
        _ => return None,
    };
    let amount = |key: &str| {
        let value = obj.get(key)?;
        if !value.is_number() && !value.as_str().is_some_and(|s| !s.trim().is_empty()) {
            return None;
        }
        let n = to_number(value);
        n.is_finite().then_some(n)
    };
    let used = amount("used");
    let limit = amount("limit");
    let remaining = amount("remaining").or_else(|| Some((limit? - used?).max(0.0)));
    if used.is_none() && remaining.is_none() && limit.is_none() {
        return None;
    }
    let pct = used
        .zip(limit)
        .filter(|(_, cap)| *cap > 0.0)
        .map(|(u, cap)| u / cap * 100.0);
    Some(UsageBalance {
        id: id.into(),
        label: label.into(),
        short_label: Some("spend".into()),
        used,
        remaining,
        limit,
        unit,
        resets_at: None,
        tone: Some(tone_from_used_pct(pct)),
    })
}

fn individual_window(limit: &IndividualLimit) -> Result<Option<UsageWindow>, String> {
    let Some(used) = limit
        .used_percent
        .or(limit.remaining_percent.map(|r| 100.0 - r))
    else {
        return Ok(None);
    };
    Ok(Some(UsageWindow {
        id: "individual_limit".into(),
        label: "Individual spend limit".into(),
        summary: true,
        used_pct: Some(used),
        remaining_pct: Some(limit.remaining_percent.unwrap_or((100.0 - used).max(0.0))),
        resets_at: reset_iso(limit.reset_at)?,
        tone: Some(tone_from_used_pct(Some(used))),
        ..UsageWindow::default()
    }))
}

/// The JSON body (already checked not to be HTML) → available report. `Err` carries the message
/// the TS plugin would throw.
pub fn map_usage(body: &str) -> Result<UsageReport, String> {
    map_usage_value(&serde_json::from_str(body).map_err(|e| e.to_string())?)
}

/// [`map_usage`] for a body already parsed; a keyring login's limits are converted into it.
pub fn map_usage_value(body: &Value) -> Result<UsageReport, String> {
    let usage = parse_response(body)?;
    let mut windows = usage_windows(usage.rate_limit.as_ref(), None, true)?;
    for limit in &usage.additional_rate_limits {
        let identity = limit
            .metered_feature
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(limit.limit_name.as_deref().filter(|s| !s.is_empty()));
        // An unnamed limit has no stable quota identity.
        let Some(identity) = identity else { continue };
        let scope = Scope {
            id: format!("limit:{}", encode_uri_component(identity)),
            label: limit
                .limit_name
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(identity)
                .to_owned(),
        };
        windows.extend(usage_windows(
            limit.rate_limit.as_ref(),
            Some(&scope),
            false,
        )?);
    }
    if let Some(limit) = &usage.individual_limit {
        windows.extend(individual_window(limit)?);
    }
    let code_review = Scope {
        id: "code_review".into(),
        label: "Code review".into(),
    };
    windows.extend(usage_windows(
        usage.code_review_rate_limit.as_ref(),
        Some(&code_review),
        false,
    )?);
    let balances = usage
        .credit_balance
        .map(|balance| UsageBalance {
            id: "credits".into(),
            label: "Credits".into(),
            short_label: Some("cr".into()),
            used: None,
            remaining: Some(balance),
            limit: None,
            unit: BalanceUnit::Credits,
            resets_at: None,
            tone: Some(balance_tone_from_remaining(balance)),
        })
        .into_iter()
        .chain(usage.individual_limit.and_then(|l| l.balance))
        .collect();
    Ok(UsageReport::Available(AvailableReport {
        plan_label: usage.plan_type,
        observed_at: None,
        windows,
        balances,
        details: Vec::new(),
    }))
}
