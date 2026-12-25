//! Provider plugins: ACP agents with per-provider launch, checks and event mapping. Built-in only
//! in v1: the hooks run on every tool call update, too often for a process hop.
//!
//! Every hook but [`ProviderPlugin::id`], [`ProviderPlugin::name`] and
//! [`ProviderPlugin::launches`] has a default that leaves the daemon's generic ACP handling alone.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::modes::ModePermission;

/// A command line that starts an ACP adapter on stdio.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderLaunch {
    pub command: String,
    pub args: Vec<String>,
    /// Removed from the environment the command inherits, before `env` applies: another
    /// account's credentials. A complete `env` already lacks them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unset_env: Vec<String>,
    /// For [`ProviderPlugin::launches`]: added to the daemon's environment. For
    /// [`ProviderPlugin::status`]: the complete environment the adapter will run with.
    pub env: BTreeMap<String, String>,
}

impl ProviderLaunch {
    pub fn new(command: &str, args: &[&str]) -> Self {
        Self {
            command: command.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            ..Self::default()
        }
    }
}

/// Whether a provider can run, with a short report for the provider list. Multi-line; each line
/// should stay short enough to read without wrapping.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStatus {
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
}

/// A tool call as the timeline holds it: the ACP `tool_call` and its `tool_call_update`s merged.
#[derive(Debug, Clone, Copy)]
pub struct ToolCall<'a> {
    pub id: &'a str,
    /// The adapter's own tool name (the non-standard `name` field some adapters send).
    pub name: Option<&'a str>,
    /// ACP `ToolKind`: `read`, `edit`, `execute`, `other`, ...
    pub kind: &'a str,
    pub title: &'a str,
    /// ACP status: `pending`, `in_progress`, `completed`, `failed`.
    pub status: &'a str,
    /// `rawInput`, `Value::Null` when absent.
    pub input: &'a Value,
    /// `rawOutput`, `Value::Null` when absent.
    pub output: &'a Value,
    /// `locations[].path`.
    pub locations: &'a [String],
    /// Claude's own tool name (`_meta.claudeCode.toolName`), when the adapter sends one.
    pub tool_name: Option<&'a str>,
}

/// What a tool call hook may know about the session.
#[derive(Debug, Clone, Copy, Default)]
pub struct ToolCallContext<'a> {
    /// Names of the MCP servers the session was opened with (`paseo` included when sent).
    pub mcp_servers: &'a [String],
}

/// Replaces parts of the daemon's own reading of a tool call.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolCallPatch {
    /// The name the timeline shows (`tool_name`).
    pub name: Option<String>,
    /// The typed detail, in the timeline's snake_case `ToolCallDetail` shape:
    /// `{type: "shell", command, output?, exit_code?}`, `{type: "read", file_path, offset?,
    /// limit?}`, `{type: "write", file_path, content?}`, `{type: "search", query, tool_name}`,
    /// `{type: "unknown", input, output}`, ...
    pub detail: Option<Value>,
    /// The MCP server and tool the call goes to (`data.mcp`). `None` keeps the daemon's reading:
    /// an explicit `mcp` on the update, else the adapter's name read by [`parse_mcp_tool_name`].
    pub mcp: Option<McpToolIdentity>,
}

/// Which MCP server and tool a call goes to. Providers spell this differently in tool names, so
/// each one reads it at its own edge. `server` is the name the server is configured under.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolIdentity {
    pub server: String,
    pub tool: String,
}

/// Reads the MCP identity out of a tool name that packs server and tool together, as
/// `mcp__server__tool`, `mcp_server_tool` or `server.tool` (TS `parseMcpToolName`).
///
/// Only a configured server matches: the separators also occur inside names, so nothing else says
/// where the server ends. A name that two servers claim stays unread.
pub fn parse_mcp_tool_name(name: &str, servers: &[String]) -> Option<McpToolIdentity> {
    let mut seen = std::collections::HashSet::new();
    let mut matches = servers
        .iter()
        .filter(|s| seen.insert(s.as_str()))
        .filter_map(|server| {
            [
                format!("mcp__{server}__"),
                format!("mcp_{server}_"),
                format!("{server}."),
            ]
            .into_iter()
            .find(|prefix| name.len() > prefix.len() && name.starts_with(prefix.as_str()))
            .map(|prefix| McpToolIdentity {
                server: server.clone(),
                tool: name[prefix.len()..].to_string(),
            })
        });
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

/// A model or mode listed before the adapter has reported its own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderChoice {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// What a new session starts with.
    #[serde(default)]
    pub is_default: bool,
    /// Modes only: the app's icon name (`ShieldOff`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Modes only: the app's color tier (`dangerous`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_tier: Option<String>,
}

