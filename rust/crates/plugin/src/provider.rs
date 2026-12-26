use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::modes::ModePermission;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderLaunch {
    pub command: String,
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unset_env: Vec<String>,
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStatus {
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct ToolCall<'a> {
    pub id: &'a str,
    pub name: Option<&'a str>,
    pub kind: &'a str,
    pub title: &'a str,
    pub status: &'a str,
    pub input: &'a Value,
    pub output: &'a Value,
    pub locations: &'a [String],
    pub tool_name: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ToolCallContext<'a> {
    pub mcp_servers: &'a [String],
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolCallPatch {
    pub name: Option<String>,
    pub detail: Option<Value>,
    pub mcp: Option<McpToolIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolIdentity {
    pub server: String,
    pub tool: String,
}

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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderChoice {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub is_default: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_tier: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoAcceptMode {
    pub mode: ProviderChoice,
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCatalog {
    pub models: Vec<ProviderChoice>,
    pub modes: Vec<ProviderChoice>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandKind {
    Command,
    Skill,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindFork {
    pub session_id: String,
    pub cwd: std::path::PathBuf,
    pub state_dir: Option<std::path::PathBuf>,
    pub launch: ProviderLaunch,
    pub model: Option<String>,
    pub ordinal: usize,
    pub prompt: String,
}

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

#[async_trait]
pub trait SessionRewind: Send + Sync {
    async fn fork_before_prompt(&self, fork: &RewindFork) -> anyhow::Result<String>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedVersions {
    pub adapter: String,
    pub cli: String,
}

#[async_trait]
pub trait ProviderPlugin: Send + Sync {
    fn id(&self) -> &str;

    fn name(&self) -> &str;

    fn launches(&self) -> Vec<ProviderLaunch>;

    async fn status(&self, launch: Option<&ProviderLaunch>) -> ProviderStatus {
        ProviderStatus {
            available: launch.is_some(),
            diagnostic: None,
        }
    }

    fn fallback_catalog(&self) -> ProviderCatalog {
        ProviderCatalog::default()
    }

    fn catalog_files(&self, launch: &ProviderLaunch) -> Vec<PathBuf> {
        let _ = launch;
        Vec::new()
    }

    fn thinking_per_model(&self) -> bool {
        false
    }

    fn runs_unlisted_models(&self) -> bool {
        false
    }

    fn sets_model_without_list(&self) -> bool {
        false
    }

    fn command_kind(&self, name: &str) -> Option<CommandKind> {
        let _ = name;
        None
    }

    fn tool_call(&self, call: &ToolCall<'_>, cx: &ToolCallContext<'_>) -> Option<ToolCallPatch> {
        let _ = (call, cx);
        None
    }

    fn permission_mcp_tool(&self, name: &str, cx: &ToolCallContext<'_>) -> Option<McpToolIdentity> {
        let _ = (name, cx);
        None
    }

    fn keeps_turn_open(&self, call: &ToolCall<'_>) -> bool {
        let _ = call;
        false
    }

    fn steers_with_prompts(&self) -> bool {
        false
    }

    fn turn_error(&self, reply: &str) -> Option<String> {
        let _ = reply;
        None
    }

    fn include_tool_call(&self, call: &ToolCall<'_>) -> bool {
        let _ = call;
        true
    }

    fn load_replay_quiet_period(&self) -> Option<Duration> {
        None
    }

    fn mode_icon(&self, _id: &str) -> Option<&'static str> {
        None
    }

    fn mode_permission(&self, id: &str) -> Option<ModePermission> {
        let _ = id;
        None
    }

    fn auto_accept_mode(&self) -> Option<AutoAcceptMode> {
        None
    }

    fn default_mode(&self, launch: &ProviderLaunch, modes: &[&str]) -> Option<String> {
        let _ = (launch, modes);
        None
    }

    fn side_conversations(&self) -> Option<Arc<dyn crate::SideConversations>> {
        None
    }

    fn list_sessions_via_acp(&self) -> bool {
        self.transcripts().is_none()
    }

    fn session_tool_completed(&self, _session: &str, _call: &ToolCall<'_>) {}

    fn subagent_transcripts(
        &self,
        _args: &[String],
        _live: bool,
    ) -> Option<Arc<dyn crate::Transcripts>> {
        self.transcripts()
    }

    fn transcripts(&self) -> Option<Arc<dyn crate::Transcripts>> {
        None
    }

    fn background_tasks(&self) -> Option<Arc<dyn crate::BackgroundTasks>> {
        None
    }

    fn session_archive(&self) -> Option<Arc<dyn SessionArchive>> {
        None
    }

    fn session_rewind(&self) -> Option<Arc<dyn SessionRewind>> {
        None
    }

    fn verified(&self) -> Option<VerifiedVersions> {
        None
    }
}

impl std::fmt::Debug for dyn ProviderPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ProviderPlugin").field(&self.id()).finish()
    }
}

pub struct ProviderPlugins(pub Vec<Arc<dyn ProviderPlugin>>);

#[async_trait]
pub trait ProviderPluginSource: Send + Sync {
    async fn enabled(&self) -> Result<Vec<Arc<dyn ProviderPlugin>>, String>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(n: &[&str]) -> Vec<String> {
        n.iter().map(|s| s.to_string()).collect()
    }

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
