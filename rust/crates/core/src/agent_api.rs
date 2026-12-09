//! The agent interface for host services. Schedules, heartbeats and threads
//! create, prompt, wait on, archive and read agents only through
//! [`AgentApi`], never through the agent runtime itself.
//!
//! The interface is the `agent.*` methods in [`METHODS`]. Whatever runs this
//! host's agents serves them: the in-process runtime (`paseo-agents`)
//! registers them, and a daemon whose agents live in the agent session
//! holder forwards them to it. [`missing`] lets a daemon refuse to start
//! without them, so a host service never checks which one it runs on. A ref
//! to another cluster host's agent (`<host>/agt_…`) goes to that host along
//! the cluster route, where the same interface answers.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{ApiResult, Caller, Ctx, Registry, internal};

/// The methods every daemon serves for its host services.
pub const METHODS: &[&str] = &[
    "agent.get",
    "agent.create",
    "agent.wait",
    "agent.archive",
    "agent.queue_prompt",
];

/// The interface methods `reg` does not serve.
pub fn missing(reg: &Registry) -> Vec<&'static str> {
    METHODS
        .iter()
        .copied()
        .filter(|m| !reg.methods.contains_key(*m))
        .collect()
}

/// What host services read of an agent. Lenient: a field a host does not
/// send keeps its default.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AgentView {
    pub id: String,
    pub workspace_id: String,
    pub title: String,
    /// `idle`, `starting`, `running`, `blocked`, `error`, …
    pub status: String,
    /// Parent agent ref (`<host>/agt_…`), for the agent scope rule.
    pub parent: Option<String>,
    pub archived: bool,
    pub provider: String,
    pub model: Option<String>,
}

impl AgentView {
    /// A turn is in flight, or waits on a permission or a question.
    pub fn busy(&self) -> bool {
        matches!(self.status.as_str(), "starting" | "running" | "blocked")
    }
}

/// `agent.create` for a host service.
#[derive(Debug, Clone, Serialize)]
pub struct NewAgent {
    pub workspace_id: String,
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Idempotency key: a retried create returns the first agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub op: Option<String>,
}

/// See the module docs. `agent` is an id on this host or a ref
/// `<host>/agt_…`; `caller` is who the call is made for, and the serving
/// side applies its permission and scope checks to it.
#[async_trait]
pub trait AgentApi: Send + Sync {
    async fn agent_get(&self, caller: &Caller, agent: &str) -> ApiResult<AgentView>;
    /// Create on this host.
    async fn agent_create(&self, caller: &Caller, new: &NewAgent) -> ApiResult<AgentView>;
    /// Until the agent's turn ends.
    async fn agent_wait(&self, caller: &Caller, agent: &str) -> ApiResult<AgentView>;
    async fn agent_archive(&self, caller: &Caller, agent: &str) -> ApiResult<()>;
    /// Queue `text` as `sender` through the agent's normal queue (sent at
    /// once when it is idle; never interrupts). Returns the prompt id.
    async fn agent_queue_prompt(
        &self,
        caller: &Caller,
        agent: &str,
        text: &str,
        sender: &str,
    ) -> ApiResult<String>;
}

/// The host and the id on it: `None` for this host.
fn split(agent: &str) -> (Option<&str>, &str) {
    match agent.split_once('/') {
        Some((host, id)) => (Some(host), id),
        None => (None, agent),
    }
}

async fn call<R: serde::de::DeserializeOwned>(
    ctx: &Ctx,
    caller: &Caller,
    agent: &str,
    method: &str,
    mut params: Value,
) -> ApiResult<R> {
    let (host, id) = split(agent);
    params["id"] = json!(id);
    let out = ctx.call(caller, host, method, params).await?;
    serde_json::from_value(out).map_err(internal)
}

/// Through the registry, local or along the cluster route.
#[async_trait]
impl AgentApi for Ctx {
    async fn agent_get(&self, caller: &Caller, agent: &str) -> ApiResult<AgentView> {
        call(self, caller, agent, "agent.get", json!({})).await
    }

    async fn agent_create(&self, caller: &Caller, new: &NewAgent) -> ApiResult<AgentView> {
        let params = serde_json::to_value(new).map_err(internal)?;
        let out = self.call(caller, None, "agent.create", params).await?;
        // `agent.create` answers with the agent, or wraps it in `agent`.
        let agent = match out.get("agent") {
            Some(a) if a.is_object() => a.clone(),
            _ => out,
        };
        serde_json::from_value(agent).map_err(internal)
    }

    async fn agent_wait(&self, caller: &Caller, agent: &str) -> ApiResult<AgentView> {
        call(self, caller, agent, "agent.wait", json!({})).await
    }

    async fn agent_archive(&self, caller: &Caller, agent: &str) -> ApiResult<()> {
        call::<Value>(self, caller, agent, "agent.archive", json!({})).await?;
        Ok(())
    }

    async fn agent_queue_prompt(
        &self,
        caller: &Caller,
        agent: &str,
        text: &str,
        sender: &str,
    ) -> ApiResult<String> {
        let out: Value = call(
            self,
            caller,
            agent,
            "agent.queue_prompt",
            json!({"text": text, "sender": sender}),
        )
        .await?;
        Ok(out["prompt"].as_str().unwrap_or_default().to_owned())
    }
}
