//! Cluster membership, links, hop routing and token replication (D11). Method names: API.md.
//!
//! - **Shared state** is only the cluster record: the cluster itself, members,
//!   links and client tokens ([`state`]). Each entry merges on its own (newer
//!   write wins; member and token removals are permanent tombstones, links can
//!   be re-added) and changes flood over links. Replication sits behind
//!   [`log::ClusterLog`] so Raft can replace it.
//! - **Links**: a link has a half per direction, each a
//!   [`paseo_core::client::Client`] session authenticated with the
//!   cluster-replicated client token `link:<its host id>` (core verifies it as
//!   `Caller::Peer`). A host's outbound half dials a neighbour that has an
//!   address and reconnects with backoff, or at once when the neighbour's own
//!   half syncs with this host. Its reverse half rides the neighbour's dial:
//!   once that dial is up, the dialer opens a tunnel over it
//!   (`cluster.reverse.open`, then the `cluster.reverse` topic) and pipes it
//!   to its own listener, and this host runs its session through it. A half is
//!   up only after a full anti-entropy exchange, which repeats every 5
//!   minutes; a failed exchange or flood drops that half. The link is up while
//!   either half is: calls and subscriptions take the outbound half when it is
//!   up, else the reverse one, and floods and link reports go over both. A
//!   dialer offers the tunnel only when the peer's welcome lists the
//!   `cluster_reverse` capability, so an older peer gets outbound halves only.
//!   A host on another version links too; its version travels in its link
//!   report and `host.list` marks the ones behind `update_required`.
//! - **Joining**: `cluster.invite` stores a hashed one-time invite secret on
//!   this host (24h) and packs it with the cluster id and this host's address
//!   into a join code. `cluster.join` on the new host posts it to
//!   `POST /cluster/accept`, which checks everything, spends the invite
//!   atomically, mints the newcomer's link token, adds it as a member linked
//!   to the inviter and returns the whole record. The invite is never a token.
//! - **Leaving**: `cluster.leave` has a neighbour record this host's removal,
//!   then forgets the cluster locally, so the host can create or join again.
//! - **Routing**: calls and subscriptions for another host go hop by hop along
//!   the lowest total RTT path (hop limit 8) over live links through
//!   `cluster.forward`. A host knows its own links; for the others, each host
//!   gossips its neighbours and smoothed ping times (`cluster.link_state`, not
//!   part of the record) and a link counts only while both ends report it.
//!   A forwarded call carries the original caller so agent scopes still apply
//!   on the target host. The daemon itself travels as `Peer { host }`; a
//!   forwarded `Internal` is refused.
//! - **Removal**: a host that sees itself removed forgets the cluster as
//!   `cluster.leave` does.
//!
//! **Transport.** Addresses are pinned LAN endpoints (`lan://<fingerprint>`),
//! WebSocket URLs (`ws://host:port`, `/ws` is appended), or `et://[user@]host[:et_port]` ([`et`], feature `et`): the link
//! SSHes to the host, opens an Eternal Terminal tunnel to the daemon's
//! loopback port there and speaks WebSocket over it, so the daemon can stay on
//! loopback. Each end of a link dials the other when it has an address. A
//! host the others cannot reach (behind NAT) advertises none
//! (`[cluster] address = "none"`, `--self-address none`): nobody dials it and
//! its neighbours reach it over its own dials. Two such hosts cannot link.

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

/// Create tables, register methods and topics, store services.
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

/// Runs after every crate registered (registry installed): background tasks, restart recovery.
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

/// Start the embedded ET server on `[server] et_listen`. A bind failure (an
/// `etserver` holding the port) only warns: `et.session.create` then fails
/// and dialing hosts fall back to `etterminal`.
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
            // An account that loses `workspace.write` loses its shells.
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

/// Daemon shutdown: end every ET session's stream so remote clients see EOF
/// at once instead of after their recovery budget. Idempotent.
pub async fn shutdown(ctx: &Ctx) {
    #[cfg(all(feature = "et", unix))]
    if let Some(server) = ctx.services.get::<et_server::EtServer>() {
        let _ = tokio::task::spawn_blocking(move || server.shutdown(ET_SHUTDOWN)).await;
    }
    #[cfg(not(all(feature = "et", unix)))]
    let _ = ctx;
}
