//! Port of `plugins/antigravity-provider`: runs `agy acp`, refuses agy older than 1.5.1, says
//! which sign-in agy uses, maps agy's tool calls and slash commands, and reports agy's quota.

mod subagents;
mod tool_calls;
mod turn_error;
mod usage;

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use paseo_plugin::version::{parse_semver_triplet, version_of};
use paseo_plugin::{
    AutoAcceptMode, CommandKind, ModePermission, PermissionTier, Plugin, PluginInfo,
    ProviderChoice, ProviderLaunch, ProviderPlugin, ProviderStatus, ToolCall, ToolCallContext,
    ToolCallPatch, async_trait,
};
use serde_json::Value;
use tokio::io::AsyncReadExt;

pub const ID: &str = "antigravity";
const MIN_VERSION: [u64; 3] = [1, 5, 1];
const MIN_VERSION_LABEL: &str = "1.5.1";
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
const VERSION_MAX_BYTES: u64 = 8192;
const VERSION_CACHE_LIMIT: usize = 32;
/// TS `loadReplayQuietPeriodMs`.
const LOAD_REPLAY_QUIET: Duration = Duration::from_millis(200);

/// `<uuid>:<call-id>`: a hyphenated hex UUID (any case), a colon, then at least one character.
fn is_relayed_subagent_call(id: &str) -> bool {
    let Some((uuid, call)) = id.split_once(':') else {
        return false;
    };
    let groups: Vec<&str> = uuid.split('-').collect();
    !call.is_empty()
        && groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(g, n)| g.len() == n && g.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// agy 1.5.13 advertises these built-in commands and its invocable skills in one ACP list.
const BUILT_IN_COMMANDS: &[&str] = &[
    "goal", "compact", "schedule", "browser", "plan", "grill-me", "teamwork", "learn", "boost",
];

/// agy 1.5.14 reads its sign-in from a token file when any of these is set, and from the OS
/// keyring otherwise. https://github.com/google-antigravity/antigravity-cli/issues/1336
const SSH_SESSION_VARIABLES: &[&str] = &["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"];

struct P;

impl Plugin for P {
    fn info(&self) -> PluginInfo {
        PluginInfo {
            id: ID.into(),
            name: "Antigravity".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }

    fn providers(&self) -> Vec<Arc<dyn ProviderPlugin>> {
        vec![provider()]
    }

    fn usage_sources(&self) -> Vec<Arc<dyn paseo_plugin::UsageSource>> {
        vec![Arc::new(usage::AntigravityUsage)]
    }
}

pub fn plugin() -> Arc<dyn Plugin> {
    Arc::new(P)
}

/// The Antigravity provider on its own, for tests that boot `paseo-agents` without the registry.
pub fn provider() -> Arc<dyn ProviderPlugin> {
    Arc::new(Antigravity::default())
}

#[derive(Default)]
struct Antigravity {
    children: Arc<subagents::Cache>,
    /// `agy --version` output by binary (and wrapper script) stat signature. Held while `agy
    /// --version` runs, so concurrent checks of one binary run it once.
    versions: tokio::sync::Mutex<HashMap<String, Option<String>>>,
}

#[async_trait]
impl ProviderPlugin for Antigravity {
    fn id(&self) -> &str {
        ID
    }

    fn name(&self) -> &str {
        "Antigravity"
    }

    fn launches(&self) -> Vec<ProviderLaunch> {
        vec![ProviderLaunch::new("agy", &["acp"])]
    }

    async fn status(&self, launch: Option<&ProviderLaunch>) -> ProviderStatus {
        let Some(launch) = launch else {
            return ProviderStatus {
                available: false,
                diagnostic: Some(format!("Install Antigravity {MIN_VERSION_LABEL} or later.")),
            };
        };
        // A sign-in problem can stop ACP from starting, so the report says which sign-in either way.
        let sign_in = describe_sign_in(launch);
        let unavailable = |msg: String| ProviderStatus {
            available: false,
            diagnostic: Some(format!("{msg}\n{sign_in}")),
        };
        let Ok(Some(version)) = self.version(launch).await else {
            return unavailable(format!(
                "Antigravity CLI did not report its version. Install Antigravity {MIN_VERSION_LABEL} or later."
            ));
        };
        if let Some(v) = parse_semver_triplet(&version)
            && v < MIN_VERSION
        {
            return unavailable(format!(
                "Antigravity CLI {version} is older than {MIN_VERSION_LABEL}. Update Antigravity CLI to {MIN_VERSION_LABEL} or later (earlier versions restrict model access for ACP clients)."
            ));
        }
        ProviderStatus {
            available: true,
            diagnostic: Some(sign_in),
        }
    }

    // agy 1.5.14 lists thinking options for the selected model only, and none for Orchestrator.
    fn thinking_per_model(&self) -> bool {
        true
    }

    fn command_kind(&self, name: &str) -> Option<CommandKind> {
        Some(if BUILT_IN_COMMANDS.contains(&name) {
            CommandKind::Command
        } else {
            CommandKind::Skill
        })
    }

    fn tool_call(&self, call: &ToolCall<'_>, cx: &ToolCallContext<'_>) -> Option<ToolCallPatch> {
        tool_calls::map(call, cx)
    }

    /// agy 1.5.21 relays a subagent's or workflow worker's approval-gated tool calls onto the
    /// parent session as `<child-session-uuid>:<call-id>` and leaves them out of `session/load`.
    /// The parent's own calls are `call_<id>`. https://github.com/getpaseo/paseo/issues/11541
    fn include_tool_call(&self, call: &ToolCall<'_>) -> bool {
        !is_relayed_subagent_call(call.id)
    }

    /// agy streams the loaded session's history after its `session/load` response.
    fn load_replay_quiet_period(&self) -> Option<Duration> {
        Some(LOAD_REPLAY_QUIET)
    }

    fn subagent_transcripts(
        &self,
        args: &[String],
        live: bool,
    ) -> Option<Arc<dyn paseo_plugin::Transcripts>> {
        Some(Arc::new(subagents::Reader {
            args: args.to_vec(),
            live,
            cache: self.children.clone(),
        }))
    }

    fn session_tool_completed(&self, session: &str, call: &ToolCall<'_>) {
        self.children.completed(session, call);
    }

    fn mode_icon(&self, id: &str) -> Option<&'static str> {
        match id {
            "default" => Some("Shield"),
            "plan" => Some("ShieldEllipsis"),
            "accept-edits" => Some("ShieldPlus"),
            "auto" => Some("ShieldAlert"),
            _ => None,
        }
    }

    /// As TS's Antigravity plugin ranks them. `plan` can still edit and run commands once
    /// approved, so it ranks with `default`.
    fn mode_permission(&self, id: &str) -> Option<ModePermission> {
        match id {
            "default" | "plan" => Some(ModePermission::SAFE),
            "accept-edits" => Some(ModePermission::MODERATE),
            "auto" => Some(ModePermission::attended(PermissionTier::Dangerous)),
            _ => None,
        }
    }

    /// Full access, the default: agy runs in its `default` mode and the daemon approves its
    /// `allow_once` requests (TS `autoAcceptMode`). Its questions are still asked.
    fn auto_accept_mode(&self) -> Option<AutoAcceptMode> {
        Some(AutoAcceptMode {
            mode: ProviderChoice {
                description: Some("Approve tool requests without asking.".into()),
                is_default: true,
                icon: Some("ShieldOff".into()),
                color_tier: Some("dangerous".into()),
                ..ProviderChoice::new("full-access", "Full access")
            },
            native_mode: "default".into(),
        })
    }

    // COMPAT(antigravityAcpV1DeferredTurn): remove once Antigravity CLI supports ACP v2 state_update.
    fn keeps_turn_open(&self, call: &ToolCall<'_>) -> bool {
        let Value::Object(input) = call.input else {
            return true;
        };
        if input.get("IsDaemon") == Some(&Value::Bool(true)) {
            return false;
        }
        // agy leaves recurring schedules in progress after registering them.
        let recurring_schedule = call.name == Some("schedule")
            && input
                .get("CronExpression")
                .and_then(Value::as_str)
                .is_some_and(|c| !c.trim().is_empty());
        !recurring_schedule
    }

    /// agy answers the pending prompt with `end_turn` and carries on under the new one.
    fn steers_with_prompts(&self) -> bool {
        true
    }

    fn turn_error(&self, reply: &str) -> Option<String> {
        turn_error::parse_turn_error(reply)
    }
}

impl Antigravity {
    /// The release `agy --version` reports, or its first line when it names no release. `Err` when
    /// it could not run, timed out or failed; errors are not cached.
    async fn version(&self, launch: &ProviderLaunch) -> anyhow::Result<Option<String>> {
        // The launch ends with the `acp` subcommand and its flags; the version comes from the CLI.
        let prefix = match launch.args.iter().position(|a| a == "acp") {
            Some(i) => &launch.args[..i],
            None => &launch.args[..],
        };
        let key = cache_key(launch, prefix);
        let mut cache = self.versions.lock().await;
        if let Some(key) = &key
            && let Some(v) = cache.get(key)
        {
            return Ok(v.clone());
        }
        let version = run_version(launch, prefix).await?;
        if let Some(key) = key {
            if cache.len() >= VERSION_CACHE_LIMIT {
                cache.clear();
            }
            cache.insert(key, version.clone());
        }
        Ok(version)
    }
}

async fn run_version(launch: &ProviderLaunch, prefix: &[String]) -> anyhow::Result<Option<String>> {
    let mut child = tokio::process::Command::new(&launch.command)
        .args(prefix)
        .arg("--version")
        .env_clear()
        .envs(&launch.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("no stdout"))?;
    let run = async {
        let mut out = Vec::new();
        (&mut stdout)
            .take(VERSION_MAX_BYTES)
            .read_to_end(&mut out)
            .await?;
        let status = child.wait().await?;
        anyhow::ensure!(status.success(), "agy --version exited with {status}");
        anyhow::Ok(String::from_utf8_lossy(&out).into_owned())
    };
    let out = tokio::time::timeout(VERSION_TIMEOUT, run)
        .await
        .map_err(|_| anyhow::anyhow!("agy --version timed out"))??;
    Ok(version_of(&out))
}

fn stat_signature(path: &str) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(format!("{mtime}:{}", meta.len()))
}

/// `None` when the binary cannot be stat'ed: the version is then read every time.
fn cache_key(launch: &ProviderLaunch, prefix: &[String]) -> Option<String> {
    let binary = stat_signature(&launch.command)?;
    // Wrappers or test harnesses may invoke `[node, script.cjs, "acp"]`; include the script stat
    // when the first prefix arg points to an existing file so edits invalidate the cache.
    let script = prefix.first().and_then(|p| stat_signature(p));
    Some(serde_json::json!([launch.command, binary, prefix, script]).to_string())
}

/// Report rows that say whether agy runs in an SSH session, because that decides which sign-in it
/// uses. The report does not wrap, so each row stays short.
fn describe_sign_in(launch: &ProviderLaunch) -> String {
    let variable = SSH_SESSION_VARIABLES
        .iter()
        .find(|v| launch.env.get(**v).is_some_and(|x| !x.is_empty()));
    match variable {
        Some(v) => format!("SSH session: yes ({v})\nSign-in: can differ from agy outside SSH"),
        None => "SSH session: no\nSign-in: can differ from agy over SSH".into(),
    }
}

#[cfg(test)]
mod tests;
