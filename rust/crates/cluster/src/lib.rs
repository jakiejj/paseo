pub mod api;
pub mod code;
mod dispatch;
pub mod et;
#[cfg(all(feature = "et", unix))]
pub mod et_server;
mod lan;
pub mod log;
pub mod runtime;
pub mod state;

use paseo_core::{Ctx, Registry};

pub use log::{ClusterLog, Committed, ProposeError};
pub use runtime::{Cluster, HostStatus, MIGRATIONS};
pub use state::{ClusterCmd, ClusterState};

pub async fn init(ctx: &Ctx, reg: &mut Registry) -> anyhow::Result<()> {
    let cluster = Cluster::new(ctx)?;
    ctx.auth
        .gate_accounts(std::sync::Arc::new(runtime::AccountsGate(
            std::sync::Arc::downgrade(&cluster),
        )));
    api::register(&cluster, reg);
    ctx.set_router(cluster.clone());
    ctx.services.put(cluster);
    Ok(())
}

pub async fn start(ctx: &Ctx) -> anyhow::Result<()> {
    if let Some(c) = ctx.services.get::<Cluster>() {
        c.sweep_link_tokens().await?;
        c.start();
        if let Some(port) = c.lan_port
            && let Err(e) = lan::start(ctx.clone(), port).await
        {
            tracing::warn!(%e, "could not start LAN listener");
        }
    }
    #[cfg(all(feature = "et", unix))]
    start_et(ctx);
    Ok(())
}

#[cfg(all(feature = "et", unix))]
fn start_et(ctx: &Ctx) {
    let Some(addr) = ctx.config.server.et_listen() else {
        return;
    };
    let ports: Vec<u16> = ctx
        .config
        .server
        .listen
        .addrs()
        .iter()
        .filter_map(|a| a.rsplit_once(':')?.1.parse().ok())
        .filter(|p| *p != 0)
        .collect();
    match et_server::EtServer::bind(addr, ports, et_server::Limits::default()) {
        Ok(server) => {
            tracing::info!("eternal terminal listening on {addr}");
            let server = std::sync::Arc::new(server);
            ctx.services.put(server.clone());
            let weak = std::sync::Arc::downgrade(&server);
            ctx.auth
                .on_account_changed(std::sync::Arc::new(move |change| {
                    if !change.holds(paseo_core::Permission::WorkspaceWrite)
                        && let Some(server) = weak.upgrade()
                    {
                        let n = server.end_account(&change.account_id);
                        if n > 0 {
                            tracing::info!(account = %change.account_id, "ended {n} ET sessions");
                        }
                    }
                    Box::pin(async {})
                }));
            let cancel = ctx.cancel.clone();
            tokio::spawn(async move {
                cancel.cancelled().await;
                let _ = tokio::task::spawn_blocking(move || server.shutdown(ET_SHUTDOWN)).await;
            });
        }
        Err(e) => tracing::warn!("eternal terminal off: cannot listen on {addr}: {e}"),
    }
}

#[cfg(all(feature = "et", unix))]
const ET_SHUTDOWN: std::time::Duration = std::time::Duration::from_secs(1);

pub async fn shutdown(ctx: &Ctx) {
    #[cfg(all(feature = "et", unix))]
    if let Some(server) = ctx.services.get::<et_server::EtServer>() {
        let _ = tokio::task::spawn_blocking(move || server.shutdown(ET_SHUTDOWN)).await;
    }
    #[cfg(not(all(feature = "et", unix)))]
    let _ = ctx;
}
