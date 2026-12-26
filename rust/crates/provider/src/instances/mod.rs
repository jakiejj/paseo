use std::collections::BTreeMap;

use async_trait::async_trait;
use serde_json::{Map, Value};

pub mod claude;
pub mod codex;
pub mod fields;
pub mod home;
pub mod links;
pub mod port;
pub mod secrets;
pub mod settings;
pub mod sign_in;
pub mod storage;

#[cfg(all(test, unix))]
mod hook_tests;

pub use fields::{ConfigField, SettingsSnapshot};
pub use home::{DirectoryMode, ResolvedDirectory};
pub use port::{InstancePort, InstanceRuntime};
pub use storage::InstanceStorage;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstanceError {
    Configuration(String),
    Failed(String),
}

pub type InstanceResult<T> = Result<T, InstanceError>;

impl InstanceError {
    pub fn configuration(message: impl Into<String>) -> Self {
        Self::Configuration(message.into())
    }
}

impl std::fmt::Display for InstanceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Configuration(message) | Self::Failed(message)) = self;
        f.write_str(message)
    }
}

impl std::error::Error for InstanceError {}

impl From<std::io::Error> for InstanceError {
    fn from(error: std::io::Error) -> Self {
        Self::Failed(error.to_string())
    }
}

#[derive(Clone)]
pub struct InstanceContext {
    pub id: String,
    pub directories: BTreeMap<String, ResolvedDirectory>,
    pub settings: Map<String, Value>,
    pub secrets: BTreeMap<String, String>,
    pub env: BTreeMap<String, String>,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct ResolvedInstance {
    pub env: BTreeMap<String, String>,
    pub unset_env: Vec<String>,
    pub args: Vec<String>,
}

#[async_trait]
pub trait InstanceHooks: Send + Sync {
    fn fields(&self) -> Vec<ConfigField>;

    fn parse_settings(&self, settings: &Map<String, Value>) -> Result<Map<String, Value>, String>;

    async fn resolve(&self, ctx: &InstanceContext) -> InstanceResult<ResolvedInstance>;

    async fn prepare(&self, _ctx: &InstanceContext) -> InstanceResult<()> {
        Ok(())
    }

    async fn sign_in_command(
        &self,
        _ctx: &InstanceContext,
        _resolved: &ResolvedInstance,
    ) -> InstanceResult<Option<Vec<String>>> {
        Ok(None)
    }

    async fn cleanup(
        &self,
        _ctx: &InstanceContext,
        _managed_dir: Option<&str>,
        _resolved: &ResolvedInstance,
    ) -> InstanceResult<()> {
        Ok(())
    }
}

pub(crate) fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}
