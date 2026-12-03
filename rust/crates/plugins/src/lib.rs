//! Plugin registry, external plugin host, usage reports and the built-in plugins
//! (rust/PLUGINS-SPEC.md). Runs before `paseo_agents::init` so agents can read provider plugins
//! from `ctx.services`.

use std::sync::Arc;

use paseo_core::{Ctx, Registry};
use paseo_plugin::{Plugin, ProviderPlugins};

pub mod builtin;

/// Load enabled plugins, register methods, store services.
pub async fn init(ctx: &Ctx, reg: &mut Registry) -> anyhow::Result<()> {
    let _ = reg;
    let plugins: Vec<Arc<dyn Plugin>> = builtin::all();
    let providers = plugins.iter().flat_map(|p| p.providers()).collect();
    ctx.services.put(Arc::new(ProviderPlugins(providers)));
    Ok(())
}

/// Runs after every crate registered.
pub async fn start(ctx: &Ctx) -> anyhow::Result<()> {
    let _ = ctx;
    Ok(())
}
