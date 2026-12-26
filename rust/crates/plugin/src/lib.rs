//! The Rust interface for Paseo plugins (rust/PLUGINS-SPEC.md).
//!
//! A plugin implements [`Plugin`] and returns its contributions. Built-in plugins are compiled into
//! the daemon (`paseo-plugins`); an external plugin is its own binary whose `main` calls [`serve`].

use std::sync::Arc;

use serde::{Deserialize, Serialize};

pub mod modes;
pub mod openai_endpoint;
pub mod provider;
mod serve;
pub mod side;
pub mod speech;
pub mod tasks;
pub mod transcripts;
pub mod usage;
pub mod version;

pub use async_trait::async_trait;
pub use modes::{ModePermission, ModePrivilege, OfferedMode, PermissionTier};
pub use provider::{
    AutoAcceptMode, CommandKind, McpToolIdentity, ProviderCatalog, ProviderChoice, ProviderLaunch,
    ProviderPlugin, ProviderPluginSource, ProviderPlugins, ProviderStatus, RewindFork,
    SessionArchive, SessionRewind, ToolCall, ToolCallContext, ToolCallPatch, VerifiedVersions,
    parse_mcp_tool_name,
};
pub use serve::{Contributes, InitializeResult, serve, serve_io};
pub use side::{OnText, SideConversation, SideConversations, SideOpen};
pub use speech::{
    ModelState, RateLimited, SpeechAudio, SpeechEngine, SpeechFile, SpeechModel, SpeechModels,
    SpeechPart, SpeechSite, SpeechToText, TextToSpeech, Transcript, TurnDetection, TurnDetector,
    TurnEvent,
};
pub use tasks::{AdapterLink, BackgroundTasks, Task, TaskSession, TaskSink, TaskWatch};
pub use transcripts::{
    EnvLookup, SubagentStatus, TranscriptItem, TranscriptSession, TranscriptSubagent, Transcripts,
};
pub use usage::UsageSource;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginInfo {
    /// Stable id, `[a-z0-9-]{1,64}`; the config key under `[plugins.<id>]`.
    pub id: String,
    pub name: String,
    pub version: String,
}

/// One plugin: identity plus what it contributes. Contributions are built once when the plugin
/// loads.
pub trait Plugin: Send + Sync {
    fn info(&self) -> PluginInfo;
    /// Warnings only. The user can confirm an archive without calling this hook again.
    fn workspace_archive_before(&self) -> Option<Arc<dyn ArchiveCheck>> {
        None
    }
    fn usage_sources(&self) -> Vec<Arc<dyn UsageSource>> {
        Vec::new()
    }
    /// Built-in only in v1: provider hooks run on every ACP event, too often for a process hop.
    fn providers(&self) -> Vec<Arc<dyn ProviderPlugin>> {
        Vec::new()
    }
    /// Speech engines for dictation and voice mode, by provider id. Built-in only, like providers:
    /// audio runs per 30 ms frame.
    fn speech_engines(&self) -> Vec<Arc<dyn SpeechEngine>> {
        Vec::new()
    }
}

/// Speech engines of enabled plugins. `paseo-plugins` stores it in `ctx.services`; the voice
/// service reads it from there.
pub struct SpeechEngines(pub Vec<Arc<dyn SpeechEngine>>);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveWorkspace {
    pub id: String,
    pub project_id: String,
    pub cwd: String,
    pub name: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ArchiveWarning {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

#[async_trait]
pub trait ArchiveCheck: Send + Sync {
    async fn check(&self, workspace: &ArchiveWorkspace) -> anyhow::Result<Vec<ArchiveWarning>>;
}

/// Enabled hooks, read afresh so disabling a plugin stops its warnings immediately.
#[async_trait]
pub trait ArchiveChecks: Send + Sync {
    async fn enabled(&self) -> Vec<(PluginInfo, Arc<dyn ArchiveCheck>)>;
}
