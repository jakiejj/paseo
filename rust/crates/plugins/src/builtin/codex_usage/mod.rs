//! Port of `plugins/codex-usage-source`.

use std::sync::Arc;

use paseo_plugin::{Plugin, PluginInfo};

struct P;

impl Plugin for P {
    fn info(&self) -> PluginInfo {
        PluginInfo {
            id: "codex-usage".into(),
            name: "Codex usage".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }
}

pub fn plugin() -> Arc<dyn Plugin> {
    Arc::new(P)
}
