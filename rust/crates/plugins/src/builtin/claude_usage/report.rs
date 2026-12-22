//! `/api/oauth/usage` response → windows, balances and details. Port of the mapping half of
//! `plugins/claude-usage-source/server/usage.ts`.

use std::collections::HashSet;

use paseo_plugin::usage::{
    AvailableReport, BalanceUnit, Tone, UsageBalance, UsageDetail, UsageWindow,
    window_from_used_pct,
};
use serde_json::Value;

use super::json::{
    Mismatch, Obj, coerce_finite, nullish_coerce, nullish_obj, nullish_str, opt_bool,
};

const SCOPED_WEEKLY_KIND: &str = "weekly_scoped";
const WEEK_SECONDS: u64 = 7 * 86_400;

#[derive(Debug, Clone, PartialEq)]
pub struct ApiWindow {
    pub utilization: f64,
    pub resets_at: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExtraUsage {
    pub is_enabled: Option<bool>,
    pub monthly_limit: Option<f64>,
    pub used_credits: Option<f64>,
    pub currency: Option<String>,
}

/// The TS `ClaudeUsageResponseSchema`. `limits` stays raw: entries are validated one at a time.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageResponse {
    pub five_hour: Option<ApiWindow>,
    pub seven_day: Option<ApiWindow>,
    pub seven_day_opus: Option<ApiWindow>,
    pub seven_day_omelette: Option<ApiWindow>,
    pub limits: Option<Vec<Value>>,
    pub extra_usage: Option<ExtraUsage>,
}

fn api_window(obj: &Obj, key: &str) -> Result<Option<ApiWindow>, Mismatch> {
    let Some(window) = nullish_obj(obj, key)? else {
        return Ok(None);
    };
    Ok(Some(ApiWindow {
        utilization: coerce_finite(&format!("{key}.utilization"), window.get("utilization"))?,
        resets_at: nullish_str(window, "resets_at")?,
    }))
}

pub fn parse_response(value: &Value) -> Result<UsageResponse, Mismatch> {
    let Some(obj) = value.as_object() else {
        return Err(Mismatch("expected object".into()));
    };
    let limits = match obj.get("limits") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => Some(items.clone()),
        Some(_) => return Err(Mismatch("limits: expected array".into())),
    };
    let extra_usage = match nullish_obj(obj, "extra_usage")? {
        None => None,
        Some(extra) => Some(ExtraUsage {
            is_enabled: opt_bool(extra, "is_enabled")?,
            monthly_limit: nullish_coerce(extra, "monthly_limit")?,
            used_credits: nullish_coerce(extra, "used_credits")?,
            currency: nullish_str(extra, "currency")?,
        }),
    };
    Ok(UsageResponse {
        five_hour: api_window(obj, "five_hour")?,
        seven_day: api_window(obj, "seven_day")?,
        seven_day_opus: api_window(obj, "seven_day_opus")?,
        seven_day_omelette: api_window(obj, "seven_day_omelette")?,
        limits,
        extra_usage,
    })
}

/// Same scale as the TS `toneFromUsedPct`.
pub fn tone_from_used_pct(used_pct: Option<f64>) -> Tone {
    match used_pct {
        None => Tone::Default,
        Some(p) if p > 90.0 => Tone::Danger,
        Some(p) if p >= 70.0 => Tone::Warning,
        Some(_) => Tone::Ok,
    }
}

/// "Pro 1x" from `subscriptionType` "pro" and `rateLimitTier` "default_1x".
pub fn plan_label(
    subscription_type: Option<&str>,
    rate_limit_tier: Option<&str>,
) -> Option<String> {
    let subscription = subscription_type.filter(|s| !s.is_empty())?;
    let mut chars = subscription.chars();
    let label = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect::<String>(),
        None => String::new(),
    };
    match rate_limit_tier.and_then(|tier| tier.split('_').next_back()) {
        Some(tier) if !tier.is_empty() => Some(format!("{label} {tier}")),
        _ => Some(label),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dimension {
    Model,
    Surface,
}

impl Dimension {
    fn as_str(self) -> &'static str {
        match self {
            Dimension::Model => "model",
            Dimension::Surface => "surface",
        }
    }
}

/// A weekly limit scoped to one model or surface, from either the legacy `seven_day_<model>` key
/// or a `limits[]` entry. The two shapes are reconciled once, in [`reconcile`].
#[derive(Debug, Clone, PartialEq)]
struct ScopedLimit {
    dimension: Dimension,
    /// The API's own identifier.
    id: Option<String>,
    /// Display name, or the id when the API sends no display name.
    name: String,
    used_pct: Option<f64>,
    resets_at: Option<String>,
}

