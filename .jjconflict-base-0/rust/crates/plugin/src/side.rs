//! Side conversations (`/btw`): questions about an agent's session that run in a fork of it and
//! never reach its history. A provider offers them with [`ProviderPlugin::side_conversations`];
//! the daemon lists the `btw` capability only for providers that do.
//!
//! The fork has to reuse the provider's prompt cache: the session's system prompt, tools and
//! history go out unchanged, and only the side messages are new. An implementation that cannot
//! do that should not offer side conversations.
//!
//! [`ProviderPlugin::side_conversations`]: crate::ProviderPlugin::side_conversations

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::ProviderLaunch;

/// Called with the answer so far as it streams.
pub type OnText = Arc<dyn Fn(&str) + Send + Sync>;

/// The session a side conversation forks.
#[derive(Debug, Clone, Default)]
pub struct SideOpen {
    /// The provider's session id of the agent.
    pub session_id: String,
    pub cwd: PathBuf,
    /// The command the agent's adapter runs with (its environment complete).
    pub launch: ProviderLaunch,
    /// The agent's current model and mode ids, when it reported them.
    pub model: Option<String>,
    pub mode: Option<String>,
    /// The ACP `mcpServers` the agent's session was created with.
    pub mcp_servers: Vec<Value>,
}

/// One open side conversation. Follow-ups see the earlier side messages; none of them reach the
/// agent's session.
#[async_trait]
pub trait SideConversation: Send + Sync {
    /// Ask and wait for the whole answer. `on_text` gets the answer so far as it streams, for
    /// providers that stream it.
    async fn send(&self, text: &str, on_text: OnText) -> anyhow::Result<String>;
    /// Stop the fork and drop what it holds. Idempotent.
    async fn close(&self);
}

/// Opens side conversations on a provider's sessions.
#[async_trait]
pub trait SideConversations: Send + Sync {
    async fn open(&self, open: SideOpen) -> anyhow::Result<Arc<dyn SideConversation>>;
}
