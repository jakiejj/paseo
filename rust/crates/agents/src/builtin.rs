//! The provider plugins compiled into this crate: Claude Code and Codex. They are registered
//! here, in one place, and the daemon treats them like any plugin provider; everything that
//! differs between them lives in their [`ProviderPlugin`] impls.
//!
//! Each impl's [`ProviderPlugin::verified`] records the adapter and CLI pair it was verified
//! against. The CLI is installed separately. Record verification only for the selected transport.

use std::sync::Arc;

use crate::acp::NativeSpawn;

use paseo_plugin::{
    BackgroundTasks, McpToolIdentity, ProviderCatalog, ProviderChoice, ProviderLaunch,
    ProviderPlugin, SessionArchive, SessionRewind, SideConversations, ToolCall, ToolCallContext, ToolCallPatch,
    Transcripts, VerifiedVersions,
};

fn verified(adapter: &str, cli: &str) -> Option<VerifiedVersions> {
    Some(VerifiedVersions {
        adapter: adapter.into(),
        cli: cli.into(),
    })
}

/// A built-in provider: its plugin, and the native adapter it may run with
/// instead of ACP (`[agents.providers.<id>] adapter = "native"`).
pub(crate) struct Builtin {
    pub plugin: Arc<dyn ProviderPlugin>,
    pub native: Option<Native>,
}

/// A native adapter, compiled in (a plugin cannot contribute one).
#[derive(Debug, Clone)]
pub(crate) struct Native {
    pub spawn: NativeSpawn,
    /// What it drives when the config names no command.
    pub launch: ProviderLaunch,
}

/// The built-in providers, before the plugins' and the config's.
pub(crate) fn providers(codex_native: bool) -> Vec<Builtin> {
    vec![
        Builtin {
            plugin: Arc::new(Claude),
            // The `claude` CLI's stream-json protocol, driven by
            // [`crate::claude_native`] as the SDK worker would.
            native: Some(Native {
                spawn: crate::claude_native::spawn,
                launch: ProviderLaunch::new("claude", &[]),
            }),
        },
        Builtin {
            plugin: Arc::new(Codex {
                native: codex_native,
            }),
            // `codex app-server`, driven by [`crate::codex`]; adds
            // background-task listing and `agent.task.stop`.
            native: Some(Native {
                spawn: crate::codex::spawn,
                launch: ProviderLaunch::new("codex", &["app-server"]),
            }),
        },
    ]
}

pub(crate) struct Claude;

impl ProviderPlugin for Claude {
    fn id(&self) -> &str {
        "claude"
    }

    fn name(&self) -> &str {
        "Claude Code"
    }

    fn launches(&self) -> Vec<ProviderLaunch> {
        vec![ProviderLaunch::new("claude-agent-acp", &[])]
    }

    /// What claude-agent-acp reports, minus the account-dependent models. Its
    /// model ids are aliases, so this does not go stale with each release.
    fn fallback_catalog(&self) -> ProviderCatalog {
        let c = |id: &str, name: &str, description: &str| ProviderChoice {
            description: Some(description.into()),
            ..ProviderChoice::new(id, name)
        };
        ProviderCatalog {
            models: vec![
                ProviderChoice {
                    is_default: true,
                    ..ProviderChoice::new("default", "Default (recommended)")
                },
                ProviderChoice::new("opus", "Opus"),
                ProviderChoice::new("sonnet", "Sonnet"),
                ProviderChoice::new("haiku", "Haiku"),
            ],
            modes: vec![
                c("default", "Manual", "Always ask before making changes"),
                c(
                    "acceptEdits",
                    "Accept edits",
                    "Automatically accept all file edits",
                ),
                c("plan", "Plan", "Create a plan before making changes"),
                c("auto", "Auto", "Claude handles permission decisions"),
                c(
                    "bypassPermissions",
                    "Bypass permissions",
                    "Accepts all permissions",
                ),
            ],
        }
    }

    fn side_conversations(&self) -> Option<Arc<dyn SideConversations>> {
        Some(Arc::new(crate::btw::claude::Claude))
    }

    fn transcripts(&self) -> Option<Arc<dyn Transcripts>> {
        Some(Arc::new(crate::sessions::Claude))
    }

    fn background_tasks(&self) -> Option<Arc<dyn BackgroundTasks>> {
        Some(Arc::new(crate::background::claude::Claude))
    }

    fn verified(&self) -> Option<VerifiedVersions> {
        verified("@agentclientprotocol/claude-agent-acp 0.113.0", "2.1.332")
    }

    fn session_rewind(&self) -> Option<Arc<dyn SessionRewind>> {
        Some(Arc::new(crate::rewind::ClaudeRewind))
    }

    /// Names the MCP server and tool of Claude's `mcp__<server>__<tool>` calls.
    fn tool_call(&self, call: &ToolCall<'_>, cx: &ToolCallContext<'_>) -> Option<ToolCallPatch> {
        let mcp = read_claude_mcp_tool(call.tool_name?, cx.mcp_servers)?;
        Some(ToolCallPatch {
            mcp: Some(mcp),
            ..ToolCallPatch::default()
        })
    }
}

