//! Runs a plugin as an external process: JSON-RPC 2.0 over stdin/stdout.

use std::sync::Arc;

use crate::Plugin;

/// Serve `plugin` on stdin/stdout until the daemon closes stdin.
pub async fn serve(plugin: Arc<dyn Plugin>) -> anyhow::Result<()> {
    let _ = plugin;
    anyhow::bail!("paseo_plugin::serve is not implemented yet")
}
