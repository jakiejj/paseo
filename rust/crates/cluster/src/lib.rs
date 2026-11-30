//! Cluster membership, links, hop routing and token replication (D11). Method names: API.md.
//!
//! - **Shared state** is only the cluster record: the cluster itself, members,
//!   links and client tokens ([`state`]). Each entry merges on its own (newer
//!   write wins; member and token removals are permanent tombstones, links can
//!   be re-added) and changes flood over links. Replication sits behind
//!   [`log::ClusterLog`] so Raft can replace it.
//! - **Links**: each host keeps a [`paseo_core::client::Client`] connection to
//!   every linked neighbour, authenticated with the cluster-replicated client
//!   token `link:<its host id>` (core verifies it as `Caller::Peer`), and
//!   reconnects with backoff, or at once when the neighbour's own half of the
//!   link syncs with this host. A link is up only after a full anti-entropy
//!   exchange, which repeats every 5 minutes; a failed exchange or flood
//!   redials. Links to a host running a different build are refused and the
//!   reason shows in `host.list`.
//! - **Joining**: `cluster.invite` stores a hashed one-time invite secret on
//!   this host (24h) and packs it with the cluster id and this host's address
//!   into a join code. `cluster.join` on the new host posts it to
//!   `POST /cluster/accept`, which checks everything, spends the invite
//!   atomically, mints the newcomer's link token, adds it as a member linked
//!   to the inviter and returns the whole record. The invite is never a token.
//! - **Leaving**: `cluster.leave` has a neighbour record this host's removal,
//!   then forgets the cluster locally, so the host can create or join again.
//! - **Routing**: calls and subscriptions for another host go hop by hop along
//!   the BFS shortest path (hop limit 8) over links that are up through
//!   `cluster.forward`. A host knows its own links; for the others, each host
//!   gossips which neighbours it is connected to (`cluster.link_state`, not
//!   part of the record) and a link counts only while both ends report it.
//!   A forwarded call carries the original caller so agent scopes still apply
//!   on the target host. The daemon itself travels as `Peer { host }`; a
//!   forwarded `Internal` is refused.
//! - **Removal**: a host that sees itself removed forgets the cluster as
//!   `cluster.leave` does.
//!
//! **Transport.** Addresses are WebSocket URLs (`ws://host:port`, `/ws` is
//! appended). Nothing here is ET-specific: to link over Eternal Terminal, keep
//! the daemon on loopback and forward a local port with `et -t <local>:<remote>
//! user@host`, then use `ws://127.0.0.1:<local>` as that member's address. Both
//! ends of a link dial each other, so each must be able to reach the other's
//! address (forward in both directions, or set `[cluster] address` per host).

pub mod api;
pub mod code;
pub mod log;
pub mod runtime;
pub mod state;

use paseo_core::{Ctx, Registry};

pub use log::{ClusterLog, Committed, ProposeError};
pub use runtime::{Cluster, HostStatus};
pub use state::{ClusterCmd, ClusterState};

/// Create tables, register methods and topics, store services.
pub async fn init(ctx: &Ctx, reg: &mut Registry) -> anyhow::Result<()> {
    let cluster = Cluster::new(ctx)?;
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
    }
    Ok(())
}
