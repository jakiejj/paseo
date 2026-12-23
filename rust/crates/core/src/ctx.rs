//! The daemon context handed to every crate.

use std::collections::HashMap;
use std::ops::Deref;
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::access::session_scope::{LiveScope, SessionScope};
use crate::auth::Auth;
use crate::changes::ChangeLog;
use crate::config::Config;
use crate::db::{Db, Migrations};
use crate::events::Events;
use crate::ids::new_id;
use crate::permissions::{Permission, PermissionSet};
use crate::registry::{Caller, ConnHandle, Registry, Req, SubReq, Subscription, permitted};
use crate::scope::Scopes;
use crate::services::Services;
use crate::{ApiError, ApiResult, internal};

/// Cluster routing (D11), installed by `paseo-cluster`. Without it every
/// call targeting another host fails with `unavailable`.
#[async_trait]
pub trait Router: Send + Sync {
    async fn call(
        &self,
        host: &str,
        caller: &Caller,
        method: &str,
        params: Value,
    ) -> ApiResult<Value>;
    async fn subscribe(
        &self,
        host: &str,
        caller: &Caller,
        topic: &str,
        params: Value,
        from: Option<u64>,
    ) -> ApiResult<Subscription>;
    /// Cluster id, when this host belongs to one.
    fn cluster_id(&self) -> Option<String>;
    /// The host id for `target`, a host id or a unique member name
    /// (`target` unchanged when it names no single member).
    fn resolve_host(&self, target: &str) -> String {
        target.to_string()
    }
}

/// Core's tables (W2): `changes`, `meta`, `tokens`, `attention`,
/// `project_trust`. Append steps; never edit a released one.
pub static MIGRATIONS: Migrations = Migrations {
    owner: "core",
    steps: &[
        // 1: the v3.0 baseline.
        |c| {
            crate::changes::create_schema(c)?;
            crate::auth::create_schema(c)?;
            crate::attention::create_schema(c)?;
            crate::project_config::create_schema(c)
        },
        // 2: accounts, and the owner on every client token.
        crate::auth::add_accounts,
        // 3: account grants (`permissions_json`, the owner's: all) and plugin data.
        crate::auth::add_account_permissions,
        // 4: invitations (`access.invitation.*`, redeemed by a hello).
        crate::access::invitations::create_schema,
        // 5: external identities (`access.account.upsert_external`).
        crate::access::add_external_identity,
    ],
};

/// This host's id (`hst_<16 hex>`), created on first use and kept in `meta`.
pub fn host_id(db: &Db) -> anyhow::Result<String> {
    use anyhow::Context as _;
    use rusqlite::OptionalExtension as _;
    db.migrate(&[&MIGRATIONS])?;
    db.with(|c| {
        let read = |c: &rusqlite::Connection| {
            c.query_row("SELECT v FROM meta WHERE k='host_id'", [], |r| {
                r.get::<_, String>(0)
            })
            .optional()
        };
        if let Some(id) = read(c)? {
            return Ok(id);
        }
        // Another process (the CLI, the daemon) may make it at the same
        // time: the first insert wins and every caller reads that one.
        c.execute(
            "INSERT OR IGNORE INTO meta (k, v) VALUES ('host_id', ?1)",
            [new_id("hst")],
        )?;
        read(c)?.context("the host id was not stored")
    })
}

