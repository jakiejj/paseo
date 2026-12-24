//! The provider plugins compiled into this crate: Claude Code and Codex. They are registered
//! here, in one place, and the daemon treats them like any plugin provider; everything that
//! differs between them lives in their [`ProviderPlugin`] impls.
//!
//! Each impl's [`ProviderPlugin::verified`] records the adapter and CLI pair it was verified
//! against. The CLI is installed separately. Record verification only for the selected transport.

use std::path::PathBuf;
use std::sync::Arc;

use paseo_provider::acp::NativeSpawn;

use paseo_plugin::{
    BackgroundTasks, McpToolIdentity, ModePermission, ProviderCatalog, ProviderChoice,
    ProviderLaunch, ProviderPlugin, SessionArchive, SessionRewind, SideConversations, ToolCall,
    ToolCallContext, ToolCallPatch, Transcripts, VerifiedVersions,
};

fn verified(adapter: &str, cli: &str) -> Option<VerifiedVersions> {
    Some(VerifiedVersions {
        adapter: adapter.into(),
        cli: cli.into(),
    })
}

/// The pair for `paseo_claude::claude_native`; [`Claude`]'s own describes claude-agent-acp.
pub(crate) fn claude_native_verified() -> Option<VerifiedVersions> {
    verified("claude stream-json", "2.1.357")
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
            // The `claude` CLI's stream-json protocol, driven by [`paseo_claude::claude_native`].
            native: Some(Native {
                spawn: paseo_claude::claude_native::spawn,
                launch: ProviderLaunch::new("claude", &[]),
            }),
        },
        Builtin {
            plugin: codex(codex_native),
            // `codex app-server`, driven by [`paseo_codex::codex`]; adds
            // background-task listing and `agent.task.stop`.
            native: Some(Native {
                spawn: paseo_codex::codex::spawn,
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

    /// TS `CLAUDE_MODES` (`provider-manifest.ts`).
    fn mode_permission(&self, id: &str) -> Option<ModePermission> {
        match id {
            "plan" => Some(ModePermission::PLANNING),
            "default" => Some(ModePermission::SAFE),
            "acceptEdits" | "auto" => Some(ModePermission::MODERATE),
            "bypassPermissions" => Some(ModePermission::UNATTENDED),
            _ => None,
        }
    }

    /// The model list is what this account's Claude Code offers now; the SDK takes any id.
    fn runs_unlisted_models(&self) -> bool {
        true
    }

    /// The `claude` the adapter runs, and the user settings, which can set the models.
    fn catalog_files(&self, launch: &ProviderLaunch) -> Vec<PathBuf> {
        let settings = crate::sessions::Claude
            .state_dir(&|key| launch.env.get(key).cloned())
            .map(|dir| dir.join("settings.json"));
        std::iter::once(crate::btw::claude::binary(launch))
            .chain(settings)
            .collect()
    }

    /// TS `claudeDefaultMode`.
    fn default_mode(&self, launch: &ProviderLaunch, _modes: &[&str]) -> Option<String> {
        let cloud = ["CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX"]
            .iter()
            .any(|key| launch.env.get(*key).is_some_and(|v| truthy(v)));
        Some(if cloud { "default" } else { "auto" }.into())
    }

    fn side_conversations(&self) -> Option<Arc<dyn SideConversations>> {
        Some(Arc::new(crate::btw::claude::Claude))
    }

    /// Claude names MCP tools `mcp__<server>__<tool>`, over ACP and natively.
    fn permission_mcp_tool(&self, name: &str, cx: &ToolCallContext<'_>) -> Option<McpToolIdentity> {
        claude_mcp_tool(name, cx.mcp_servers)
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
        let mcp = claude_mcp_tool(call.tool_name?, cx.mcp_servers)?;
        Some(ToolCallPatch {
            mcp: Some(mcp),
            ..ToolCallPatch::default()
        })
    }
}

/// TS `isTruthyEnvValue`.
fn truthy(value: &str) -> bool {
    !matches!(
        value.trim().to_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

pub(crate) struct Codex {
    native: bool,
}

/// The Codex plugin for the app-server (`native`) or codex-acp.
pub(crate) fn codex(native: bool) -> Arc<dyn ProviderPlugin> {
    Arc::new(Codex { native })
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
            && let Some(codex) = paseo_provider::acp::which("codex")
        {
            for launch in &mut launches {
                launch
                    .env
                    .insert("CODEX_PATH".into(), codex.to_string_lossy().into_owned());
            }
        }
        launches
    }

    /// The app-server's modes are fixed, but Auto-review needs a Codex new enough, which is not
    /// known here. codex-acp reports its own.
    fn fallback_catalog(&self) -> ProviderCatalog {
        let modes = paseo_codex::codex::items::modes(false).filter(|_| self.native);
        ProviderCatalog {
            models: vec![],
            modes: modes
                .map(|(id, name, description)| ProviderChoice {
                    description: Some((*description).into()),
                    ..ProviderChoice::new(id, name)
                })
                .collect(),
        }
    }

    /// TS `CODEX_MODES` (`provider-manifest.ts`), and codex-acp's ids for the same policies.
    /// `read-only` asks before every edit and command.
    fn mode_permission(&self, id: &str) -> Option<ModePermission> {
        match id {
            "read-only" => Some(ModePermission::SAFE),
            "auto" | "auto-review" | "agent" => Some(ModePermission::MODERATE),
            "full-access" | "agent-full-access" => Some(ModePermission::UNATTENDED),
            _ => None,
        }
    }

    /// TS `buildTurnStartParams` sends the agent's model whether or not `model/list` worked.
    fn sets_model_without_list(&self) -> bool {
        self.native
    }

    /// The `codex` that codex-acp runs; the native adapter launches it directly.
    fn catalog_files(&self, launch: &ProviderLaunch) -> Vec<PathBuf> {
        if self.native {
            return vec![];
        }
        let codex = launch.env.get("CODEX_PATH").map_or("codex", String::as_str);
        vec![codex.into()]
    }

    /// The native adapter lists Auto-review when the installed Codex has it (TS
    /// `resolveDefaultModeId`). codex-acp has modes of its own.
    fn default_mode(&self, _launch: &ProviderLaunch, modes: &[&str]) -> Option<String> {
        use paseo_codex::codex::items::{AUTO_REVIEW_MODE, DEFAULT_MODE};
        let mode = if modes.contains(&AUTO_REVIEW_MODE) {
            AUTO_REVIEW_MODE
        } else {
            DEFAULT_MODE
        };
        self.native.then(|| mode.into())
    }

    fn side_conversations(&self) -> Option<Arc<dyn SideConversations>> {
        Some(Arc::new(crate::btw::codex::Codex))
    }

    /// An MCP tool approval names its tool `<server>.<tool>` (`codex::items`).
    fn permission_mcp_tool(&self, name: &str, cx: &ToolCallContext<'_>) -> Option<McpToolIdentity> {
        codex_mcp_tool(name, cx.mcp_servers)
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
        Some(Arc::new(paseo_codex::codex::Archive))
    }

    fn session_rewind(&self) -> Option<Arc<dyn SessionRewind>> {
        Some(Arc::new(crate::rewind::CodexRewind))
    }
}

/// Reads Claude's `mcp__<server>__<tool>` wire name (TS `readClaudeMcpTool`).
pub(crate) fn claude_mcp_tool(name: &str, servers: &[String]) -> Option<McpToolIdentity> {
    let qualified = name.strip_prefix("mcp__")?;
    // Claude writes characters outside this set as "_". The longest match wins, so a server
    // whose name contains the separator is not cut short.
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
            tool: tool.to_string(),
        });
    }
    // Claude also loads servers of its own that the session config does not list.
    let (server, tool) = qualified.split_once("__")?;
    (!server.is_empty() && !tool.is_empty()).then(|| McpToolIdentity {
        server: server.into(),
        tool: tool.into(),
    })
}

