//! Plugins compiled into the daemon. Each is a port of a TS plugin under `plugins/`.

use std::sync::Arc;

use paseo_plugin::Plugin;

pub mod antigravity;
pub mod claude_usage;
pub mod codex_usage;
pub mod speech;

/// The built-ins; `home` is the daemon's home, where the speech plugin keeps its models.
pub fn all(
    home: &std::path::Path,
    worker: Option<paseo_speech_local::WorkerCommand>,
) -> Vec<Arc<dyn Plugin>> {
    vec![
        claude_usage::plugin(),
        codex_usage::plugin(),
        antigravity::plugin(),
        speech::plugin(speech::models_dir(home), worker),
    ]
}
