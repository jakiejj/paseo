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
mod npx;
mod procs;
mod profiles;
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
use std::time::Duration;

use paseo_core::{Ctx, Registry};

pub use crate::providers::{AgentsConfig, ProviderConfig};
pub use crate::runtime::{Agents, Drain, PromoteResult, PromptResult, QueuedPrompt};
pub use crate::store::MIGRATIONS;

/// How often idle adapters are checked for shutdown, at most (a shorter
/// `agents.idle_stop_secs` sweeps at half of it).
const IDLE_SWEEP: Duration = Duration::from_secs(5 * 60);

pub async fn init(ctx: &Ctx, reg: &mut Registry) -> anyhow::Result<()> {
    store::init_schema(ctx)?;
    let agents = Arc::new(Agents::new(ctx.clone(), providers::Providers::load(ctx)?));
    ctx.services.put(agents.clone());
    ctx.services.put(Arc::new(runtime::Drain::default()));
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
    let reaped = procs::reap(ctx).await?;
    if reaped > 0 {
        tracing::info!("stopped {reaped} adapter(s) left by a previous daemon");
    }
    agents.recover().await?;
    // Turns of adopted sessions continued in the provider's own CLI.
    external_sessions::spawn(ctx.clone(), agents.clone());
    // Learn the catalogs of providers never run here, so the first
    // `provider.list` already has models (an npx cold start outlasts its wait).
    let probing = agents.clone();
    tokio::spawn(async move { probing.probe_catalogs(Duration::ZERO).await });
    let cancel = ctx.cancel.clone();
    tokio::spawn(async move {
        let every = (agents.idle_stop() / 2).clamp(Duration::from_millis(100), IDLE_SWEEP);
        let mut tick = tokio::time::interval(every);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tick.tick() => agents.stop_idle().await,
            }
        }
    });
    Ok(())
}
