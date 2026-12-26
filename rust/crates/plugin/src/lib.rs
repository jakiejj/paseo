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
    pub id: String,
    pub name: String,
    pub version: String,
}

pub trait Plugin: Send + Sync {
    fn info(&self) -> PluginInfo;
    fn workspace_archive_before(&self) -> Option<Arc<dyn ArchiveCheck>> {
        None
    }
    fn usage_sources(&self) -> Vec<Arc<dyn UsageSource>> {
        Vec::new()
    }
    fn providers(&self) -> Vec<Arc<dyn ProviderPlugin>> {
        Vec::new()
    }
    fn speech_engines(&self) -> Vec<Arc<dyn SpeechEngine>> {
        Vec::new()
    }
}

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

#[async_trait]
pub trait ArchiveChecks: Send + Sync {
    async fn enabled(&self) -> Vec<(PluginInfo, Arc<dyn ArchiveCheck>)>;
}
