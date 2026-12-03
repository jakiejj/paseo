//! Usage sources: quota and balance reports for a provider login. Mirrors
//! `packages/plugin/src/server/usage.ts`; field names are snake_case on the wire.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    Default,
    Ok,
    Warning,
    Danger,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UsageWindow {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_label: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub summary: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs_out_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortfall_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<Tone>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BalanceUnit {
    Usd,
    Credits,
    Requests,
    Tokens,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UsageBalance {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    pub unit: BalanceUnit,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<Tone>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UsageDetail {
    pub id: String,
    pub label: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<Tone>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UsageProblem {
    Expired {
        expires_at: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refreshed_by: Option<String>,
    },
    Rejected {
        status: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refreshed_by: Option<String>,
    },
    NoQuota {
        detail: String,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AvailableReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_label: Option<String>,
    /// When the provider measured the quota, if this is an earlier reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
    pub windows: Vec<UsageWindow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub balances: Vec<UsageBalance>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<UsageDetail>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UsageReport {
    Available(AvailableReport),
    Unavailable { problem: UsageProblem },
    Error { error: String },
}

/// One login a source found. `key` is stable across token rotation, `[A-Za-z0-9._-]{1,128}`, and
/// never a credential or raw email.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UsageAccount {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Harness owning this login, e.g. "Claude" or "Codex".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// Provider id associated with this login; a hint for default visibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Store locator, opaque to the daemon; handed back to `fetch`.
    pub input: Value,
}

/// How the provider's CLI is launched on this host, when the daemon knows.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Launch {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Where to look for logins. The daemon fills `home` and `env` (its own environment, plus the
/// agent's for a session scope); sources read these instead of the process environment so tests
/// can point them at fixtures.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsageScope {
    pub home: PathBuf,
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<Launch>,
    #[serde(flatten)]
    pub kind: ScopeKind,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScopeKind {
    Global,
    Session {
        provider: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsageSourceMeta {
    pub id: String,
    pub label: String,
    /// SVG markup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Provider whose resolved launch discovery needs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Provider ids associated with this source; a hint for default visibility.
    #[serde(default)]
    pub providers: Vec<String>,
}

#[async_trait::async_trait]
pub trait UsageSource: Send + Sync {
    fn meta(&self) -> UsageSourceMeta;
    /// Accounts for this scope only. The same key in any scope is the same account.
    async fn discover(&self, scope: &UsageScope) -> anyhow::Result<Vec<UsageAccount>>;
    /// Re-reads the login store (never writes it) and asks the provider. Problems are reports,
    /// not errors.
    async fn fetch(&self, scope: &UsageScope, input: &Value) -> UsageReport;
}

/// A window from a used percentage, like the TS `windowFromUsedPct`.
pub fn window_from_used_pct(
    id: &str,
    label: &str,
    used_pct: Option<f64>,
    resets_at: Option<String>,
) -> UsageWindow {
    UsageWindow {
        id: id.into(),
        label: label.into(),
        used_pct,
        remaining_pct: used_pct.map(|u| (100.0 - u).max(0.0)),
        resets_at,
        ..UsageWindow::default()
    }
}
