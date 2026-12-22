//! Port of `plugins/antigravity-provider/server/usage.ts`: Antigravity plan quota from
//! `agy -p /usage --output-format json`.
//!
//! Each `agy -p /usage` refreshes the quota on Google's backend, and Google publishes no safe
//! polling interval; its CLI maintainers ask callers to run it only when the user asks. So the
//! source is [`Refresh::Manual`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use paseo_plugin::async_trait;
use paseo_plugin::usage::{
    AvailableReport, Launch, Refresh, UsageAccount, UsageProblem, UsageReport, UsageScope,
    UsageSource, UsageSourceMeta, UsageWindow, window_from_used_pct,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

use crate::builtin::claude_usage::tone_from_used_pct;
use crate::builtin::codex_usage::hash_account_key;

pub const SOURCE_ID: &str = "antigravity";
const ICON: &str = include_str!("icon.svg");
const TIMEOUT: Duration = Duration::from_secs(18);
const MAX_OUTPUT: u64 = 1024 * 1024;
const FETCH_FAILED: &str =
    "Antigravity usage command failed or timed out. Check that agy is signed in.";
const NO_LAUNCH: &str = "Antigravity CLI (agy) is not installed on this host";

pub struct AntigravityUsage;

#[async_trait]
impl UsageSource for AntigravityUsage {
    fn meta(&self) -> UsageSourceMeta {
        UsageSourceMeta {
            id: SOURCE_ID.into(),
            label: "Antigravity".into(),
            icon: Some(ICON.into()),
            provider: Some(super::ID.into()),
            providers: vec![super::ID.into()],
            locator_env_keys: vec!["ANTIGRAVITY_HOME".into()],
            refresh: Refresh::Manual,
            cache_ttl_ms: None,
        }
    }

    async fn discover(&self, scope: &UsageScope) -> anyhow::Result<Vec<UsageAccount>> {
        if let paseo_plugin::usage::ScopeKind::Session { provider, .. } = &scope.kind
            && provider != super::ID
        {
            return Ok(Vec::new());
        }
        let Some(launch) = usage_launch(scope) else {
            return Ok(Vec::new());
        };
        Ok(vec![UsageAccount {
            key: hash_account_key(&state_dir(&launch.env).to_string_lossy()),
            label: None,
            harness: None,
            provider: Some(super::ID.into()),
            input: json!({}),
        }])
    }

    async fn fetch(&self, scope: &UsageScope, _input: &Value) -> UsageReport {
        let Some(launch) = usage_launch(scope) else {
            return UsageReport::Error {
                error: NO_LAUNCH.into(),
                retry_at: None,
            };
        };
        match run(&launch).await {
            Some((true, stdout)) => map_success(&stdout),
            Some((false, stdout)) => map_failure(&stdout),
            None => UsageReport::Error {
                error: FETCH_FAILED.into(),
                retry_at: None,
            },
        }
    }
}

/// The `agy` command and environment for this scope: the daemon's resolved launch when it passes
/// one, else `agy` on the scope's `PATH` with the scope's environment minus `PASEO_*`, as the
/// provider would run it.
fn usage_launch(scope: &UsageScope) -> Option<Launch> {
    if let Some(launch) = &scope.launch {
        // The launch ends with the `acp` subcommand; `-p /usage` goes where it was.
        let acp = launch.args.iter().position(|a| a == "acp")?;
        return Some(Launch {
            args: launch.args[..acp].to_vec(),
            ..launch.clone()
        });
    }
    let env: BTreeMap<String, String> = scope
        .env
        .iter()
        .filter(|(k, _)| !k.starts_with("PASEO_"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let command = find_on_path("agy", env.get("PATH")?)?;
    Some(Launch {
        command: command.to_string_lossy().into_owned(),
        args: Vec::new(),
        env,
    })
}

fn find_on_path(name: &str, path: &str) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// agy's state directory, which holds its sign-in: one account per directory.
fn state_dir(env: &BTreeMap<String, String>) -> PathBuf {
    match env.get("ANTIGRAVITY_HOME") {
        Some(home) => PathBuf::from(home),
        None => PathBuf::from(env.get("HOME").map_or("", String::as_str))
            .join(".gemini")
            .join("antigravity-cli"),
    }
}

/// `(exited zero, stdout)`, or `None` when agy could not start or timed out.
async fn run(launch: &Launch) -> Option<(bool, String)> {
    let mut child = tokio::process::Command::new(&launch.command)
        .args(&launch.args)
        .args(["-p", "/usage", "--output-format", "json"])
        .env_clear()
        .envs(&launch.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let run = async {
        let mut out = Vec::new();
        (&mut stdout).take(MAX_OUTPUT).read_to_end(&mut out).await?;
        let status = child.wait().await?;
        std::io::Result::Ok((status.success(), String::from_utf8_lossy(&out).into_owned()))
    };
    tokio::time::timeout(TIMEOUT, run).await.ok()?.ok()
}

#[derive(Deserialize)]
struct Response {
    status: String,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    response: Option<String>,
    #[serde(default)]
    command: Option<Command>,
}

#[derive(Deserialize)]
struct Command {
    name: String,
    data: Data,
}

#[derive(Deserialize)]
struct Data {
    groups: Vec<Group>,
}

#[derive(Deserialize)]
struct Group {
    name: String,
    buckets: Vec<Bucket>,
}

#[derive(Deserialize)]
struct Bucket {
    id: String,
    name: String,
    #[serde(default)]
    window: Option<String>,
    #[serde(default)]
    remaining_fraction: Option<f64>,
    #[serde(default)]
    reset_time: Option<String>,
    #[serde(default)]
    disabled: bool,
}

/// What agy printed when it exited zero.
pub(super) fn map_success(stdout: &str) -> UsageReport {
    let data: Response = match serde_json::from_str(stdout) {
        Ok(d) => d,
        Err(e) => {
            return UsageReport::Error {
                error: format!("agy usage output is not valid: {e}"),
                retry_at: None,
            };
        }
    };
    if data.status != "SUCCESS" {
        return usage_error(&data);
    }
    match data.command {
        Some(command) if command.name == "usage" => map_groups(command.data.groups),
        _ => UsageReport::Error {
            error: "agy did not return usage data".into(),
            retry_at: None,
        },
    }
}

/// agy can print a structured error before exiting non-zero.
pub(super) fn map_failure(stdout: &str) -> UsageReport {
    match serde_json::from_str::<Response>(stdout) {
        Ok(data) if data.status != "SUCCESS" => usage_error(&data),
        _ => UsageReport::Error {
            error: FETCH_FAILED.into(),
            retry_at: None,
        },
    }
}

fn usage_error(data: &Response) -> UsageReport {
    let message = [&data.error, &data.response]
        .into_iter()
        .flatten()
        .find(|m| !m.is_empty())
        .cloned()
        .unwrap_or_else(|| format!("agy usage returned {}", data.status));
    if is_api_key_sign_in(&message) {
        return UsageReport::Unavailable {
            problem: UsageProblem::NoQuota {
                detail: "Antigravity reports quota only for Google sign-in. API key billing has no subscription quota.".into(),
            },
        };
    }
    UsageReport::Error {
        error: message,
        retry_at: None,
    }
}

/// agy has no subscription quota to report when it signs in with an API key.
fn is_api_key_sign_in(message: &str) -> bool {
    let lower = message.to_lowercase();
    message.contains("GEMINI_API_KEY")
        || ["api key", "api_key", "api-key", "apikey"]
            .iter()
            .any(|p| lower.contains(p))
}

fn map_groups(groups: Vec<Group>) -> UsageReport {
    let include_group = groups.len() > 1;
    let windows: Vec<UsageWindow> = groups
        .iter()
        .flat_map(|group| {
            let group_label = group_label(&group.name);
            group
                .buckets
                .iter()
                .filter(|b| !b.id.is_empty() && (b.disabled || b.remaining_fraction.is_some()))
                .map(move |b| bucket_window(b, &group_label, include_group))
                .collect::<Vec<_>>()
        })
        .collect();
    if windows.is_empty() {
        return UsageReport::Unavailable {
            problem: UsageProblem::NoQuota {
                detail: "No usage quota reported by agy".into(),
            },
        };
    }
    UsageReport::Available(AvailableReport {
        windows,
        ..AvailableReport::default()
    })
}

fn bucket_window(b: &Bucket, group_label: &str, include_group: bool) -> UsageWindow {
    let used = if b.disabled {
        None
    } else {
        b.remaining_fraction
            .map(|f| (1.0 - f.clamp(0.0, 1.0)) * 100.0)
    };
    let label = [
        group_label,
        &window_label(&b.name, b.window.as_deref()),
        if b.disabled { "Disabled" } else { "" },
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(" · ");
    let resets_at = if b.disabled {
        None
    } else {
        b.reset_time.clone().filter(|t| !is_epoch(t))
    };
    UsageWindow {
        short_label: b.window.as_deref().map(|w| {
            let period = short_window(w);
            if include_group && !group_label.is_empty() {
                format!("{group_label} {period}")
            } else {
                period
            }
        }),
        summary: !b.disabled && b.window.as_deref() == Some("weekly"),
        duration_seconds: match b
            .window
            .as_deref()
            .map(|w| w.trim().to_lowercase())
            .as_deref()
        {
            Some("5h") => Some(5 * 3600),
            Some("weekly") => Some(7 * 86_400),
            _ => None,
        },
        tone: Some(tone_from_used_pct(used)),
        ..window_from_used_pct(&b.id, &label, used, resets_at)
    }
}

/// "Gemini Models" → "Gemini"; "Claude and GPT models" → "Claude and GPT".
fn group_label(name: &str) -> String {
    let trimmed = name.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower == "models" {
        return String::new();
    }
    match lower.strip_suffix("models") {
        Some(rest) if rest.ends_with(char::is_whitespace) => trimmed[..rest.len()].trim().into(),
        _ => trimmed.into(),
    }
}

/// "Weekly Limit Remaining" → "Weekly"; a `5h` window reads "5h".
fn window_label(name: &str, window: Option<&str>) -> String {
    if window.is_some_and(|w| w.trim().eq_ignore_ascii_case("5h")) {
        return "5h".into();
    }
    let trimmed = name.trim();
    let lower = trimmed.to_ascii_lowercase();
    let Some(rest) = lower.strip_suffix("remaining") else {
        return trimmed.into();
    };
    if !rest.ends_with(char::is_whitespace) {
        return trimmed.into();
    }
    let rest = rest.trim_end();
    let rest = match rest.strip_suffix("limit") {
        Some(r) if r.ends_with(char::is_whitespace) => r.trim_end(),
        _ => rest,
    };
    trimmed[..rest.len()].into()
}

fn short_window(window: &str) -> String {
    let trimmed = window.trim();
    match trimmed.to_lowercase().as_str() {
        "weekly" => "wk".into(),
        "monthly" => "mo".into(),
        _ => trimmed.into(),
    }
}

/// agy reports the Unix epoch as the reset time of a window nobody has used yet.
fn is_epoch(time: &str) -> bool {
    let t = time.trim();
    if t.is_empty() {
        return true;
    }
    let Some(year) = t.get(..4).and_then(|y| y.parse::<i32>().ok()) else {
        return false;
    };
    if year < 1970 {
        return true;
    }
    t.strip_prefix("1970-01-01T00:00:00").is_some_and(|rest| {
        let rest = rest.trim_start_matches('.').trim_start_matches('0');
        matches!(rest, "" | "Z" | "+00:00")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_plugin::usage::Tone;

    /// agy 1.6.1's `/usage` output, trimmed of descriptions.
    const AGY_1_6_1: &str = r#"{"conversation_id":"","status":"SUCCESS","response":"","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.75,"reset_time":"2026-12-27T19:17:13Z"},{"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.05,"reset_time":"2026-12-21T00:17:13Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"},{"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","disabled":true}]}]}}}"#;

    #[test]
    fn maps_each_bucket_to_a_window() {
        let UsageReport::Available(report) = map_success(AGY_1_6_1) else {
            panic!("not available");
        };
        let w = &report.windows;
        assert_eq!(w.len(), 4);
        assert_eq!(w[0].id, "gemini-weekly");
        assert_eq!(w[0].label, "Gemini · Weekly");
        assert_eq!(w[0].short_label.as_deref(), Some("Gemini wk"));
        assert!(w[0].summary);
        assert_eq!(w[0].used_pct, Some(25.0));
        assert_eq!(w[0].remaining_pct, Some(75.0));
        assert_eq!(w[0].duration_seconds, Some(7 * 86_400));
        assert_eq!(w[0].resets_at.as_deref(), Some("2026-12-27T19:17:13Z"));
        assert_eq!(w[0].tone, Some(Tone::Ok));
        assert_eq!(w[1].label, "Gemini · 5h");
        assert_eq!(w[1].short_label.as_deref(), Some("Gemini 5h"));
        assert!(!w[1].summary);
        assert_eq!(w[1].duration_seconds, Some(5 * 3600));
        assert_eq!(w[1].tone, Some(Tone::Danger));
        assert_eq!(w[2].label, "Claude and GPT · Weekly");
        assert_eq!(w[2].resets_at, None, "the epoch means not started");
        assert_eq!(w[3].label, "Claude and GPT · 5h · Disabled");
        assert_eq!(w[3].used_pct, None);
        assert_eq!(w[3].tone, Some(Tone::Default));
    }

    #[test]
    fn a_single_group_leaves_its_name_out_of_short_labels() {
        let out = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"w","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.5},{"id":"x","name":"Other","remaining_fraction":null}]}]}}}"#;
        let UsageReport::Available(report) = map_success(out) else {
            panic!("not available");
        };
        assert_eq!(
            report.windows.len(),
            1,
            "a bucket with no fraction is skipped"
        );
        assert_eq!(report.windows[0].short_label.as_deref(), Some("wk"));
    }

    #[test]
    fn errors_and_api_key_sign_in() {
        let api_key = r#"{"status":"ERROR","error":"Set GEMINI_API_KEY to continue"}"#;
        assert!(matches!(
            map_failure(api_key),
            UsageReport::Unavailable {
                problem: UsageProblem::NoQuota { .. }
            }
        ));
        assert_eq!(
            map_failure(r#"{"status":"ERROR","error":"","response":"not signed in"}"#),
            UsageReport::Error {
                error: "not signed in".into(),
                retry_at: None,
            }
        );
        assert_eq!(
            map_success(r#"{"status":"FAILED"}"#),
            UsageReport::Error {
                error: "agy usage returned FAILED".into(),
                retry_at: None,
            }
        );
        for garbage in ["", "not json", r#"{"status":"SUCCESS"}"#] {
            assert_eq!(
                map_failure(garbage),
                UsageReport::Error {
                    error: FETCH_FAILED.into(),
                    retry_at: None,
                }
            );
        }
        assert!(matches!(
            map_success(r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[]}}}"#),
            UsageReport::Unavailable {
                problem: UsageProblem::NoQuota { .. }
            }
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discovers_agy_on_path_and_fetches_its_usage() -> anyhow::Result<()> {
        use paseo_plugin::usage::ScopeKind;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let agy = dir.path().join("agy");
        std::fs::write(
            &agy,
            format!(
                "#!/bin/sh\n[ \"$*\" = \"-p /usage --output-format json\" ] || exit 3\n/bin/cat <<'JSON'\n{AGY_1_6_1}\nJSON\n"
            ),
        )?;
        std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o755))?;
        let env: BTreeMap<String, String> = [
            (
                "PATH".to_string(),
                dir.path().to_string_lossy().into_owned(),
            ),
            ("HOME".to_string(), "/home/a".to_string()),
        ]
        .into();
        let scope = UsageScope {
            home: "/home/a".into(),
            env,
            launch: None,
            kind: ScopeKind::Global,
        };
        let source = AntigravityUsage;
        let accounts = source.discover(&scope).await?;
        assert_eq!(accounts.len(), 1);
        assert_eq!(
            accounts[0].key,
            hash_account_key("/home/a/.gemini/antigravity-cli")
        );
        let report = source.fetch(&scope, &accounts[0].input).await;
        assert!(matches!(report, UsageReport::Available(_)), "{report:?}");

        let other = UsageScope {
            kind: ScopeKind::Session {
                provider: "codex".into(),
                model: None,
                offline: false,
            },
            ..scope.clone()
        };
        assert!(source.discover(&other).await?.is_empty());
        let no_agy = UsageScope {
            env: [("PATH".to_string(), "/nonexistent".to_string())].into(),
            ..scope
        };
        assert!(source.discover(&no_agy).await?.is_empty());
        Ok(())
    }
}
