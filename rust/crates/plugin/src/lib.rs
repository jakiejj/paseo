//! The Rust interface for Paseo plugins (rust/PLUGINS-SPEC.md).
//!
//! A plugin implements [`Plugin`] and returns its contributions. Built-in plugins are compiled into
//! the daemon (`paseo-plugins`); an external plugin is its own binary whose `main` calls [`serve`].

use std::sync::Arc;

use serde::{Deserialize, Serialize};

pub mod provider;
mod serve;
pub mod side;
pub mod tasks;
pub mod transcripts;
pub mod usage;

pub use async_trait::async_trait;
pub use provider::{
    AutoAcceptMode, CommandKind, ProviderCatalog, ProviderChoice, ProviderLaunch, ProviderPlugin,
    ProviderPluginSource, ProviderPlugins, ProviderStatus, RewindFork, SessionRewind, ToolCall,
    ToolCallContext, ToolCallPatch,
};
pub use serve::{Contributes, InitializeResult, serve, serve_io};
pub use side::{OnText, SideConversation, SideConversations, SideOpen};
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
    fn usage_sources(&self) -> Vec<Arc<dyn UsageSource>> {
        Vec::new()
    }
    /// Built-in only in v1: provider hooks run on every ACP event, too often for a process hop.
    fn providers(&self) -> Vec<Arc<dyn ProviderPlugin>> {
        Vec::new()
    }
}