/// Fold a name down to the characters an id may carry.
fn normalize_name(name: &str) -> String {
    let lower = name.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    let mut in_gap = false;
    for c in lower.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
            in_gap = false;
        } else if !in_gap {
            out.push('_');
            in_gap = true;
        }
    }
    out.trim_matches('_').to_string()
}

/// The single definition of identity for scoped limits: never across dimensions; ids decide when
/// both sides have one; otherwise the normalized name (the only link from a legacy key).
fn is_same_limit(a: &ScopedLimit, b: &ScopedLimit) -> bool {
    if a.dimension != b.dimension {
        return false;
    }
    if let (Some(a_id), Some(b_id)) = (&a.id, &b.id) {
        return a_id == b_id;
    }
    normalize_name(&a.name) == normalize_name(&b.name)
}

/// One limit per identity. A `limits[]` entry wins on identity; each nullable value falls back to
/// its twin.
fn reconcile(legacy: Vec<ScopedLimit>, from_limits: Vec<ScopedLimit>) -> Vec<ScopedLimit> {
    let mut reconciled = legacy;
    for limit in from_limits {
        match reconciled.iter().position(|c| is_same_limit(c, &limit)) {
            None => reconciled.push(limit),
            Some(index) => {
                let twin = &reconciled[index];
                let merged = ScopedLimit {
                    used_pct: limit.used_pct.or(twin.used_pct),
                    resets_at: limit.resets_at.clone().or_else(|| twin.resets_at.clone()),
                    ..limit
                };
                reconciled[index] = merged;
            }
        }
    }
    reconciled
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// A `limits[]` entry, validated on its own so one bad entry cannot fail the response.
fn scoped_limit_from_entry(entry: &Value) -> Result<Option<ScopedLimit>, Mismatch> {
    let Some(obj) = entry.as_object() else {
        return Err(Mismatch("expected object".into()));
    };
    let kind = match obj.get("kind") {
        Some(Value::String(kind)) => kind.clone(),
        _ => return Err(Mismatch("kind: expected string".into())),
    };
    let percent = nullish_coerce(obj, "percent")?;
    let resets_at = nullish_str(obj, "resets_at")?;
    let scope = nullish_obj(obj, "scope")?;
    let mut labels = Vec::new();
    for dimension in [Dimension::Model, Dimension::Surface] {
        let label = match scope {
            Some(scope) => match nullish_obj(scope, dimension.as_str())? {
                Some(label) => Some((
                    nullish_str(label, "id")?,
                    nullish_str(label, "display_name")?,
                )),
                None => None,
            },
            None => None,
        };
        labels.push((dimension, label));
    }
    if kind != SCOPED_WEEKLY_KIND {
        return Ok(None);
    }
    for (dimension, label) in labels {
        let (id, display) = label.unwrap_or((None, None));
        let id = id
            .map(|i| js_trim(&i).to_string())
            .filter(|i| !i.is_empty());
        let name = display
            .map(|d| js_trim(&d).to_string())
            .filter(|d| !d.is_empty())
            .or_else(|| id.clone());
        if let Some(name) = name {
            return Ok(Some(ScopedLimit {
                dimension,
                id,
                name,
                used_pct: percent,
                resets_at,
            }));
        }
    }
    tracing::warn!("Skipping scoped Claude usage limit with no resolvable scope name");
    Ok(None)
}

fn scoped_limits_from_response(limits: Option<&[Value]>) -> Vec<ScopedLimit> {
    let mut parsed = Vec::new();
    for entry in limits.unwrap_or_default() {
        match scoped_limit_from_entry(entry) {
            Ok(Some(limit)) => parsed.push(limit),
            Ok(None) => {}
            Err(Mismatch(err)) => {
                tracing::warn!(%err, "Skipping unparseable Claude usage limit entry");
            }
        }
    }
    parsed
}

fn legacy_scoped_limits(resp: &UsageResponse) -> Vec<ScopedLimit> {
    [
        (&resp.seven_day_opus, "Opus"),
        (&resp.seven_day_omelette, "Omelette"),
    ]
    .into_iter()
    .filter_map(|(window, name)| {
        window.as_ref().map(|w| ScopedLimit {
            dimension: Dimension::Model,
            id: None,
            name: name.into(),
            used_pct: Some(w.utilization),
            resets_at: w.resets_at.clone(),
        })
    })
    .collect()
}

fn window(
    id: String,
    label: String,
    short_label: String,
    summary: bool,
    used_pct: Option<f64>,
    duration_seconds: u64,
    resets_at: Option<String>,
) -> UsageWindow {
    UsageWindow {
        short_label: Some(short_label),
        summary,
        duration_seconds: Some(duration_seconds),
        tone: Some(tone_from_used_pct(used_pct)),
        ..window_from_used_pct(&id, &label, used_pct, resets_at)
    }
}

fn unscoped_windows(resp: &UsageResponse) -> Vec<UsageWindow> {
    [
        (&resp.five_hour, "five_hour", "Session", "5h", 5 * 3600),
        (&resp.seven_day, "weekly", "Weekly", "wk", WEEK_SECONDS),
    ]
    .into_iter()
    .filter_map(|(api, id, label, short, duration)| {
        api.as_ref().map(|w| {
            window(
                id.into(),
                label.into(),
                short.into(),
                true,
                Some(w.utilization),
                duration,
                w.resets_at.clone(),
            )
        })
    })
    .collect()
}

/// Window ids are React keys: stable and unique. An API id is used verbatim; only a name fallback
/// is normalized. A residual collision gets a numeric suffix rather than a dropped bar.
fn scoped_windows(limits: Vec<ScopedLimit>) -> Vec<UsageWindow> {
    let mut taken = HashSet::new();
    limits
        .into_iter()
        .map(|limit| {
            let candidate = format!(
                "weekly_{}_{}",
                limit.dimension.as_str(),
                limit
                    .id
                    .clone()
                    .unwrap_or_else(|| normalize_name(&limit.name))
            );
            let mut id = candidate.clone();
            let mut suffix = 2;
            while taken.contains(&id) {
                id = format!("{candidate}_{suffix}");
                suffix += 1;
            }
            taken.insert(id.clone());
            // Emitted even at 0% and inactive so the bar never comes and goes between refreshes.
            window(
                id,
                format!("Weekly \u{b7} {}", limit.name),
                format!("wk {}", limit.name),
                false,
                limit.used_pct,
                WEEK_SECONDS,
                limit.resets_at,
            )
        })
        .collect()
}

fn extra_usage_balances(extra: Option<&ExtraUsage>) -> Vec<UsageBalance> {
    let Some(extra) = extra else {
        return Vec::new();
    };
    if extra.currency.as_deref().map(str::to_uppercase).as_deref() != Some("USD") {
        return Vec::new();
    }
    let used = extra.used_credits.map(|c| c / 100.0);
    let limit = extra.monthly_limit.map(|c| c / 100.0);
    if used.is_none() && limit.is_none() {
        return Vec::new();
    }
    let (remaining, used_pct) = match (used, limit) {
        (Some(used), Some(limit)) => (
            Some((limit - used).max(0.0)),
            (limit > 0.0).then(|| used / limit * 100.0),
        ),
        _ => (None, None),
    };
    vec![UsageBalance {
        id: "extra_usage_monthly".into(),
        label: "Extra usage".into(),
        short_label: Some("extra".into()),
        used,
        remaining,
        limit,
        unit: BalanceUnit::Usd,
        resets_at: None,
        tone: Some(tone_from_used_pct(used_pct)),
    }]
}

/// The available report for a parsed response.
pub fn available_report(resp: &UsageResponse, plan: Option<String>) -> AvailableReport {
    let scoped = reconcile(
        legacy_scoped_limits(resp),
        scoped_limits_from_response(resp.limits.as_deref()),
    );
    let mut windows = unscoped_windows(resp);
    windows.extend(scoped_windows(scoped));
    if windows.is_empty() {
        // The previous shape change went unnoticed because the response described nothing.
        tracing::warn!("Claude usage response parsed but produced no windows");
    }
    let mut details = Vec::new();
    if let Some(enabled) = resp.extra_usage.as_ref().and_then(|e| e.is_enabled) {
        details.push(UsageDetail {
            id: "extra_usage".into(),
            label: "Extra usage".into(),
            value: if enabled { "Enabled" } else { "Disabled" }.into(),
            tone: None,
        });
    }
    AvailableReport {
        plan_label: plan,
        observed_at: None,
        windows,
        balances: extra_usage_balances(resp.extra_usage.as_ref()),
        details,
    }
}
