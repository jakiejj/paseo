//! `paseo-agents`: coding agents driven over ACP (Agent Client Protocol).
//!
//! Each agent runs an ACP adapter (`claude-agent-acp`, `codex-acp`, or one
//! from `[agents.providers.<id>]`) as a child process in its workspace. The
//! adapter's `session/update` stream becomes the agent's timeline.

mod acp;
mod api;
mod background;
mod btw;
mod builtin;
mod codex;
mod commands;
mod elicitation;
mod external_sessions;
mod jj;
mod lineage;
mod origin;
mod procs;
pub mod profiles;
mod provider_llm;
mod providers;
mod rewind;
mod runtime;
mod search;
mod seed;
mod sessions;
mod store;
mod subagents;
mod timeline;

use std::sync::Arc;

use paseo_core::{Ctx, Registry};

pub use crate::api::{
    INSPECT_PROVIDER_CLI, METHOD_CAPABILITIES, PROVIDER_CLI_INSPECT, PROVIDER_CLI_UPDATE,
    PROVIDER_SETTINGS, REFRESH_PROVIDER_CATALOG, SET_PROVIDER_ENABLED, UPDATE_PROVIDER_CLI,
    register_profiles,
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
