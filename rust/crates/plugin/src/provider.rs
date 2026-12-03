//! Provider plugins: ACP agents with per-provider launch, checks and event mapping. Built-in only
//! in v1. Shape owned by the Antigravity port (`paseo-plugins/src/builtin/antigravity`).

use std::sync::Arc;

/// An ACP provider contributed by a plugin.
pub trait ProviderPlugin: Send + Sync {
    /// Provider id, e.g. "antigravity".
    fn id(&self) -> &str;
}

/// Provider plugins of enabled plugins. `paseo-plugins` stores it in `ctx.services` before
/// `paseo-agents` initializes; agents read it from there.
pub struct ProviderPlugins(pub Vec<Arc<dyn ProviderPlugin>>);