pub struct CtxInner {
    pub config: Config,
    pub db: Db,
    pub changes: ChangeLog,
    pub auth: Auth,
    pub events: Events,
    pub services: Services,
    /// Agent-scope providers; see [`Ctx::allows_workspace`].
    pub scopes: Scopes,
    pub host_id: String,
    pub host_name: String,
    /// The version this host reports ([`Config::reported_version`]).
    pub version: String,
    /// Build stamp plus revision (or `version` for a release): the one string shown to people ([`protocol::version_label`]).
    pub version_label: String,
    pub cancel: CancellationToken,
    pub usage: crate::usage::Usage,
    pub(crate) ws_calls: crate::server::diagnostics::CallDiagnostics,
    registry: OnceLock<Arc<Registry>>,
    router: OnceLock<Arc<dyn Router>>,
    presence: Mutex<HashMap<String, usize>>,
    /// One-time browser login codes: code → what `/login` issues for it.
    pub(crate) web_codes: Mutex<HashMap<String, crate::server::WebCode>>,
    /// Addresses the HTTP server is bound to (`server::serve_on`), port 0 resolved.
    listening: Mutex<Vec<std::net::SocketAddr>>,
}

#[derive(Clone)]
pub struct Ctx(Arc<CtxInner>, Option<LiveScope>);

/// The scope under which a subscription or download token was opened.
#[derive(Default)]
pub struct ScopeWatch(Option<tokio::sync::watch::Receiver<Option<Arc<SessionScope>>>>);

impl ScopeWatch {
    pub fn invalidated(&self) -> bool {
        self.0.as_ref().is_some_and(|rx| rx.borrow().has_changed())
    }

    pub(crate) async fn changed(&mut self) {
        match &mut self.0 {
            Some(rx) => {
                let _ = rx.changed().await;
            }
            None => std::future::pending().await,
        }
    }
}

/// A [`Ctx`] that does not keep it alive: for a hook the context itself
/// holds, such as [`crate::auth::Auth::on_account_changed`].
#[derive(Clone)]
pub struct WeakCtx(std::sync::Weak<CtxInner>);

impl WeakCtx {
    pub fn upgrade(&self) -> Option<Ctx> {
        self.0.upgrade().map(|inner| Ctx(inner, None))
    }
}

impl Deref for Ctx {
    type Target = CtxInner;
    fn deref(&self) -> &CtxInner {
        &self.0
    }
}

impl Ctx {
    /// Bind dispatch to this socket's live ceiling. Clones see subsequent changes.
    pub fn for_connection(&self, connection: &crate::clients::ConnectionGuard) -> Self {
        Self(self.0.clone(), Some(connection.scope.clone()))
    }

    fn session_scope(&self) -> Option<Arc<SessionScope>> {
        self.1.as_ref().and_then(|scope| scope.borrow().clone())
    }

    pub fn has_session_scope(&self) -> bool {
        self.session_scope().is_some()
    }

    pub fn watch_session_scope(&self) -> ScopeWatch {
        ScopeWatch(self.1.as_ref().map(LiveScope::subscribe))
    }

    pub fn downgrade(&self) -> WeakCtx {
        WeakCtx(Arc::downgrade(&self.0))
    }

    /// Open the database in `config.home` and set up core tables.
    pub fn open(config: Config) -> anyhow::Result<Self> {
        let db = Db::open(&config.home.join("paseo.db"))?;
        Self::with_db(config, db)
    }

    pub fn with_db(config: Config, db: Db) -> anyhow::Result<Self> {
        let changes = ChangeLog::open(&db)?;
        let host_id = host_id(&db)?;
        let events = Events::default();
        let auth = Auth::open(&db, &host_id, events.clone())?;
        let host_name = config.host_name();
        let version = config.reported_version();
        let version_label = crate::protocol::version_label(
            &version,
            crate::protocol::BUILD_STAMP,
            crate::protocol::BUILD_REVISION,
        );
        let usage = crate::usage::Usage::open(&config.home);
        let ctx = Ctx(
            Arc::new(CtxInner {
                config,
                db,
                changes,
                auth,
                events,
                services: Services::default(),
                scopes: Scopes::default(),
                host_id,
                host_name,
                version,
                version_label,
                cancel: CancellationToken::new(),
                usage,
                ws_calls: Default::default(),
                registry: OnceLock::new(),
                router: OnceLock::new(),
                presence: Mutex::new(HashMap::new()),
                web_codes: Mutex::new(HashMap::new()),
                listening: Mutex::new(Vec::new()),
            }),
            None,
        );
        Ok(ctx)
    }