/// An unattended mode the daemon adds to the provider's own modes
/// ([`ProviderPlugin::auto_accept_mode`]). The session runs in `native_mode`, and the daemon
/// approves ACP permission requests that offer `allow_once` without asking. Elicitations
/// (questions) are still asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoAcceptMode {
    /// The mode as listed. `is_default`: new sessions start in it.
    pub mode: ProviderChoice,
    /// The adapter's mode the session runs in meanwhile.
    pub native_mode: String,
}

impl ProviderChoice {
    pub fn new(id: &str, name: &str) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            ..Default::default()
        }
    }
}

/// The models and modes [`ProviderPlugin::fallback_catalog`] lists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCatalog {
    pub models: Vec<ProviderChoice>,
    pub modes: Vec<ProviderChoice>,
}

/// What a slash command the adapter advertises is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandKind {
    /// Built into the agent.
    Command,
    /// A skill the user or project installed.
    Skill,
}

/// A rewound prompt, as a provider's native rewind needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindFork {
    /// The session the agent runs on now. It is left as it is.
    pub session_id: String,
    /// The workspace directory the session runs in.
    pub cwd: std::path::PathBuf,
    /// Where the provider keeps its CLI state (the `Transcripts` state dir), when it has one.
    pub state_dir: Option<std::path::PathBuf>,
    /// The launch the agent's adapter runs with, for a provider that talks to its own process.
    pub launch: ProviderLaunch,
    /// The selected model, for providers whose forks reset session configuration.
    pub model: Option<String>,
    /// The rewound prompt's place among the session's prompts, 0-based.
    pub ordinal: usize,
    /// The rewound prompt's text. A provider that can check it does, and refuses on a mismatch.
    pub prompt: String,
}

/// Synchronize a provider's native session with the chat's archive state.
#[async_trait]
pub trait SessionArchive: Send + Sync {
    async fn set_archived(
        &self,
        launch: &ProviderLaunch,
        cwd: &std::path::Path,
        session_id: &str,
        archived: bool,
    ) -> anyhow::Result<()>;
}

/// Native rewind: the provider forks its session just before a prompt and returns the fork's id.
/// The original session is left intact, so an undo can resume it. Providers without this fall
/// back to rewinding through Paseo's transcript seed.
#[async_trait]
pub trait SessionRewind: Send + Sync {
    async fn fork_before_prompt(&self, fork: &RewindFork) -> anyhow::Result<String>;
}

/// The adapter and CLI versions a provider was last verified against. Nothing pins them: the
/// host runs what it has installed, and the app shows the pair beside the installed version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedVersions {
    /// The ACP adapter package and version, e.g. `@agentclientprotocol/codex-acp 2.12.1`.
    pub adapter: String,
    /// The provider CLI's version, e.g. `0.172.0`.
    pub cli: String,
}

/// An ACP provider contributed by a plugin.
#[async_trait]
pub trait ProviderPlugin: Send + Sync {
    /// Provider id, e.g. "antigravity"; also the `[agents.providers.<id>]` key that overrides the
    /// launch.
    fn id(&self) -> &str;

    /// Display name.
    fn name(&self) -> &str;

    /// Commands to try in order; the first found on `PATH` runs. A config entry with the same id
    /// replaces them, and the hooks below still apply.
    fn launches(&self) -> Vec<ProviderLaunch>;

    /// Whether the provider can run. `launch` is the command that would run, its `command`
    /// resolved to a path, or `None` when nothing is installed. Called before every adapter start
    /// and for the provider list, so cache anything slow.
    async fn status(&self, launch: Option<&ProviderLaunch>) -> ProviderStatus {
        ProviderStatus {
            available: launch.is_some(),
            diagnostic: None,
        }
    }

    /// Models and modes the provider list shows until the adapter reports its own (a probe
    /// takes seconds); empty by default.
    fn fallback_catalog(&self) -> ProviderCatalog {
        ProviderCatalog::default()
    }

