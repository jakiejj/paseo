//! One method registry (D2). Every method and topic is registered here once;
//! the WebSocket server, the CLI (`paseo call`), the MCP endpoint and generated
//! TypeScript all read it.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::permissions::{Permission, PermissionSet};
use crate::{ApiError, ApiResult, Ctx};

/// Who is calling (D6).
///
/// # Agent scope
///
/// An agent caller may touch a workspace on host H when any of these holds:
///
/// 1. it is the agent's own workspace (`host == H` and the same workspace id),
///    which [`Caller::allows_workspace`] checks without I/O;
/// 2. a [`crate::scope::ScopeProvider`] on H says the agent owns it: a workspace
///    the agent created (`created_by`, kept by `paseo-workspaces`) or one that
///    holds an agent descended from it (`parent` chain, kept by `paseo-agents`;
///    the chain is followed through other hosts with `agent.get` on each).
///    Agents are named host-qualified, `<host>/<agent id>` ([`Caller::agent_ref`]).
///
/// Handlers on H check the full rule with [`Ctx::allows_workspace`] /
/// [`Ctx::check_workspace`]. `paseo-agents` adds a narrower rule: an agent may
/// cancel, rename, archive, unarchive or delete only its own descendants, not
/// siblings or parents sharing a workspace. It may also archive itself, and
/// cancel or archive any agent the user asked it to. Discovery, creation, reading and
/// prompting skip both rules, as in TS: any agent may list workspaces and
/// agents, create either in any project or workspace (a child records
/// `parent = caller.agent_ref()`, so rule 2 then covers that workspace), and
/// get, wait on, read the timeline of, prompt or steer any agent
/// (`paseo_agents::api::open`). This is a guardrail against a
/// confused agent, not a security boundary.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Caller {
    /// A device with a client token: what its account's permissions allow
    /// ([`crate::permissions`]).
    Client {
        name: String,
        /// The account the token belongs to ([`crate::auth::OWNER_ACCOUNT`] until
        /// accounts can be created). Absent from callers older builds sent.
        #[serde(default = "crate::auth::owner_account")]
        account_id: String,
        /// What the caller may do, as the host that verified its token found
        /// it: the account's grants within any ceiling on the token. Travels
        /// with forwarded calls; the host that runs one narrows it to its own
        /// copy of the account ([`crate::permissions::effective_grants`]).
        /// `None` only from builds older than routed authority (and callers
        /// the daemon builds for itself), which the cluster admits as the
        /// owner only while no other account exists.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grants: Option<PermissionSet>,
    },
    /// An agent's own token: scoped to its workspace and its children (see above).
    Agent {
        name: String,
        agent_id: String,
        workspace_id: String,
        /// The host that issued the token, where the agent runs.
        host: String,
        /// The account of whoever started the agent: the prompt's for
        /// `agent.create`, the parent's for a child, the creator's for a
        /// schedule or heartbeat. `None` on tokens issued before Phase 2,
        /// which act for [`crate::auth::OWNER_ACCOUNT`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_id: Option<String>,
        /// As on [`Caller::Client`]; the agent preset bounds it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grants: Option<PermissionSet>,
    },
    /// Another cluster host speaking over a link (a `link:<host>` token). Trusted
    /// like the daemon itself: satisfies every [`Perm`], including `Internal`.
    Peer { host: String },
    /// The daemon itself (cross-crate calls, startup tasks).
    Internal,
}

impl Caller {
    /// A device on the owner's account, holding everything.
    pub fn client(name: impl Into<String>) -> Self {
        Caller::Client {
            name: name.into(),
            account_id: crate::auth::OWNER_ACCOUNT.into(),
            grants: Some(PermissionSet::ALL),
        }
    }

    /// The account whose grants bound this caller on any host: a client's
    /// own, or the account that started an agent. `None` for peers and the
    /// daemon.
    pub fn grant_account(&self) -> Option<&str> {
        match self {
            Caller::Client { account_id, .. } => Some(account_id),
            // COMPAT(agent-token-account): added in the routed authority
            // change, remove after 2027-06-01. Agent tokens issued before
            // Phase 2 record no account; every account was `owner` then.
            Caller::Agent { account_id, .. } => {
                Some(account_id.as_deref().unwrap_or(crate::auth::OWNER_ACCOUNT))
            }
            Caller::Peer { .. } | Caller::Internal => None,
        }
    }

