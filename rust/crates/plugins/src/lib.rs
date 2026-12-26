use std::sync::Arc;
use std::time::Duration;

use paseo_core::{Ctx, Registry};
use paseo_plugin::{Plugin, ProviderPluginSource, ProviderPlugins, SpeechEngines};

pub mod api;
pub mod builtin;
pub mod config;
pub mod external;
pub mod provider_env;
pub mod registry;
pub mod usage;

pub use registry::{DbFile, PluginEntry, Plugins, SettingsStore};
pub use usage::{ListOptions, ReportEntry, UsageEngine};

const REAP_EVERY: Duration = Duration::from_secs(30);

pub async fn init(ctx: &Ctx, reg: &mut Registry) -> anyhow::Result<()> {
    init_with(
        ctx,
        reg,
        builtin::all(
            &ctx.config.home,
            ctx.services
                .get::<paseo_speech_local::WorkerCommand>()
                .as_deref()
                .cloned(),
        ),
        external::Timeouts::default(),
    )
}

pub fn init_with(
    ctx: &Ctx,
    reg: &mut Registry,
    builtins: Vec<Arc<dyn Plugin>>,
    timeouts: external::Timeouts,
) -> anyhow::Result<()> {
    let settings = ctx
        .services
        .get::<dyn SettingsStore>()
        .unwrap_or_else(|| Arc::new(ctx.db.clone()));
    let plugins = Plugins::load(&ctx.config, settings, builtins, timeouts)?;
    ctx.services
        .put(Arc::new(ProviderPlugins(plugins.enabled_providers())));
    ctx.services
        .put(Arc::new(SpeechEngines(plugins.enabled_speech_engines())));
    ctx.services
        .put::<dyn paseo_plugin::ArchiveChecks>(plugins.clone());
    let source: Arc<dyn ProviderPluginSource> = plugins.clone();
    ctx.services.put(source);

    let home = dirs::home_dir().unwrap_or_else(|| ctx.config.home.clone());
    let env = std::env::vars().collect();
    let engine = UsageEngine::new(plugins.clone(), home, env, usage::Timing::default());
    api::register(reg, plugins.clone(), engine.clone());
    ctx.services.put(plugins);
    ctx.services.put(engine);
    Ok(())
}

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