    /// Files the model list depends on besides `launch`'s own command, such as the CLI a wrapper
    /// adapter runs or a settings file (TS `getCatalogBinaryFingerprint`). A change to one makes
    /// the next catalog read probe again. `launch` is what [`ProviderPlugin::status`] gets; a bare
    /// name is looked up on its `PATH`, and a missing file counts as a state of its own. Runs on
    /// every such read: look at files, start no process.
    fn catalog_files(&self, launch: &ProviderLaunch) -> Vec<PathBuf> {
        let _ = launch;
        Vec::new()
    }

    /// The adapter lists thinking levels for the selected model only, not one list for the
    /// session. The daemon then gives the session's levels to the current model and keeps what it
    /// learned earlier for the others.
    fn thinking_per_model(&self) -> bool {
        false
    }

    /// The adapter also runs models its list leaves out, such as an older or custom one. The
    /// daemon then passes the agent's model on as it is, and an adapter's refusal fails the
    /// session start. By default a model that is not listed fails it.
    fn runs_unlisted_models(&self) -> bool {
        false
    }

    /// The adapter sets a model even when neither it nor the saved catalog has a model list. By
    /// default no model is set then, and the session keeps the adapter's own.
    fn sets_model_without_list(&self) -> bool {
        false
    }

    /// The kind of an advertised slash command; `None` leaves it to the daemon.
    fn command_kind(&self, name: &str) -> Option<CommandKind> {
        let _ = name;
        None
    }

    /// Rewrites how a tool call shows. Runs on every update of the call; `None` keeps the
    /// daemon's reading.
    fn tool_call(&self, call: &ToolCall<'_>, cx: &ToolCallContext<'_>) -> Option<ToolCallPatch> {
        let _ = (call, cx);
        None
    }

    /// The MCP tool behind `name`, the tool name a permission request carries (TS
    /// `AgentPermissionRequest.mcp`). An agent's tool policy matches its MCP approvals against
    /// this only; a plain tool approval never matches a request this names. `None`, the default:
    /// the request is for a tool of that name.
    fn permission_mcp_tool(&self, name: &str, cx: &ToolCallContext<'_>) -> Option<McpToolIdentity> {
        let _ = (name, cx);
        None
    }

    /// For adapters that end a prompt (`end_turn`) while tools still run in the background: an
    /// open call for which this is true keeps the turn running until it ends and the adapter has
    /// replied.
    fn keeps_turn_open(&self, call: &ToolCall<'_>) -> bool {
        let _ = call;
        false
    }

    /// For adapters that take a `session/prompt` sent during a turn into that turn: they answer the
    /// pending prompt with `end_turn` and carry on under the new one (TS `steerPendingPrompt`).
    /// The daemon then steers with prompts, at most two of them unanswered.
    fn steers_with_prompts(&self) -> bool {
        false
    }

    /// For adapters that end a failed prompt with `end_turn` and put the error in the reply (TS
    /// `AcpTransformer.turnEnd`): the error `reply`, the message the turn ended on, reports. The
    /// turn then fails with it. `None`, the default: the turn finished.
    fn turn_error(&self, reply: &str) -> Option<String> {
        let _ = reply;
        None
    }

    /// Whether a tool call belongs in the timeline, asked once per call on its first update. An
    /// excluded call still backs permission requests, but adds no timeline item, does not end the
    /// streaming message and does not keep the turn open. All calls by default.
    fn include_tool_call(&self, call: &ToolCall<'_>) -> bool {
        let _ = call;
        true
    }

    /// For adapters that stream history after their `session/load` response: the session is
    /// ready once this long passes without an update. `None` (the default) takes the response as
    /// the end of the replay.
    fn load_replay_quiet_period(&self) -> Option<Duration> {
        None
    }

