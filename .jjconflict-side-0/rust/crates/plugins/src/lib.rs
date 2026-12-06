//! Plugin registry, external plugin host, usage reports and the built-in plugins
//! (rust/PLUGINS-SPEC.md). Runs before `paseo_agents::init` so agents can read provider plugins
//! from `ctx.services`.
//!
//! Services stored: [`Plugins`] (the registry), [`UsageEngine`] and
//! [`paseo_plugin::ProviderPlugins`] (enabled built-in providers).

use std::sync::Arc;
use std::time::Duration;

use paseo_core::{Ctx, Registry};
use paseo_plugin::{Plugin, ProviderPlugins};

pub mod api;
pub mod builtin;
pub mod config;
pub mod external;
pub mod registry;
pub mod usage;

pub use registry::{PluginEntry, Plugins};
pub use usage::{ListOptions, ReportEntry, UsageEngine};

/// How often idle external plugins are looked for.
const REAP_EVERY: Duration = Duration::from_secs(30);

/// Load plugins, register methods, store services.
pub async fn init(ctx: &Ctx, reg: &mut Registry) -> anyhow::Result<()> {
    init_with(ctx, reg, builtin::all(), external::Timeouts::default())
}

/// [`init`] with chosen built-ins and host timeouts (tests).
pub fn init_with(
    ctx: &Ctx,
    reg: &mut Registry,
    builtins: Vec<Arc<dyn Plugin>>,
    timeouts: external::Timeouts,
) -> anyhow::Result<()> {
    let plugins = Plugins::load(&ctx.config, ctx.db.clone(), builtins.clone(), timeouts)?;
    let enabled = plugins.enabled_builtin_ids();
    let providers = builtins
        .iter()
        .filter(|p| enabled.contains(&p.info().id))
        .flat_map(|p| p.providers())
        .collect();
    ctx.services.put(Arc::new(ProviderPlugins(providers)));

    let home = dirs::home_dir().unwrap_or_else(|| ctx.config.home.clone());
    let env = std::env::vars().collect();
    let engine = UsageEngine::new(plugins.clone(), home, env, usage::Timing::default());
    api::register(reg, plugins.clone(), engine.clone());
    ctx.services.put(plugins);
    ctx.services.put(engine);
    Ok(())
}

/// Runs after every crate registered: stops idle external plugins, and kills them all when the
/// daemon shuts down.
pub async fn start(ctx: &Ctx) -> anyhow::Result<()> {
    let Some(plugins) = ctx.services.get::<Plugins>() else {
        return Ok(());
    };
    let cancel = ctx.cancel.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(REAP_EVERY);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    plugins.kill_all();
                    return;
                }
                _ = tick.tick() => plugins.reap_idle().await,
            }
        }
    });
    Ok(())
}