/// Reads Claude's `mcp__<server>__<tool>` wire name (TS `readClaudeMcpTool`).
fn read_claude_mcp_tool(tool_name: &str, servers: &[String]) -> Option<McpToolIdentity> {
    let qualified = tool_name.strip_prefix("mcp__")?;
    // Claude writes characters outside this set as "_". The longest match wins, so a server whose
    // name contains the separator is not cut short.
    let configured = servers
        .iter()
        .map(|server| {
            let safe: String = server
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            (server, format!("{safe}__"))
        })
        .filter(|(_, prefix)| qualified.starts_with(prefix.as_str()))
        .max_by_key(|(_, prefix)| prefix.len());
    if let Some((server, prefix)) = configured {
        let tool = &qualified[prefix.len()..];
        return (!tool.is_empty()).then(|| McpToolIdentity {
            server: server.clone(),
            tool: tool.into(),
        });
    }
    // Claude also loads servers of its own that the session config does not list.
    let (server, tool) = qualified.split_once("__")?;
    (!server.is_empty() && !tool.is_empty()).then(|| McpToolIdentity {
        server: server.into(),
        tool: tool.into(),
    })
}

pub(crate) struct Codex {
    native: bool,
}

impl ProviderPlugin for Codex {
    fn id(&self) -> &str {
        "codex"
    }

    fn name(&self) -> &str {
        "Codex"
    }

    fn launches(&self) -> Vec<ProviderLaunch> {
        let mut launches = vec![ProviderLaunch::new("codex-acp", &[])];
        // The ACP package otherwise uses its bundled Codex, so updating the
        // installed CLI would leave both the model list and new turns behind.
        if std::env::var_os("CODEX_PATH").is_none()
            && let Some(codex) = crate::acp::which("codex")
        {
            for launch in &mut launches {
                launch
                    .env
                    .insert("CODEX_PATH".into(), codex.to_string_lossy().into_owned());
            }
        }
        launches
    }

    fn side_conversations(&self) -> Option<Arc<dyn SideConversations>> {
        Some(Arc::new(crate::btw::codex::Codex))
    }

    fn transcripts(&self) -> Option<Arc<dyn Transcripts>> {
        Some(Arc::new(crate::sessions::Codex))
    }

    fn background_tasks(&self) -> Option<Arc<dyn BackgroundTasks>> {
        Some(Arc::new(crate::background::codex::Codex))
    }

    fn verified(&self) -> Option<VerifiedVersions> {
        if self.native {
            verified("codex app-server", "0.177.4")
        } else {
            verified("@agentclientprotocol/codex-acp 2.12.1", "0.172.0")
        }
    }

    fn session_archive(&self) -> Option<Arc<dyn SessionArchive>> {
        Some(Arc::new(crate::codex::Archive))
    }

    fn session_rewind(&self) -> Option<Arc<dyn SessionRewind>> {
        Some(Arc::new(crate::rewind::CodexRewind))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn claude_mcp(tool_name: &str, servers: &[&str]) -> Option<McpToolIdentity> {
        let servers: Vec<String> = servers.iter().map(|s| s.to_string()).collect();
        let call = ToolCall {
            id: "t",
            name: None,
            kind: "other",
            title: tool_name,
            status: "pending",
            input: &Value::Null,
            output: &Value::Null,
            locations: &[],
            tool_name: Some(tool_name),
        };
        Claude
            .tool_call(
                &call,
                &ToolCallContext {
                    mcp_servers: &servers,
                },
            )
            .and_then(|p| p.mcp)
    }

    fn id(server: &str, tool: &str) -> Option<McpToolIdentity> {
        Some(McpToolIdentity {
            server: server.into(),
            tool: tool.into(),
        })
    }

    // TS `tool-call-mapper.test.ts` (Claude): `mcp__<server>__<tool>`.
    #[test]
    fn claude_names_the_mcp_server_and_tool() {
        assert_eq!(
            claude_mcp("mcp__test_mcp__echo_ping", &["test_mcp"]),
            id("test_mcp", "echo_ping")
        );
        // The longest configured server wins over one its name contains.
        assert_eq!(
            claude_mcp("mcp__my__server__run", &["my", "my__server"]),
            id("my__server", "run")
        );
        // Claude writes other characters as `_`; the configured name is reported.
        assert_eq!(
            claude_mcp("mcp__my_server__run", &["my.server"]),
            id("my.server", "run")
        );
        // A server Claude loaded on its own: split at the first separator.
        assert_eq!(
            claude_mcp("mcp__github__search_code", &[]),
            id("github", "search_code")
        );
        assert_eq!(claude_mcp("Read", &["test_mcp"]), None);
        assert_eq!(claude_mcp("mcp__test_mcp__", &["test_mcp"]), None);
    }
}
