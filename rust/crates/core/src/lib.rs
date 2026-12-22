//! Daemon runtime shared by every feature crate.
//!
//! A feature crate exposes `pub async fn init(ctx: &Ctx, reg: &mut Registry) -> anyhow::Result<()>`:
//! it creates its tables, registers methods and topics, and stores any service
//! other crates need in `ctx.services`. Crates never depend on each other.

pub mod access;
pub mod agent_api;
pub mod attention;
pub mod auth;
pub mod changes;
pub mod client;
pub mod clients;
pub mod config;
pub mod ctx;
pub mod db;
pub mod discovery;
pub mod events;
pub mod fsutil;
pub mod grants;
pub mod hooks;
pub mod ids;
pub mod origin;
pub mod permissions;
mod progress;
pub mod project_config;
pub mod registry;
pub mod scope;
pub mod secrets;
pub mod server;
pub mod services;
pub mod usage;

pub use changes::{broadcast_events, channel_events};
pub use ctx::{Ctx, Router, WeakCtx};
pub use paseo_protocol as protocol;
pub use paseo_protocol::ApiError;
pub use permissions::{Permission, PermissionSet};
pub use registry::{
    Caller, ConnHandle, Done, Empty, EventSink, Method, MethodOpts, Perm, Registry, Req, SubEvent,
    SubReq, Subscription, Topic, agent_ref,
};
pub use scope::{ScopeProvider, Scopes};

pub type ApiResult<T> = Result<T, ApiError>;

/// Turn any error into an internal API error, logging it.
pub fn internal(e: impl std::fmt::Display) -> ApiError {
    tracing::warn!("internal error: {e}");
    ApiError::internal(e.to_string())
}

/// Lock a std mutex, ignoring poisoning: a panic elsewhere must not wedge the
/// daemon, and every guarded value here stays valid between statements.
pub fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
