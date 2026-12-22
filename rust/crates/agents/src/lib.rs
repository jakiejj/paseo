//! Coding agents share an internal session protocol. The Rust Codex client,
//! the Claude SDK worker and external ACP adapters all publish session updates
//! through that protocol for the runtime to record in the agent timeline.

mod acp;
mod api;
mod background;
mod btw;
mod builtin;
mod claude_native;
mod codex;
mod commands;
mod elicitation;
mod external_sessions;
mod fleet;
mod idle_cleanup;
mod jj;
mod lineage;
mod origin;
mod procs;
pub mod profiles;
mod prompt_images;
mod provider_llm;
mod providers;
mod rewind;
mod runtime;
mod search;
mod seed;
mod sessions;
mod store;
mod subagents;
mod subscriptions;
mod timeline;
mod tool_policy;

use std::sync::Arc;

use paseo_core::{Ctx, Registry};

pub use crate::api::{
    INSPECT_PROVIDER_CLI, METHOD_CAPABILITIES, PROVIDER_CLI_INSPECT, PROVIDER_CLI_UPDATE,
    PROVIDER_SETTINGS, REFRESH_PROVIDER_CATALOG, SET_PROVIDER_ENABLED, TOPIC_CAPABILITIES,
    UPDATE_PROVIDER_CLI, register_profiles,
};
/// Adapter process groups a store records that still run (for holder status).
pub use crate::procs::live_recorded as live_adapter_groups;
pub use crate::providers::{AgentsConfig, ProviderConfig};
#[cfg(unix)]
pub use crate::runtime::holder;
pub use crate::runtime::{Agents, PROVIDER_UNAVAILABLE, PromoteResult, PromptResult, QueuedPrompt};
pub use crate::store::MIGRATIONS;
/// The storage cutover's copy into the agent session holder's store.
pub use crate::store::cutover;
/// The agent subscriptions' event listener (`agent_api::settled` waits on it).
pub use crate::subscriptions::LISTENER as SUBSCRIPTIONS_LISTENER;

pub async fn init(ctx: &Ctx, reg: &mut Registry) -> anyhow::Result<()> {
    let agents = Arc::new(Agents::new(ctx.clone())?);
    ctx.services.put(agents.clone());
    ctx.services.put(Arc::new(jj::JjAgents::new(ctx)));
    let provider_llm: Arc<dyn paseo_core::services::ProviderLlm> =
        Arc::new(provider_llm::AgentProviderLlm {
            ctx: ctx.clone(),
            providers: agents.providers.clone(),
        });
    ctx.services.put(provider_llm);
    ctx.scopes
        .add(Arc::new(lineage::AgentScope { ctx: ctx.clone() }));
    seed::register(reg, agents.clone());
    btw::register(reg, agents.clone());
    fleet::register(reg, agents.clone());
    subscriptions::register(reg, agents.clone());
    api::register(reg, agents);
    Ok(())
}

/// Stop every adapter process. The daemon owns this: it awaits it after
/// `serve` returns (the task [`start`] spawns only stops sweeping on cancel).
/// Runs once; later calls return when the first is done.
pub async fn shutdown(ctx: &Ctx) {
    if let Some(agents) = ctx.services.get::<Agents>() {
        agents.shutdown().await;
    }
}

/// Restart recovery and background upkeep: kills adapters a crashed daemon
/// left running, resumes pending agent work in the background (see
/// [`Agents::recover`]), and starts catalog probes.
pub async fn start(ctx: &Ctx) -> anyhow::Result<()> {
    let agents = ctx
        .services
        .get::<Agents>()
        .ok_or_else(|| anyhow::anyhow!("paseo-agents: init was not called"))?;
    agents.start().await
}