/// Reads Codex's `<server>.<tool>` name for an MCP tool approval (TS `buildMcpToolName`). A
/// configured server whose name has a dot wins over the first dot.
pub(crate) fn codex_mcp_tool(name: &str, servers: &[String]) -> Option<McpToolIdentity> {
    let configured = servers
        .iter()
        .filter(|s| {
            name.strip_prefix(s.as_str())
                .is_some_and(|rest| rest.len() > 1 && rest.starts_with('.'))
        })
        .max_by_key(|s| s.len());
    let (server, tool) = match configured {
        Some(s) => (s.as_str(), &name[s.len() + 1..]),
        None => name.split_once('.')?,
    };
    (!server.is_empty() && !tool.is_empty()).then(|| McpToolIdentity {
        server: server.into(),
        tool: tool.into(),
    })
}

#[cfg(test)]
mod tool_policy_tests {
    use super::*;
    #[test]
    fn reads_claude_mcp_names() {
        let servers = vec![
            "paseo".to_string(),
            "my.server".to_string(),
            "a".into(),
            "a__b".into(),
        ];
        let m = |s: &str, t: &str| {
            Some(McpToolIdentity {
                server: s.into(),
                tool: t.into(),
            })
        };
        assert_eq!(
            claude_mcp_tool("mcp__paseo__speak", &servers),
            m("paseo", "speak")
        );
        assert_eq!(
            claude_mcp_tool("mcp__my_server__x", &servers),
            m("my.server", "x")
        );
        assert_eq!(claude_mcp_tool("mcp__a__b__c", &servers), m("a__b", "c"));
        assert_eq!(
            claude_mcp_tool("mcp__own__tool", &servers),
            m("own", "tool")
        );
        assert_eq!(claude_mcp_tool("Bash", &servers), None);
        assert_eq!(claude_mcp_tool("mcp__paseo__", &servers), None);
    }