    /// A fresh registry with core's own methods already registered.
    pub fn new_registry(&self) -> Registry {
        let mut reg = Registry::default();
        crate::attention::register(&mut reg);
        crate::grants::register(&mut reg);
        crate::usage::register(&mut reg);
        crate::project_config::register(&mut reg);
        crate::server::register_core(&mut reg);
        reg
    }

    /// Freeze the registry once every crate has registered.
    pub fn install_registry(&self, reg: Registry) {
        let _ = self.registry.set(Arc::new(reg));
    }

    pub fn registry(&self) -> Arc<Registry> {
        self.registry.get().cloned().unwrap_or_default()
    }

    pub fn set_router(&self, router: Arc<dyn Router>) {
        let _ = self.router.set(router);
    }

    pub fn router(&self) -> Option<Arc<dyn Router>> {
        self.router.get().cloned()
    }

    /// The host id for `target`, a host id or name, the way cluster routing
    /// resolves it; outside a cluster this host's own name resolves to its
    /// id. Use before comparing a host parameter with [`Ctx::is_local_host`].
    pub fn resolve_host(&self, target: &str) -> String {
        if let Some(r) = self.router()
            && r.cluster_id().is_some()
        {
            return r.resolve_host(target);
        }
        if target == self.host_name {
            return self.host_id.clone();
        }
        target.to_string()
    }

    /// Call a method on `host` (`None` = this host), forwarding through the cluster when needed.
    pub async fn call(
        &self,
        caller: &Caller,
        host: Option<&str>,
        method: &str,
        params: Value,
    ) -> ApiResult<Value> {
        if self.is_local_host(host) {
            return self
                .call_local(caller.clone(), method, params, None, None)
                .await;
        }
        // Cluster forwards carry grants but cannot encode resource ceilings.
        if self.has_session_scope() {
            return Err(ApiError::forbidden(
                "Cannot forward a resource-scoped session",
            ));
        }
        let host = host.unwrap_or_default();
        match self.router() {
            Some(r) => {
                // The target host owns delivery. Remember the edge on the
                // caller's host too, including subscriptions created implicitly
                // by a routed create. A failed remote call creates no edge.
                let track = match caller {
                    Caller::Agent { host: home, .. }
                        if home == &self.host_id
                            && matches!(
                                method,
                                "agent.create"
                                    | "agent.subscription.add"
                                    | "agent.subscription.remove"
                            )
                            && self
                                .registry()
                                .methods
                                .contains_key("agent.subscription.track") =>
                    {
                        let bound = method == "agent.create" && params["detached"] != true;
                        let enabled = method != "agent.create"
                            || params["subscribe"].as_bool().unwrap_or(bound);
                        enabled.then(|| {
                            (
                                r.resolve_host(host),
                                bound,
                                params["id"].as_str().map(str::to_owned),
                            )
                        })
                    }
                    _ => None,
                };
                let result = r.call(host, caller, method, params).await?;
                if let Some((destination, bound, id)) = track
                    && destination != self.host_id
                    && let Some(target) = if method == "agent.create" {
                        result["id"].as_str()
                    } else {
                        id.as_deref()
                    }
                {
                    let edge = serde_json::json!({
                        "subscriber": caller.agent_ref(),
                        "target": crate::agent_ref(&destination, target),
                        "bound": bound,
                        "remove": method == "agent.subscription.remove"
                    });
                    if let Err(error) = self
                        .call_local(
                            Caller::Internal,
                            "agent.subscription.track",
                            edge,
                            None,
                            None,
                        )
                        .await
                    {
                        // Creation and local indexing are separate commits.
                        // Never encourage a retry that could duplicate a child.
                        tracing::warn!(%error, %destination, %target, "remote call succeeded but subscription tracking failed");
                    }
                }
                Ok(result)
            }
            None => Err(ApiError::unavailable(format!(
                "host {host} is not reachable (no cluster)"
            ))),
        }
    }

