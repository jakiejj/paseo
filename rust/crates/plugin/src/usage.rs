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
    /// A few characters naming the balance where space is tight, e.g. "cr" or "extra". An empty
    /// string shows the amount alone; leaving it out shows `label`.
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
    Unavailable {
        problem: UsageProblem,
    },
    Error {
        error: String,
        /// ISO time when fetching again can succeed, such as when a vendor's rate limit ends. The
        /// engine does not fetch this account before then, except on the user's Refresh.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_at: Option<String>,
    },
    /// A [`Refresh::Manual`] source's report before the user first refreshes it. The engine makes
    /// it; sources never return it.
    NotFetched,
}

/// When the engine fetches a source.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Refresh {
    /// On every list, cached for the engine's TTL.
    #[default]
    Automatic,
    /// Only on the user's Refresh, never on a list or poll. For sources whose every fetch costs
    /// the user something, such as a vendor's quota check.
    Manual,
}

impl Refresh {
    pub fn is_automatic(&self) -> bool {
        *self == Refresh::Automatic
    }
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
        /// Discover observation targets without contacting the vendor.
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
    /// SVG markup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Provider whose resolved launch this source owns: a configured-provider scope for it
    /// carries that provider's `launch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Provider ids associated with this source: a hint for default visibility, and the
    /// configured providers whose scopes this source is asked to discover.
    #[serde(default, deserialize_with = "nonempty_strings")]
    pub providers: Vec<String>,
    /// Non-secret config-directory or credential-store locator variables a configured-provider
    /// scope forwards in `env`, besides the OS base keys (`HOME`, `XDG_*`, ...). Anything else a
    /// provider configures stays out of `env`. The owner still receives the full `launch.env`.
    #[serde(
        default,
        deserialize_with = "nonempty_strings",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub locator_env_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Refresh::is_automatic")]
    pub refresh: Refresh,
    /// How long the engine caches a successful automatic fetch, in milliseconds. Absent (or zero)
    /// uses the engine's TTL, five minutes. Ignored for a [`Refresh::Manual`] source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl_ms: Option<u64>,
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

/// Whether a provider launch makes its usage endpoint foreign to the stock binary: a different
/// executable (a wrapper script), or an isolating flag before `--`. Other flags are harmless and
/// keep the local store. Long flags (`--name`) match `--name` and `--name=value`; short flags
/// (`-x`) match `-x`, `-xvalue` and `-x=value`. Mirrors the TypeScript `isWrapperLaunch`.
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
        // Flags after `--` are operands, not options.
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
        // Without an isolating list, the same arguments are harmless.
        assert!(!is_wrapper_launch(
            Some(&launch("claude", &["--bare"])),
            "claude",
            &[]
        ));
    }
}

/// One provider (and model) a profile targets: the session scope its usage is read in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileTarget {
    pub provider: String,
    pub model: Option<String>,
}

/// A profile target's usage: each report as its id and the compact view clients show.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileUsageReport {
    pub id: String,
    pub compact: Value,
}

/// Resolves the usage of profile targets, per target in order. The plugins crate implements it;
/// `profiles.list` reads it through the agents service, which the daemon injects.
#[async_trait::async_trait]
pub trait ProfileUsage: Send + Sync {
    async fn profile_usage(&self, targets: &[ProfileTarget]) -> Vec<Vec<ProfileUsageReport>>;
}