    #[test]
    fn reads_codex_mcp_names() {
        let servers = vec!["computer-use".to_string(), "my.server".to_string()];
        let m = |s: &str, t: &str| {
            Some(McpToolIdentity {
                server: s.into(),
                tool: t.into(),
            })
        };
        assert_eq!(
            codex_mcp_tool("computer-use.open_app", &servers),
            m("computer-use", "open_app")
        );
        assert_eq!(codex_mcp_tool("my.server.x", &servers), m("my.server", "x"));
        assert_eq!(codex_mcp_tool("other.tool", &servers), m("other", "tool"));
        assert_eq!(codex_mcp_tool("shell", &servers), None);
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

    // TS `resolveDefaultModeId` of the Claude and Codex clients.
    #[test]
    fn the_advertised_mode_follows_the_environment_and_the_listed_modes() {
        let claude = |key: &str, value: &str| {
            let mut launch = ProviderLaunch::new("claude", &[]);
            launch.env.insert(key.into(), value.into());
            Claude.default_mode(&launch, &[])
        };
        for key in ["CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX"] {
            for on in ["1", "true", " YES "] {
                assert_eq!(claude(key, on).as_deref(), Some("default"), "{key}={on:?}");
            }
            for off in ["", " ", "0", "False", "no", " off "] {
                assert_eq!(claude(key, off).as_deref(), Some("auto"), "{key}={off:?}");
            }
        }
        let codex = |native: bool, modes: &[&str]| {
            Codex { native }.default_mode(&ProviderLaunch::new("codex", &[]), modes)
        };
        let listed = ["read-only", "auto", "auto-review", "full-access"];
        assert_eq!(codex(true, &listed).as_deref(), Some("auto-review"));
        // Codex is too old, or no catalog was read yet.
        assert_eq!(codex(true, &listed[..2]).as_deref(), Some("auto"));
        assert_eq!(codex(true, &[]).as_deref(), Some("auto"));
        assert_eq!(codex(false, &["read-only", "agent"]), None);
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