    /// Icon for an ACP mode, including modes learned before the plugin was upgraded.
    fn mode_icon(&self, _id: &str) -> Option<&'static str> {
        None
    }

    /// What an ACP mode lets the agent do unasked, for every id the provider has or had. The
    /// daemon picks the mode of unattended work with it, and stops an agent from starting another
    /// one in a more permissive mode ([`crate::modes`]). `None`, the default, leaves a mode
    /// unclassified. The [`ProviderPlugin::auto_accept_mode`] is unattended without it.
    fn mode_permission(&self, id: &str) -> Option<ModePermission> {
        let _ = id;
        None
    }

    /// An unattended mode that approves `allow_once` permission requests (TS `autoAcceptMode`);
    /// none by default.
    fn auto_accept_mode(&self) -> Option<AutoAcceptMode> {
        None
    }

    /// The mode clients preselect for a new agent (TS `resolveDefaultModeId`); none by default.
    /// An agent created without a mode does not start in it: the adapter's own default applies
    /// there. `launch` is what [`ProviderPlugin::status`] gets, and `modes` the ids listed now,
    /// empty before the adapter reported any. An id missing from a non-empty list is not used,
    /// and a default [`ProviderPlugin::auto_accept_mode`] comes first.
    fn default_mode(&self, launch: &ProviderLaunch, modes: &[&str]) -> Option<String> {
        let _ = (launch, modes);
        None
    }

    /// Side conversations (`/btw`) on this provider's sessions; none by default.
    fn side_conversations(&self) -> Option<Arc<dyn crate::SideConversations>> {
        None
    }

    /// Probe ACP session/list on demand. Providers that list local transcripts already
    /// have a session inventory and need no adapter process.
    fn list_sessions_via_acp(&self) -> bool {
        self.transcripts().is_none()
    }

    /// A completed ACP tool may identify or control a child before its log catches up.
    fn session_tool_completed(&self, _session: &str, _call: &ToolCall<'_>) {}

    /// Child history can be local even when the parent is loaded and listed via ACP.
    fn subagent_transcripts(
        &self,
        _args: &[String],
        _live: bool,
    ) -> Option<Arc<dyn crate::Transcripts>> {
        self.transcripts()
    }

    /// The transcripts this provider's CLI writes; none by default.
    fn transcripts(&self) -> Option<Arc<dyn crate::Transcripts>> {
        None
    }

    /// The background tasks of this provider's sessions; none by default.
    fn background_tasks(&self) -> Option<Arc<dyn crate::BackgroundTasks>> {
        None
    }

    /// Providers with a native archive can mirror archive and restore operations.
    fn session_archive(&self) -> Option<Arc<dyn SessionArchive>> {
        None
    }

    /// Native rewind of this provider's sessions; none by default (the transcript seed is used).
    fn session_rewind(&self) -> Option<Arc<dyn SessionRewind>> {
        None
    }

    /// The adapter and CLI versions this provider was verified against; none by default.
    fn verified(&self) -> Option<VerifiedVersions> {
        None
    }
}

impl std::fmt::Debug for dyn ProviderPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ProviderPlugin").field(&self.id()).finish()
    }
}

/// Provider plugins of enabled plugins. `paseo-plugins` stores it in `ctx.services` before
/// `paseo-agents` initializes; agents read it from there.
pub struct ProviderPlugins(pub Vec<Arc<dyn ProviderPlugin>>);

/// The provider plugins enabled now. `paseo-plugins` stores it in `ctx.services` beside
/// [`ProviderPlugins`]; the agent runtime asks it again when the plugin settings change
/// (`provider.plugins.reload`), so a plugin turned on or off applies to the next launch.
#[async_trait]
pub trait ProviderPluginSource: Send + Sync {
    /// Read the plugin settings again. Errors are for the user (a broken config.toml).
    async fn enabled(&self) -> Result<Vec<Arc<dyn ProviderPlugin>>, String>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(n: &[&str]) -> Vec<String> {
        n.iter().map(|s| s.to_string()).collect()
    }

    // TS `mcp-tool-name.test.ts`.
    #[test]
    fn parse_mcp_tool_name_reads_a_configured_server() {
        let servers = names(&["test_mcp", "paseo"]);
        for name in [
            "mcp__test_mcp__echo_ping",
            "mcp_test_mcp_echo_ping",
            "test_mcp.echo_ping",
        ] {
            assert_eq!(
                parse_mcp_tool_name(name, &servers),
                Some(McpToolIdentity {
                    server: "test_mcp".into(),
                    tool: "echo_ping".into()
                }),
                "{name}"
            );
        }
    }

    #[test]
    fn parse_mcp_tool_name_leaves_an_unconfigured_server_unread() {
        let servers = names(&["test_mcp", "paseo"]);
        assert_eq!(parse_mcp_tool_name("mcp__other__echo_ping", &servers), None);
        assert_eq!(parse_mcp_tool_name("read_file", &names(&["read"])), None);
        assert_eq!(parse_mcp_tool_name("test_mcp.", &servers), None);
    }

    #[test]
    fn parse_mcp_tool_name_leaves_a_name_two_servers_claim_unread() {
        assert_eq!(
            parse_mcp_tool_name("mcp_local_tools_echo", &names(&["local", "local_tools"])),
            None
        );
    }
}