    /// The grants a client or agent caller carries ([`Caller::Client`]).
    pub fn grants(&self) -> Option<PermissionSet> {
        match self {
            Caller::Client { grants, .. } | Caller::Agent { grants, .. } => *grants,
            Caller::Peer { .. } | Caller::Internal => None,
        }
    }

    /// This caller carrying `grants` instead of what it had; peers and the
    /// daemon carry none.
    pub fn with_grants(mut self, set: Option<PermissionSet>) -> Self {
        if let Caller::Client { grants, .. } | Caller::Agent { grants, .. } = &mut self {
            *grants = set;
        }
        self
    }

    /// The account a client caller acts for; `None` for agents, peers and the daemon.
    pub fn account_id(&self) -> Option<&str> {
        match self {
            Caller::Client { account_id, .. } => Some(account_id),
            _ => None,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Caller::Client { name, .. } | Caller::Agent { name, .. } => name,
            Caller::Peer { host } => host,
            Caller::Internal => "daemon",
        }
    }
    /// `client`, `agent`, `peer` or `internal`, for logs.
    pub fn kind(&self) -> &'static str {
        match self {
            Caller::Client { .. } => "client",
            Caller::Agent { .. } => "agent",
            Caller::Peer { .. } => "peer",
            Caller::Internal => "internal",
        }
    }
    pub fn is_agent(&self) -> bool {
        matches!(self, Caller::Agent { .. })
    }
    /// Host-qualified agent id, `<host>/<agent id>`, for agent callers. Record
    /// this as `parent` / `created_by` so scope checks work across hosts.
    pub fn agent_ref(&self) -> Option<String> {
        match self {
            Caller::Agent { agent_id, host, .. } => Some(agent_ref(host, agent_id)),
            _ => None,
        }
    }
    /// Fast, local part of the agent-scope rule: true for non-agents and for
    /// the agent's own workspace. Use [`Ctx::allows_workspace`] for the full
    /// rule (children and created workspaces).
    pub fn allows_workspace(&self, host: &str, workspace_id: &str) -> bool {
        match self {
            Caller::Agent {
                workspace_id: w,
                host: h,
                ..
            } => w == workspace_id && h == host,
            _ => true,
        }
    }
}

