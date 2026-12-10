//! Plugins compiled into the daemon. Each is a port of a TS plugin under `plugins/`.

use std::sync::Arc;

use paseo_plugin::Plugin;

pub mod antigravity;
pub mod claude_usage;
pub mod codex_usage;
pub mod speech;

pub fn all() -> Vec<Arc<dyn Plugin>> {
    vec![
        claude_usage::plugin(),
        codex_usage::plugin(),
        antigravity::plugin(),
        speech::plugin(),
    ]
}
