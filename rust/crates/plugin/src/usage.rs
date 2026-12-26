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
    pub short_label: Option<String>,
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
    Unavailable {
        problem: UsageProblem,
    },
    Error {
        error: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_at: Option<String>,
    },
    NotFetched,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Refresh {
    #[default]
    Automatic,
    Manual,
}

impl Refresh {
    pub fn is_automatic(&self) -> bool {
        *self == Refresh::Automatic
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UsageAccount {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub input: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Launch {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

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
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        offline: bool,
    },
}

fn nonempty_strings<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    Vec::<String>::deserialize(d)?
        .into_iter()
        .map(|value| {
            let value = value.trim();
            if value.is_empty() {
                return Err(serde::de::Error::custom("expected a nonempty string"));
            }
            Ok(value.to_owned())
        })
        .collect()
}

#[cfg(test)]
#[test]
fn usage_metadata_trims_provider_and_locator_names_and_rejects_blanks() {
    use serde_json::{from_value, json};
    let mut value =
        json!({"id":"acme","label":"Acme","providers":[" acme "],"locator_env_keys":[" STORE "]});
    let meta = from_value::<UsageSourceMeta>(value.clone()).expect("valid metadata");
    assert_eq!(meta.providers, ["acme"]);
    assert_eq!(meta.locator_env_keys, ["STORE"]);
    for field in ["providers", "locator_env_keys"] {
        value[field] = json!([" "]);
        assert!(from_value::<UsageSourceMeta>(value.clone()).is_err());
        value[field] = json!([]);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsageSourceMeta {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, deserialize_with = "nonempty_strings")]
    pub providers: Vec<String>,
    #[serde(
        default,
        deserialize_with = "nonempty_strings",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub locator_env_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Refresh::is_automatic")]
    pub refresh: Refresh,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl_ms: Option<u64>,
}

#[async_trait::async_trait]
pub trait UsageSource: Send + Sync {
    fn meta(&self) -> UsageSourceMeta;
    async fn discover(&self, scope: &UsageScope) -> anyhow::Result<Vec<UsageAccount>>;
    async fn fetch(&self, scope: &UsageScope, input: &Value) -> UsageReport;
}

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

pub fn is_wrapper_launch(
    launch: Option<&Launch>,
    expected_binary: &str,
    isolating_flags: &[&str],
) -> bool {
    let Some(launch) = launch else {
        return false;
    };
    let command = launch.command.trim();
    if command.is_empty() {
        return false;
    }
    let normalized = command.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or("").to_lowercase();
    let stem = [".exe", ".cmd", ".bat", ".ps1"]
        .iter()
        .find_map(|ext| base.strip_suffix(ext))
        .unwrap_or(&base);
    if stem != expected_binary.to_lowercase() {
        return true;
    }
    launch
        .args
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| {
            isolating_flags
                .iter()
                .any(|flag| matches_isolating_flag(arg, flag))
        })
}

fn matches_isolating_flag(arg: &str, flag: &str) -> bool {
    if flag.starts_with("--") {
        arg == flag
            || arg
                .strip_prefix(flag)
                .is_some_and(|rest| rest.starts_with('='))
    } else if flag.starts_with('-') && flag.len() == 2 {
        arg == flag || arg.starts_with(flag)
    } else {
        arg == flag
    }
}

#[cfg(test)]
mod wrapper_launch_tests {
    use super::*;

    const CLAUDE_FLAGS: &[&str] = &["--settings", "--setting-sources", "--bare"];
    const CODEX_FLAGS: &[&str] = &["-c", "--config", "-p", "--profile"];

    fn launch(command: &str, args: &[&str]) -> Launch {
        Launch {
            command: command.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            env: BTreeMap::new(),
        }
    }

    #[test]
    fn the_stock_binary_with_harmless_flags_is_not_a_wrapper() {
        assert!(!is_wrapper_launch(None, "claude", CLAUDE_FLAGS));
        assert!(!is_wrapper_launch(
            Some(&launch("   ", &[])),
            "claude",
            CLAUDE_FLAGS
        ));
        assert!(!is_wrapper_launch(
            Some(&launch("claude", &["--chrome"])),
            "claude",
            CLAUDE_FLAGS
        ));
        assert!(!is_wrapper_launch(
            Some(&launch(
                "C:\\Users\\alice\\.local\\bin\\claude.exe",
                &["--chrome", "-C", "dir"]
            )),
            "claude",
            CLAUDE_FLAGS,
        ));
        assert!(!is_wrapper_launch(
            Some(&launch(
                "/opt/claude-nightly/claude",
                &["--settings-extra", "--", "--bare"]
            )),
            "claude",
            CLAUDE_FLAGS,
        ));
    }

    #[test]
    fn a_renamed_binary_is_a_wrapper() {
        assert!(is_wrapper_launch(
            Some(&launch("/opt/homebrew/bin/teamclaude", &[])),
            "claude",
            &[]
        ));
        assert!(is_wrapper_launch(
            Some(&launch("claude-proxy-wrapper.cmd", &[])),
            "claude",
            CLAUDE_FLAGS
        ));
    }

    #[test]
    fn an_isolating_flag_before_double_dash_makes_a_wrapper() {
        assert!(is_wrapper_launch(
            Some(&launch("claude", &["--settings", "x.json"])),
            "claude",
            CLAUDE_FLAGS
        ));
        assert!(is_wrapper_launch(
            Some(&launch("claude", &["--bare"])),
            "claude",
            CLAUDE_FLAGS
        ));
        assert!(is_wrapper_launch(
            Some(&launch("claude", &["--settings=x.json"])),
            "claude",
            CLAUDE_FLAGS
        ));
        assert!(is_wrapper_launch(
            Some(&launch("codex", &["-c", "model=x"])),
            "codex",
            CODEX_FLAGS
        ));
        assert!(is_wrapper_launch(
            Some(&launch("codex", &["-cmodel=x"])),
            "codex",
            CODEX_FLAGS
        ));
        assert!(is_wrapper_launch(
            Some(&launch("codex", &["--profile=work"])),
            "codex",
            CODEX_FLAGS
        ));
        assert!(!is_wrapper_launch(
            Some(&launch("claude", &["--bare"])),
            "claude",
            &[]
        ));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileTarget {
    pub provider: String,
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProfileUsageReport {
    pub id: String,
    pub compact: Value,
}

#[async_trait::async_trait]
pub trait ProfileUsage: Send + Sync {
    async fn profile_usage(&self, targets: &[ProfileTarget]) -> Vec<Vec<ProfileUsageReport>>;
}