/// `<host>/<agent id>`: how an agent is named across the cluster.
pub fn agent_ref(host: &str, agent_id: &str) -> String {
    format!("{host}/{agent_id}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Perm {
    /// Client tokens only.
    Client,
    /// Client and agent tokens; the handler checks scope with `Caller::allows_workspace`.
    Agent,
    /// Daemon-internal only (cross-crate calls, cluster plumbing).
    Internal,
}

#[derive(Debug, Clone)]
pub struct MethodOpts {
    pub perm: Perm,
    /// What a client or agent needs to call this ([`MethodOpts::permission`]).
    /// Unset on `internal` methods; anywhere else it means every permission,
    /// and `every_reachable_method_declares_a_permission` in paseo-daemon fails.
    pub permission: Option<Permission>,
    /// One-line description. Set `mcp: true` to expose the method as an MCP tool to agents.
    pub doc: &'static str,
    pub mcp: bool,
    /// Calls on one connection run one after another, in the order they arrived (terminal keys).
    pub ordered: bool,
}

impl MethodOpts {
    pub fn client(doc: &'static str) -> Self {
        Self {
            perm: Perm::Client,
            permission: None,
            doc,
            mcp: false,
            ordered: false,
        }
    }
    pub fn agent(doc: &'static str) -> Self {
        Self {
            perm: Perm::Agent,
            permission: None,
            doc,
            mcp: false,
            ordered: false,
        }
    }
    pub fn internal(doc: &'static str) -> Self {
        Self {
            perm: Perm::Internal,
            permission: None,
            doc,
            mcp: false,
            ordered: false,
        }
    }
    /// The permission a caller needs (docs/permissions.md). Classify a method
    /// by its TS equivalent's permission (`authorization/operation-permissions.ts`);
    /// a topic takes its read method's.
    pub fn permission(mut self, permission: Permission) -> Self {
        self.permission = Some(permission);
        self
    }
    pub fn mcp(mut self) -> Self {
        self.mcp = true;
        self
    }
    pub fn ordered(mut self) -> Self {
        self.ordered = true;
        self
    }
}

/// Per-connection handle for byte uploads (dictation audio, file uploads), and for events on
/// the call it was handed to.
#[derive(Clone, Default)]
pub struct ConnHandle {
    inner: Arc<Mutex<ConnUploads>>,
    events: Option<CallEvents>,
}

/// Sends `{id, event, data}` frames for one call. The send waits for room in the connection's
/// queue, so events land before the call's reply.
pub type EventSink = Arc<dyn Fn(String, Value) -> BoxFuture<'static, ()> + Send + Sync>;

#[derive(Clone)]
struct CallEvents {
    sink: EventSink,
}

#[derive(Default)]
struct ConnUploads {
    next: u16,
    uploads: HashMap<u16, mpsc::Sender<Bytes>>,
}

impl ConnHandle {
    pub fn same_connection(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// This handle, for a call whose events go to `sink`.
    pub fn for_call(&self, sink: EventSink) -> Self {
        Self {
            inner: self.inner.clone(),
            events: Some(CallEvents { sink }),
        }
    }

    /// Allocate an upload channel. The client sends binary frames on it and a
    /// frame with the END flag last; the receiver then closes. It also closes
    /// when the connection drops, and the uploader cannot finish on another
    /// connection, so a closed receiver means "no more bytes" either way.
    pub fn open_upload(&self) -> (u16, mpsc::Receiver<Bytes>) {
        let (tx, rx) = mpsc::channel(256);
        let mut g = crate::lock(&self.inner);
        // Skip channels still in use. Uploads come from calls (64 in flight
        // per connection), so the 32k upload channels cannot all be live.
        g.uploads.retain(|_, tx| !tx.is_closed());
        let mut ch = g.next;
        for _ in 0..0x8000 {
            ch = ch.wrapping_add(1).max(0x8000);
            if !g.uploads.contains_key(&ch) {
                break;
            }
        }
        g.next = ch;
        g.uploads.insert(ch, tx);
        (ch, rx)
    }

    /// The sender for an open upload. An upload whose receiver was dropped
    /// (the handler gave up) counts as ended and is removed.
    pub(crate) fn upload_sender(&self, ch: u16) -> Option<mpsc::Sender<Bytes>> {
        let mut g = crate::lock(&self.inner);
        match g.uploads.get(&ch) {
            Some(tx) if !tx.is_closed() => Some(tx.clone()),
            Some(_) => {
                g.uploads.remove(&ch);
                None
            }
            None => None,
        }
    }

    /// Whether `ch` is an upload that can still take bytes.
    pub(crate) fn upload_open(&self, ch: u16) -> bool {
        self.upload_sender(ch).is_some()
    }

    pub(crate) fn end_upload(&self, ch: u16) {
        crate::lock(&self.inner).uploads.remove(&ch);
    }

    /// Connection closed: every open upload's receiver ends without an END frame.
    pub(crate) fn close_all(&self) {
        crate::lock(&self.inner).uploads.clear();
    }
}

pub struct Req {
    pub ctx: Ctx,
    pub caller: Caller,
    /// Present when the call arrived over a WebSocket connection on this host.
    pub conn: Option<ConnHandle>,
}

impl Req {
    /// Send an event on this call (`{id, event, data}`) ahead of its reply. A no-op when the
    /// call did not come over a connection on this host (internal calls, forwarded calls).
    pub async fn emit(&self, event: &str, data: Value) {
        if let Some(ev) = self.conn.as_ref().and_then(|c| c.events.as_ref()) {
            (ev.sink)(event.to_string(), data).await;
        }
    }
}

/// Result for mutations with nothing better to return: `{ok: true}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Done {
    pub ok: bool,
}

impl Done {
    pub fn ok() -> Self {
        Self { ok: true }
    }
}

/// Params for methods that take none: accepts `{}` and `null`, ignores extra
/// fields. Also the result `{}` where a method documents one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Empty {}

pub struct SubReq {
    pub ctx: Ctx,
    pub caller: Caller,
    pub params: Value,
    pub from: Option<u64>,
}

pub enum SubEvent {
    Delta {
        seq: u64,
        delta: Value,
    },
    /// Raw bytes for binary subscriptions (terminal output).
    Bytes(Bytes),
    /// The subscriber fell behind; it must resubscribe without `from`.
    Resync,
    Closed(ApiError),
}

pub struct Subscription {
    pub snapshot: Option<Value>,
    pub seq: u64,
    /// Bytes events go on a binary channel.
    pub binary: bool,
    /// Presence key (e.g. an agent id): while this subscription is open,
    /// `ctx.is_watched(key)` is true. Used to skip notifications.
    pub watch: Option<String>,
    pub events: BoxStream<'static, SubEvent>,
}

pub type MethodFn = Arc<dyn Fn(Req, Value) -> BoxFuture<'static, ApiResult<Value>> + Send + Sync>;
pub type TopicFn = Arc<dyn Fn(SubReq) -> BoxFuture<'static, ApiResult<Subscription>> + Send + Sync>;
/// Computes extra capabilities at `hello` / `host.info` time.
pub type CapabilityFn = Arc<dyn Fn(Ctx) -> BoxFuture<'static, Vec<String>> + Send + Sync>;

#[derive(Clone)]
pub struct Method {
    pub name: String,
    pub opts: MethodOpts,
    pub params_schema: Value,
    pub result_schema: Value,
    pub handler: MethodFn,
}

#[derive(Clone)]
pub struct Topic {
    pub name: String,
    pub opts: MethodOpts,
    pub params_schema: Value,
    /// Schema of the subscribe answer's `snapshot`, set with
    /// [`Registry::topic_events`]; `Null` when not declared.
    pub snapshot_schema: Value,
    /// Schema of one live `delta`, set with [`Registry::topic_events`];
    /// `Null` when not declared.
    pub delta_schema: Value,
    pub handler: TopicFn,
}

#[derive(Default)]
pub struct Registry {
    pub methods: BTreeMap<String, Method>,
    pub topics: BTreeMap<String, Topic>,
    pub routes: Vec<axum::Router<()>>,
    /// Capabilities this host has by itself (compiled in and configured).
    pub capabilities: Vec<String>,
    /// Callbacks adding capabilities that depend on other state, e.g.
    /// `dictation` through another cluster host. See [`Ctx::capabilities`].
    pub capability_fns: Vec<CapabilityFn>,
    /// Name prefixes served elsewhere, with why ([`Registry::fence`]).
    pub fences: Vec<(String, String)>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct MethodInfo {
    pub name: String,
    pub kind: String,
    pub perm: String,
    pub doc: String,
    pub mcp: bool,
    pub params: Value,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub result: Value,
}

/// Schema of what the daemon accepts (params): the deserialize contract,
/// where `#[serde(default)]` and `Option` fields are optional.
fn schema_of<T: JsonSchema>() -> Value {
    serde_json::to_value(schemars::schema_for!(T)).unwrap_or(Value::Null)
}

/// Schema of what the daemon sends (results, topic snapshots and deltas):
/// the serialize contract, where a field is optional only if serde may skip
/// it (`skip_serializing_if`), and an `Option` without it is `T | null`.
fn output_schema_of<T: JsonSchema>() -> Value {
    let generator = schemars::generate::SchemaSettings::default()
        .for_serialize()
        .into_generator();
    serde_json::to_value(generator.into_root_schema_for::<T>()).unwrap_or(Value::Null)
}

/// API.md: results are objects. A schema with a scalar `type` (integer,
/// string, bool, null) breaks that. Arrays (list results), untyped schemas
/// (`Value`) and enums are allowed.
fn result_is_object(schema: &Value) -> bool {
    !matches!(
        schema.get("type").and_then(Value::as_str),
        Some("integer" | "number" | "string" | "boolean" | "null")
    )
}

/// D1 naming: lowercase dotted segments of `[a-z][a-z0-9_]*`. Methods are
/// `noun.verb` (two or more segments, e.g. `agent.timeline.page`); topics
/// may be a bare noun (`agents`).
pub fn valid_name(name: &str, min_segments: usize) -> bool {
    let segs: Vec<&str> = name.split('.').collect();
    segs.len() >= min_segments
        && segs.iter().all(|s| {
            s.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
}

impl Registry {
    /// Register a typed method. Params are deserialized from JSON (`null` → `{}`).
    pub fn method<P, R, F, Fut>(&mut self, name: &str, opts: MethodOpts, f: F)
    where
        P: DeserializeOwned + JsonSchema + Send + 'static,
        R: Serialize + JsonSchema + 'static,
        F: Fn(Req, P) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ApiResult<R>> + Send + 'static,
    {
        debug_assert!(valid_name(name, 2), "method name {name:?} is not noun.verb");
        let f = Arc::new(f);
        let handler: MethodFn = Arc::new(move |req, params| {
            let params = if params.is_null() {
                Value::Object(Default::default())
            } else {
                params
            };
            match serde_json::from_value::<P>(params) {
                Ok(p) => {
                    let fut = f(req, p);
                    async move {
                        let r = fut.await?;
                        serde_json::to_value(r).map_err(|e| ApiError::internal(e.to_string()))
                    }
                    .boxed()
                }
                Err(e) => futures::future::ready(Err(ApiError::bad_request(e.to_string()))).boxed(),
            }
        });
        let result_schema = output_schema_of::<R>();
        if !result_is_object(&result_schema) {
            tracing::warn!("method {name} returns a non-object result; results must be objects");
        }
        let m = Method {
            name: name.into(),
            opts,
            params_schema: schema_of::<P>(),
            result_schema,
            handler,
        };
        if self.methods.insert(name.into(), m).is_some() {
            tracing::warn!("method {name} registered twice");
        }
    }

    /// Register a topic. The handler returns the snapshot and the event stream.
    pub fn topic<P, F, Fut>(&mut self, name: &str, opts: MethodOpts, f: F)
    where
        P: JsonSchema,
        F: Fn(SubReq) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ApiResult<Subscription>> + Send + 'static,
    {
        debug_assert!(
            valid_name(name, 1),
            "topic name {name:?} is not dotted lowercase"
        );
        let handler: TopicFn = Arc::new(move |req| f(req).boxed());
        self.topics.insert(
            name.into(),
            Topic {
                name: name.into(),
                opts,
                params_schema: schema_of::<P>(),
                snapshot_schema: Value::Null,
                delta_schema: Value::Null,
                handler,
            },
        );
    }

    /// Declare the snapshot and delta types of a registered topic, for the
    /// generated TypeScript client (`paseo-codegen ts`). Call it right after
    /// [`Registry::topic`]. Topics without it get `unknown` there.
    pub fn topic_events<S: JsonSchema, D: JsonSchema>(&mut self, name: &str) {
        match self.topics.get_mut(name) {
            Some(t) => {
                t.snapshot_schema = output_schema_of::<S>();
                t.delta_schema = output_schema_of::<D>();
            }
            None => tracing::warn!("topic_events for unregistered topic {name}"),
        }
    }

    /// Extra HTTP routes (MCP endpoint, web UI login).
    pub fn http(&mut self, router: axum::Router<()>) {
        self.routes.push(router);
    }

    /// Answer every method and topic under `prefix` that nothing registered
    /// with an `unavailable` error saying `why`, instead of "unknown
    /// method": the host has the feature, but serves it elsewhere or not now.
    pub fn fence(&mut self, prefix: &str, why: &str) {
        self.fences.push((prefix.into(), why.into()));
    }

    /// Why `name` is fenced, when it is ([`Registry::fence`]).
    pub fn fenced(&self, name: &str) -> Option<&str> {
        self.fences
            .iter()
            .find(|(prefix, _)| name.starts_with(prefix.as_str()))
            .map(|(_, why)| why.as_str())
    }

    /// Advertise a capability in `welcome` (e.g. `dictation`).
    pub fn capability(&mut self, cap: &str) {
        self.capabilities.push(cap.into());
    }

    /// Advertise capabilities computed per `hello` / `host.info`. The callback
    /// gets 2s; it must not ask other hosts for their full capability list
    /// (two hosts would ask each other forever). Read their `own_capabilities`
    /// from `host.info`, or cache.
    pub fn dynamic_capability<F, Fut>(&mut self, f: F)
    where
        F: Fn(Ctx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Vec<String>> + Send + 'static,
    {
        self.capability_fns
            .push(Arc::new(move |ctx| f(ctx).boxed()));
    }

    /// Methods whose result schema is a bare scalar (should be none).
    pub fn scalar_results(&self) -> Vec<&str> {
        self.methods
            .values()
            .filter(|m| !result_is_object(&m.result_schema))
            .map(|m| m.name.as_str())
            .collect()
    }

    pub fn describe(&self) -> Vec<MethodInfo> {
        let perm = |p: Perm| format!("{p:?}").to_lowercase();
        let mut out: Vec<MethodInfo> = self
            .methods
            .values()
            .map(|m| MethodInfo {
                name: m.name.clone(),
                kind: "call".into(),
                perm: perm(m.opts.perm),
                doc: m.opts.doc.into(),
                mcp: m.opts.mcp,
                params: m.params_schema.clone(),
                result: m.result_schema.clone(),
            })
            .collect();
        out.extend(self.topics.values().map(|t| MethodInfo {
            name: t.name.clone(),
            kind: "sub".into(),
            perm: perm(t.opts.perm),
            doc: t.opts.doc.into(),
            mcp: false,
            params: t.params_schema.clone(),
            result: Value::Null,
        }));
        out
    }
}

/// Check a caller against a permission level.
pub fn permitted(caller: &Caller, perm: Perm) -> bool {
    matches!(
        (caller, perm),
        (Caller::Internal | Caller::Peer { .. }, _)
            | (Caller::Client { .. }, Perm::Client | Perm::Agent)
            | (Caller::Agent { .. }, Perm::Agent)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_channels_skip_live_ones_on_wrap() {
        let conn = ConnHandle::default();
        let (live, _keep) = conn.open_upload();
        // Go round the whole channel space; the live upload keeps its channel.
        for _ in 0..0x8000 {
            let (ch, rx) = conn.open_upload();
            assert_ne!(ch, live);
            drop(rx);
        }
        assert!(conn.upload_open(live));
    }

    #[test]
    fn scalar_results_are_flagged() {
        let mut reg = Registry::default();
        reg.method("a.ok", MethodOpts::client(""), |_r: Req, _p: Empty| async {
            Ok(Done::ok())
        });
        reg.method(
            "a.list",
            MethodOpts::client(""),
            |_r: Req, _p: Empty| async { Ok(Vec::<String>::new()) },
        );
        reg.method(
            "a.count",
            MethodOpts::client(""),
            |_r: Req, _p: Empty| async { Ok(3usize) },
        );
        assert_eq!(reg.scalar_results(), vec!["a.count"]);
    }

    #[test]
    fn names_follow_d1() {
        for ok in [
            "agent.create",
            "agent.timeline.page",
            "file.download_token",
            "a2.b",
        ] {
            assert!(valid_name(ok, 2), "{ok}");
        }
        for bad in [
            "agent",
            "Agent.create",
            "agent/create",
            "agent..x",
            "agent.",
            "agent.2x",
            "agent-x.y",
        ] {
            assert!(!valid_name(bad, 2), "{bad}");
        }
        assert!(valid_name("agents", 1) && !valid_name("", 1));
    }

    #[test]
    fn empty_and_done_shapes() -> serde_json::Result<()> {
        assert_eq!(
            serde_json::to_value(Done::ok())?,
            serde_json::json!({"ok": true})
        );
        assert_eq!(serde_json::to_value(Empty {})?, serde_json::json!({}));
        let _: Empty = serde_json::from_value(serde_json::json!({"x": 1}))?;
        Ok(())
    }
}
