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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Caller {
    Client {
        name: String,
        #[serde(default = "crate::auth::owner_account")]
        account_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grants: Option<PermissionSet>,
    },
    Agent {
        name: String,
        agent_id: String,
        workspace_id: String,
        host: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grants: Option<PermissionSet>,
    },
    Peer {
        host: String,
    },
    Internal,
}

impl Caller {
    pub fn client(name: impl Into<String>) -> Self {
        Caller::Client {
            name: name.into(),
            account_id: crate::auth::OWNER_ACCOUNT.into(),
            grants: Some(PermissionSet::ALL),
        }
    }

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

    pub fn grants(&self) -> Option<PermissionSet> {
        match self {
            Caller::Client { grants, .. } | Caller::Agent { grants, .. } => *grants,
            Caller::Peer { .. } | Caller::Internal => None,
        }
    }

    pub fn with_grants(mut self, set: Option<PermissionSet>) -> Self {
        if let Caller::Client { grants, .. } | Caller::Agent { grants, .. } = &mut self {
            *grants = set;
        }
        self
    }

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
    pub fn agent_ref(&self) -> Option<String> {
        match self {
            Caller::Agent { agent_id, host, .. } => Some(agent_ref(host, agent_id)),
            _ => None,
        }
    }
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

pub fn agent_ref(host: &str, agent_id: &str) -> String {
    format!("{host}/{agent_id}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Perm {
    Client,
    Agent,
    Internal,
}

#[derive(Debug, Clone)]
pub struct MethodOpts {
    pub perm: Perm,
    pub permission: Option<Permission>,
    pub doc: &'static str,
    pub mcp: bool,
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

#[derive(Clone, Default)]
pub struct ConnHandle {
    inner: Arc<Mutex<ConnUploads>>,
    events: Option<CallEvents>,
}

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

    pub fn for_call(&self, sink: EventSink) -> Self {
        Self {
            inner: self.inner.clone(),
            events: Some(CallEvents { sink }),
        }
    }

    pub fn open_upload(&self) -> (u16, mpsc::Receiver<Bytes>) {
        let (tx, rx) = mpsc::channel(256);
        let mut g = crate::lock(&self.inner);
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

    pub(crate) fn upload_open(&self, ch: u16) -> bool {
        self.upload_sender(ch).is_some()
    }

    pub(crate) fn end_upload(&self, ch: u16) {
        crate::lock(&self.inner).uploads.remove(&ch);
    }

    pub(crate) fn close_all(&self) {
        crate::lock(&self.inner).uploads.clear();
    }
}

pub struct Req {
    pub ctx: Ctx,
    pub caller: Caller,
    pub conn: Option<ConnHandle>,
}

impl Req {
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
    Delta { seq: u64, delta: Value },
    Bytes(Bytes),
    Resync,
    Closed(ApiError),
}

pub struct Subscription {
    pub snapshot: Option<Value>,
    pub seq: u64,
    pub binary: bool,
    pub watch: Option<String>,
    pub events: BoxStream<'static, SubEvent>,
}

pub type MethodFn = Arc<dyn Fn(Req, Value) -> BoxFuture<'static, ApiResult<Value>> + Send + Sync>;
pub type TopicFn = Arc<dyn Fn(SubReq) -> BoxFuture<'static, ApiResult<Subscription>> + Send + Sync>;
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
    pub snapshot_schema: Value,
    pub delta_schema: Value,
    pub handler: TopicFn,
}

#[derive(Default)]
pub struct Registry {
    pub methods: BTreeMap<String, Method>,
    pub topics: BTreeMap<String, Topic>,
    pub routes: Vec<axum::Router<()>>,
    pub capabilities: Vec<String>,
    pub capability_fns: Vec<CapabilityFn>,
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

fn schema_of<T: JsonSchema>() -> Value {
    serde_json::to_value(schemars::schema_for!(T)).unwrap_or(Value::Null)
}

fn output_schema_of<T: JsonSchema>() -> Value {
    let generator = schemars::generate::SchemaSettings::default()
        .for_serialize()
        .into_generator();
    serde_json::to_value(generator.into_root_schema_for::<T>()).unwrap_or(Value::Null)
}

fn result_is_object(schema: &Value) -> bool {
    !matches!(
        schema.get("type").and_then(Value::as_str),
        Some("integer" | "number" | "string" | "boolean" | "null")
    )
}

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

    pub fn topic_events<S: JsonSchema, D: JsonSchema>(&mut self, name: &str) {
        match self.topics.get_mut(name) {
            Some(t) => {
                t.snapshot_schema = output_schema_of::<S>();
                t.delta_schema = output_schema_of::<D>();
            }
            None => tracing::warn!("topic_events for unregistered topic {name}"),
        }
    }

    pub fn http(&mut self, router: axum::Router<()>) {
        self.routes.push(router);
    }

    pub fn fence(&mut self, prefix: &str, why: &str) {
        self.fences.push((prefix.into(), why.into()));
    }

    pub fn fenced(&self, name: &str) -> Option<&str> {
        self.fences
            .iter()
            .find(|(prefix, _)| name.starts_with(prefix.as_str()))
            .map(|(_, why)| why.as_str())
    }

    pub fn capability(&mut self, cap: &str) {
        self.capabilities.push(cap.into());
    }

    pub fn dynamic_capability<F, Fut>(&mut self, f: F)
    where
        F: Fn(Ctx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Vec<String>> + Send + 'static,
    {
        self.capability_fns
            .push(Arc::new(move |ctx| f(ctx).boxed()));
    }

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
