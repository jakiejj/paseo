//! Port of `plugins/antigravity-provider`.

use std::sync::Arc;

use paseo_plugin::{Plugin, PluginInfo};

struct P;

impl Plugin for P {
    fn info(&self) -> PluginInfo {
        PluginInfo {
            id: "antigravity".into(),
            name: "Antigravity".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }
}

pub fn plugin() -> Arc<dyn Plugin> {
    Arc::new(P)
}