    /// Typed convenience over [`Ctx::call`] for daemon-internal use.
    pub async fn call_internal<R: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
    ) -> ApiResult<R> {
        let v = self.call(&Caller::Internal, None, method, params).await?;
        serde_json::from_value(v).map_err(internal)
    }

    /// Call a method registered on this host. `_op` is ignored: it was an
    /// idempotency key no handler read, kept in the signature until callers
    /// stop passing it (pass `None`).
    pub async fn call_local(
        &self,
        caller: Caller,
        method: &str,
        params: Value,
        conn: Option<ConnHandle>,
        _op: Option<String>,
    ) -> ApiResult<Value> {
        let reg = self.registry();
        let m = reg
            .methods
            .get(method)
            .ok_or_else(|| match reg.fenced(method) {
                Some(why) => ApiError::unavailable(format!("{method}: {why}")),
                None => ApiError::new(
                    paseo_protocol::code::UNKNOWN_METHOD,
                    format!("unknown method {method}"),
                ),
            })?;
        if !permitted(&caller, m.opts.perm) {
            return Err(ApiError::forbidden(format!(
                "{} may not call {method}",
                caller.name()
            )));
        }
        self.check_permission(&caller, m.opts.permission, method)
            .await?;
        let scope = self
            .session_scope()
            .filter(|_| !matches!(caller, Caller::Internal));
        if let Some(scope) = &scope {
            scope
                .check_call(self, method, m.opts.permission, &params)
                .await?;
        }
        // Cancel the Mac CI alert before dispatch: the holder can be busy or
        // stalled, and waiting for the prompt receipt can outlast the dialog.
        #[cfg(any(target_os = "macos", debug_assertions))]
        if matches!(
            method,
            "agent.create" | "agent.prompt" | "agent.steer" | "agent.queue_prompt"
        ) {
            let marker = self.config.home.join("update-countdown");
            if let Err(e) = std::fs::remove_file(marker)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!("cannot cancel the Mac update countdown: {e}");
            }
        }
        if !method.starts_with("usage.") {
            self.usage
                .bump(&format!("rpc:{}:{method}", caller.kind()), 1);
        }
        let mut result = (m.handler)(
            Req {
                ctx: self.clone(),
                caller,
                conn,
            },
            params,
        )
        .await?;
        if let Some(scope) = scope {
            scope.filter_result(self, method, &mut result).await?;
        }
        Ok(result)
    }

    pub async fn subscribe(
        &self,
        caller: &Caller,
        host: Option<&str>,
        topic: &str,
        params: Value,
        from: Option<u64>,
    ) -> ApiResult<Subscription> {
        if self.is_local_host(host) {
            return self
                .subscribe_local(caller.clone(), topic, params, from)
                .await;
        }
        // Cluster forwards carry grants but cannot encode resource ceilings.
        if self.has_session_scope() {
            return Err(ApiError::forbidden(
                "Cannot forward a resource-scoped session",
            ));
        }
        let host = host.unwrap_or_default();
        match self.router() {
            Some(r) => r.subscribe(host, caller, topic, params, from).await,
            None => Err(ApiError::unavailable(format!(
                "host {host} is not reachable (no cluster)"
            ))),
        }
    }

    pub async fn subscribe_local(
        &self,
        caller: Caller,
        topic: &str,
        params: Value,
        from: Option<u64>,
    ) -> ApiResult<Subscription> {
        let reg = self.registry();
        let t = reg
            .topics
            .get(topic)
            .ok_or_else(|| match reg.fenced(topic) {
                Some(why) => ApiError::unavailable(format!("{topic}: {why}")),
                None => ApiError::new(
                    paseo_protocol::code::UNKNOWN_METHOD,
                    format!("unknown topic {topic}"),
                ),
            })?;
        if !permitted(&caller, t.opts.perm) {
            return Err(ApiError::forbidden(format!(
                "{} may not subscribe to {topic}",
                caller.name()
            )));
        }
        self.check_permission(&caller, t.opts.permission, topic)
            .await?;
        if self.has_session_scope()
            && !matches!(caller, Caller::Internal)
            && !SessionScope::unrestricted(t.opts.permission)
        {
            return Err(ApiError::forbidden(format!(
                "Cannot observe {topic} within a session scope"
            )));
        }
        let mut sub = (t.handler)(SubReq {
            ctx: self.clone(),
            caller,
            params,
            from,
        })
        .await?;
        if let Some(key) = sub.watch.clone() {
            let guard = PresenceGuard::new(self.clone(), key);
            sub.events = sub
                .events
                .map(move |e| {
                    let _keep = &guard;
                    e
                })
                .boxed();
        }
        Ok(sub)
    }

    /// The permissions `caller` holds on this host ([`crate::permissions::authority`]):
    /// the grants it carries, narrowed to this host's copy of its account.
    pub async fn authority(&self, caller: &Caller) -> ApiResult<PermissionSet> {
        let account = match caller.grant_account() {
            Some(id) => self.auth.account_permissions(id).await.map_err(internal)?,
            None => None,
        };
        let held = crate::permissions::authority(caller, account)?;
        Ok(match self.session_scope() {
            Some(scope) if !matches!(caller, Caller::Internal) => {
                held.intersection(scope.ceiling())
            }
            _ => held,
        })
    }

    /// Refuse `caller` unless it holds `required` for method or topic `name`
    /// (`None`: every permission). The registry runs this before dispatch.
    pub async fn check_permission(
        &self,
        caller: &Caller,
        required: Option<Permission>,
        name: &str,
    ) -> ApiResult<()> {
        if matches!(caller, Caller::Internal | Caller::Peer { .. }) {
            return Ok(());
        }
        let held = self.authority(caller).await?;
        crate::permissions::check(caller, held, required, name)
    }

    /// The full agent-scope rule (see [`Caller`]) for a workspace on this host:
    /// non-agents always pass; an agent passes for its own workspace, or when a
    /// [`crate::scope::ScopeProvider`] says it owns `workspace_id`.
    pub async fn allows_workspace(&self, caller: &Caller, workspace_id: &str) -> bool {
        if !matches!(caller, Caller::Internal)
            && let Some(scope) = self.session_scope()
            && !scope.allows_workspace(self, workspace_id).await
        {
            return false;
        }
        if caller.allows_workspace(&self.host_id, workspace_id) {
            return true;
        }
        match caller.agent_ref() {
            Some(agent) => self.scopes.owns(&agent, workspace_id).await,
            None => false,
        }
    }

    /// [`Ctx::allows_workspace`] as a `forbidden` error.
    pub async fn check_workspace(&self, caller: &Caller, workspace_id: &str) -> ApiResult<()> {
        if self.allows_workspace(caller, workspace_id).await {
            Ok(())
        } else {
            Err(ApiError::forbidden(format!(
                "{} may not use workspace {workspace_id}",
                caller.name()
            )))
        }
    }

    /// Keep only the items whose workspace (on this host) `caller` may touch,
    /// by [`Ctx::allows_workspace`]. Unscoped clients keep everything. Each distinct
    /// workspace is checked once.
    pub async fn retain_in_scope<T>(
        &self,
        caller: &Caller,
        items: &mut Vec<T>,
        workspace_of: impl Fn(&T) -> &str,
    ) {
        if !caller.is_agent() && self.session_scope().is_none() {
            return;
        }
        let mut allowed: HashMap<String, bool> = HashMap::new();
        for item in items.iter() {
            let ws = workspace_of(item);
            if !allowed.contains_key(ws) {
                let ok = self.allows_workspace(caller, ws).await;
                allowed.insert(ws.to_string(), ok);
            }
        }
        items.retain(|i| allowed.get(workspace_of(i)).copied().unwrap_or(false));
    }

    /// Keep only the items inside this connection's session scope, whoever calls. For discovery
    /// lists, which show agents every workspace on the host.
    pub async fn retain_in_session<T>(
        &self,
        items: &mut Vec<T>,
        workspace_of: impl Fn(&T) -> &str,
    ) {
        let Some(scope) = self.session_scope() else {
            return;
        };
        let mut allowed: HashMap<String, bool> = HashMap::new();
        for item in items.iter() {
            let ws = workspace_of(item);
            if !allowed.contains_key(ws) {
                let ok = scope.allows_workspace(self, ws).await;
                allowed.insert(ws.to_string(), ok);
            }
        }
        items.retain(|i| allowed.get(workspace_of(i)).copied().unwrap_or(false));
    }

    /// Every capability this host advertises: the registered ones plus those
    /// from [`Registry::dynamic_capability`] callbacks (2s each, sorted, deduped).
    pub async fn capabilities(&self) -> Vec<String> {
        let reg = self.registry();
        let mut caps = reg.capabilities.clone();
        for f in &reg.capability_fns {
            if let Ok(more) =
                tokio::time::timeout(std::time::Duration::from_secs(2), f(self.clone())).await
            {
                caps.extend(more);
            }
        }
        caps.sort();
        caps.dedup();
        caps
    }

    /// Record an address the HTTP server listens on.
    pub(crate) fn add_listening(&self, addr: std::net::SocketAddr) {
        crate::lock(&self.listening).push(addr);
    }

    /// `http://<loopback>:<port><path>` reaching this daemon from the same
    /// machine: a loopback listen address, else a wildcard one (`0.0.0.0`,
    /// `::`) through `127.0.0.1` / `[::1]`. `None` before the server binds,
    /// or when it only listens on other interfaces.
    pub fn loopback_url(&self, path: &str) -> Option<String> {
        Some(format!("http://{}{path}", self.loopback_addr()?))
    }

    fn loopback_addr(&self) -> Option<std::net::SocketAddr> {
        let addrs = crate::lock(&self.listening).clone();
        addrs
            .iter()
            .find(|a| a.ip().is_loopback())
            .copied()
            .or_else(|| {
                addrs.iter().find(|a| a.ip().is_unspecified()).map(|a| {
                    let ip: std::net::IpAddr = if a.is_ipv4() {
                        std::net::Ipv4Addr::LOCALHOST.into()
                    } else {
                        std::net::Ipv6Addr::LOCALHOST.into()
                    };
                    std::net::SocketAddr::new(ip, a.port())
                })
            })
    }

    /// An address this daemon's HTTP server answers on from the same
    /// machine: [`Ctx::loopback_url`]'s, else the first one it listens on.
    /// `None` before the server binds.
    pub fn self_addr(&self) -> Option<std::net::SocketAddr> {
        self.loopback_addr()
            .or_else(|| crate::lock(&self.listening).first().copied())
    }

    /// True while some client has an open subscription watching `key` (an agent id).
    pub fn is_watched(&self, key: &str) -> bool {
        crate::lock(&self.presence).get(key).copied().unwrap_or(0) > 0
    }
}

struct PresenceGuard {
    ctx: Ctx,
    key: String,
}

impl PresenceGuard {
    fn new(ctx: Ctx, key: String) -> Self {
        *crate::lock(&ctx.presence).entry(key.clone()).or_default() += 1;
        Self { ctx, key }
    }
}

impl Drop for PresenceGuard {
    fn drop(&mut self) {
        let mut m = crate::lock(&self.ctx.presence);
        if let Some(n) = m.get_mut(&self.key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                m.remove(&self.key);
            }
        }
    }
}
