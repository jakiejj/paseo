//! The agent interface for host services. Schedules, heartbeats and threads
//! create, prompt, wait on, archive and read agents only through
//! [`AgentApi`], never through the agent runtime itself.
//!
//! The interface is the `agent.*` methods in [`METHODS`]. Whatever runs this
//! host's agents serves them: the in-process runtime (`paseo-agents`)
//! registers them, and a daemon whose agents live in the agent session
//! holder forwards them to it. [`missing`] lets a daemon refuse to start
//! without them, so a host service never checks which one it runs on. A ref
//! to another cluster host's agent (`<host>/agt_…`) goes to that host along
//! the cluster route, where the same interface answers.
//!
//! Host services hear what agents do through the same interface: the
//! runtime records each event once ([`record`]) in its change log, the
//! [`EVENTS`] topic serves them, and [`follow`] keeps a host service's
//! cursor so a daemon restart or replacement neither loses nor repeats one.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{BoxStream, FuturesUnordered};
use futures::{FutureExt, StreamExt};
use rusqlite::params;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::ids::now_ms;
use crate::registry::{MethodOpts, SubEvent};
use crate::{ApiResult, Caller, Ctx, Registry, internal};

/// Host-owned change requests count as work even before the pollers restart.
#[async_trait]
pub trait ChangeRequestWaits: Send + Sync {
    async fn counts(&self) -> anyhow::Result<HashMap<String, usize>>;
}

pub async fn change_request_waits(ctx: &Ctx, agent_id: &str) -> ApiResult<usize> {
    Ok(change_request_counts(ctx)
        .await
        .map_err(internal)?
        .get(agent_id)
        .copied()
        .unwrap_or_default())
}

pub async fn change_request_counts(ctx: &Ctx) -> anyhow::Result<HashMap<String, usize>> {
    match ctx.services.get::<dyn ChangeRequestWaits>() {
        Some(watches) => watches.counts().await,
        None => Ok(HashMap::new()),
    }
}

/// Only the metadata project discovery needs crosses the holder boundary.
#[derive(Serialize, Deserialize, JsonSchema, Default)]
pub struct RecentSessions {
    pub sessions: Vec<RecentSession>,
    pub provider_errors: Vec<SessionProviderError>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct RecentSession {
    pub provider: String,
    pub cwd: String,
    pub last_activity_at: i64,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct SessionProviderError {
    pub provider: String,
    pub message: String,
}

/// The methods every daemon serves for its host services.
pub const METHODS: &[&str] = &[
    "agent.get",
    "agent.list",
    "agent.create",
    "agent.wait",
    "agent.archive",
    "agent.archive_workspace",
    "agent.handoff",
    "agent.queue_prompt",
    "agent.session.reload",
    "provider.list",
    PROVIDER_PLUGINS_RELOAD,
    AGENT_ACCOUNT_CHANGED,
];

/// An account was revoked or narrowed: the runtime cancels the running turns
/// it may no longer run (see [`AgentApi::agent_account_changed`]).
pub const AGENT_ACCOUNT_CHANGED: &str = "agent.account.changed";

/// Ask a person to approve a change to this host in an agent's chat. Not in
/// [`METHODS`]: a daemon runs beside an older holder without it, and says so
/// when an agent asks.
pub const HOST_APPROVAL_ASK: &str = "agent.host_approval.ask";

/// The runtime reads the plugin settings again (see
/// [`AgentApi::provider_plugins_reload`]).
pub const PROVIDER_PLUGINS_RELOAD: &str = "provider.plugins.reload";

/// How each provider account launches, for usage discovery. Carries no secret. Not in
/// [`METHODS`]: a daemon runs beside an older holder without it.
pub const PROVIDER_ACCOUNTS: &str = "provider.instances.launches";

/// Agent events for host services; see [`follow`].
pub const EVENTS: &str = "agent.events";

/// The topics every daemon serves for its host services.
pub const TOPICS: &[&str] = &[EVENTS];

/// The interface methods and topics `reg` does not serve.
pub fn missing(reg: &Registry) -> Vec<&'static str> {
    let methods = METHODS
        .iter()
        .copied()
        .filter(|m| !reg.methods.contains_key(*m));
    let topics = TOPICS
        .iter()
        .copied()
        .filter(|t| !reg.topics.contains_key(*t));
    methods.chain(topics).collect()
}

/// What host services read of an agent. Lenient: a field a host does not
/// send keeps its default.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AgentView {
    pub id: String,
    pub workspace_id: String,
    pub title: String,
    /// `idle`, `starting`, `running`, `blocked`, `error`, …
    pub status: String,
    /// Parent agent ref (`<host>/agt_…`), for the agent scope rule.
    pub parent: Option<String>,
    pub archived: bool,
    pub provider: String,
    pub model: Option<String>,
    pub mode: Option<String>,
    /// Unix ms.
    pub created_at: i64,
    /// When the user last sent a prompt, unix ms.
    pub last_user_message_at: Option<i64>,
    pub archived_at: Option<i64>,
    /// Last change, unix ms.
    pub updated_at: i64,
}

impl AgentView {
    /// A turn is in flight, or waits on a permission or a question.
    pub fn busy(&self) -> bool {
        matches!(self.status.as_str(), "starting" | "running" | "blocked")
    }
}

/// `agent.create` for a host service.
#[derive(Debug, Clone, Serialize)]
pub struct NewAgent {
    pub workspace_id: String,
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Idempotency key: a retried create returns the first agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub op: Option<String>,
    /// A background agent. Omitted, the daemon's default applies (the calling agent's own value).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Nobody watches it: without `mode` it starts in the provider's unattended mode.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unattended: bool,
}

/// Where an [`EVENTS`] subscription starts.
#[derive(Debug, Clone)]
pub enum EventsFrom {
    /// After `seq` of the log `log`. Another log (a new agent store) replays
    /// all of its retained events.
    Cursor { log: String, seq: u64 },
    /// The events recorded at or after this time (ms).
    Since(i64),
}

/// An [`EVENTS`] subscription.
pub struct EventFeed {
    /// The serving runtime's event log.
    pub log: String,
    /// `false`: the requested range is gone (pruned, or the log is behind),
    /// so the feed starts at `seq` and the events in between are lost.
    pub resumed: bool,
    /// Every delta that follows has a larger seq.
    pub seq: u64,
    pub events: BoxStream<'static, SubEvent>,
}

/// One agent event, as recorded by the runtime.
#[derive(Debug, Clone)]
pub struct AgentEvent {
    pub seq: u64,
    /// `agent.finished`, `agent.turn_finished`, `agent.error`, …
    pub kind: String,
    pub data: Value,
}

/// See the module docs. `agent` is an id on this host or a ref
/// `<host>/agt_…`; `caller` is who the call is made for, and the serving
/// side applies its permission and scope checks to it.
#[async_trait]
pub trait AgentApi: Send + Sync {
    async fn agent_get(&self, caller: &Caller, agent: &str) -> ApiResult<AgentView>;
    /// This host's agents in `workspace_id` (all without), archived or not
    /// (both without).
    async fn agent_list(
        &self,
        caller: &Caller,
        workspace_id: Option<&str>,
        archived: Option<bool>,
    ) -> ApiResult<Vec<AgentView>> {
        self.agent_list_with_background(caller, workspace_id, archived, false)
            .await
    }
    /// Include background agents when listing the contents of a background workspace.
    async fn agent_list_with_background(
        &self,
        caller: &Caller,
        workspace_id: Option<&str>,
        archived: Option<bool>,
        include_background: bool,
    ) -> ApiResult<Vec<AgentView>>;
    /// Create on this host.
    async fn agent_create(&self, caller: &Caller, new: &NewAgent) -> ApiResult<AgentView>;
    /// Until the agent's turn ends.
    async fn agent_wait(&self, caller: &Caller, agent: &str) -> ApiResult<AgentView>;
    async fn agent_archive(&self, caller: &Caller, agent: &str) -> ApiResult<()>;
    /// Archive every live agent in a workspace (`workspace.archive`).
    /// Returns how many.
    async fn agent_archive_workspace(&self, caller: &Caller, workspace_id: &str) -> ApiResult<u64>;
    /// Hand `agent` off to a new agent in `workspace_id` on `host`, with the
    /// whole transcript. Returns the new agent's id (on `host`).
    async fn agent_handoff(
        &self,
        caller: &Caller,
        agent: &str,
        host: &str,
        workspace_id: &str,
    ) -> ApiResult<String>;
    /// Subscribe to this host's agent events. Host services use [`follow`].
    async fn agent_events(&self, caller: &Caller, from: EventsFrom) -> ApiResult<EventFeed>;
    /// Queue `text` as `sender` through the agent's normal queue (sent at
    /// once when it is idle; never interrupts). Returns the prompt id.
    async fn agent_queue_prompt(
        &self,
        caller: &Caller,
        agent: &str,
        text: &str,
        sender: &str,
    ) -> ApiResult<String>;
    /// The plugin settings changed (`plugin.enable`, `plugin.disable`,
    /// `plugin.reload`): the runtime reads them again from the daemon's
    /// database, and the providers it launches follow from the next launch.
    async fn provider_plugins_reload(&self, caller: &Caller) -> ApiResult<()>;
    /// The ids of the providers the runtime offers.
    async fn provider_ids(&self, caller: &Caller) -> ApiResult<Vec<String>>;
    /// `account_id` was revoked or its grants changed: cancel each running
    /// turn of an agent it started, and each turn it prompted, unless it still
    /// holds `workspace.write`. Returns how many turns were cancelled.
    async fn agent_account_changed(&self, caller: &Caller, account_id: &str) -> ApiResult<u64>;
}

/// The host and the id on it: `None` for this host.
fn split(agent: &str) -> (Option<&str>, &str) {
    match agent.split_once('/') {
        Some((host, id)) => (Some(host), id),
        None => (None, agent),
    }
}

async fn call<R: serde::de::DeserializeOwned>(
    ctx: &Ctx,
    caller: &Caller,
    agent: &str,
    method: &str,
    mut params: Value,
) -> ApiResult<R> {
    let (host, id) = split(agent);
    params["id"] = json!(id);
    let out = ctx.call(caller, host, method, params).await?;
    serde_json::from_value(out).map_err(internal)
}

/// Through the registry, local or along the cluster route.
#[async_trait]
impl AgentApi for Ctx {
    async fn agent_get(&self, caller: &Caller, agent: &str) -> ApiResult<AgentView> {
        call(self, caller, agent, "agent.get", json!({})).await
    }

    async fn agent_list_with_background(
        &self,
        caller: &Caller,
        workspace_id: Option<&str>,
        archived: Option<bool>,
        include_background: bool,
    ) -> ApiResult<Vec<AgentView>> {
        let mut params = json!({"workspace_id": workspace_id, "archived": archived});
        if include_background {
            params["include_background"] = json!(true);
        }
        let out = self.call(caller, None, "agent.list", params).await?;
        serde_json::from_value(out).map_err(internal)
    }

    async fn agent_create(&self, caller: &Caller, new: &NewAgent) -> ApiResult<AgentView> {
        let params = serde_json::to_value(new).map_err(internal)?;
        let out = self.call(caller, None, "agent.create", params).await?;
        // `agent.create` answers with the agent, or wraps it in `agent`.
        let agent = match out.get("agent") {
            Some(a) if a.is_object() => a.clone(),
            _ => out,
        };
        serde_json::from_value(agent).map_err(internal)
    }

    async fn agent_wait(&self, caller: &Caller, agent: &str) -> ApiResult<AgentView> {
        call(self, caller, agent, "agent.wait", json!({})).await
    }

    async fn agent_archive(&self, caller: &Caller, agent: &str) -> ApiResult<()> {
        call::<Value>(self, caller, agent, "agent.archive", json!({})).await?;
        Ok(())
    }

    async fn agent_archive_workspace(&self, caller: &Caller, workspace_id: &str) -> ApiResult<u64> {
        let params = json!({"workspace_id": workspace_id});
        let out = self
            .call(caller, None, "agent.archive_workspace", params)
            .await?;
        Ok(out["archived"].as_u64().unwrap_or_default())
    }

    async fn agent_handoff(
        &self,
        caller: &Caller,
        agent: &str,
        host: &str,
        workspace_id: &str,
    ) -> ApiResult<String> {
        let params = json!({
            "to": {"host": host, "workspace_id": workspace_id},
            "mode": "full",
        });
        let out: Value = call(self, caller, agent, "agent.handoff", params).await?;
        Ok(out["id"].as_str().unwrap_or_default().to_owned())
    }

    async fn agent_events(&self, caller: &Caller, from: EventsFrom) -> ApiResult<EventFeed> {
        let (params, from) = match from {
            EventsFrom::Cursor { log, seq } => (json!({"log": log}), Some(seq)),
            EventsFrom::Since(ms) => (json!({"after_ms": ms}), None),
        };
        let sub = self
            .subscribe_local(caller.clone(), EVENTS, params, from)
            .await?;
        let head: FeedHead = sub
            .snapshot
            .map(serde_json::from_value)
            .transpose()
            .map_err(internal)?
            .unwrap_or_default();
        Ok(EventFeed {
            log: head.log,
            resumed: head.resumed,
            seq: sub.seq,
            events: sub.events,
        })
    }

    async fn agent_queue_prompt(
        &self,
        caller: &Caller,
        agent: &str,
        text: &str,
        sender: &str,
    ) -> ApiResult<String> {
        let out: Value = call(
            self,
            caller,
            agent,
            "agent.queue_prompt",
            json!({"text": text, "sender": sender}),
        )
        .await?;
        Ok(out["prompt"].as_str().unwrap_or_default().to_owned())
    }

    async fn provider_plugins_reload(&self, caller: &Caller) -> ApiResult<()> {
        self.call(caller, None, PROVIDER_PLUGINS_RELOAD, json!({}))
            .await?;
        Ok(())
    }

    async fn agent_account_changed(&self, caller: &Caller, account_id: &str) -> ApiResult<u64> {
        let out = self
            .call(
                caller,
                None,
                AGENT_ACCOUNT_CHANGED,
                json!({"account_id": account_id}),
            )
            .await?;
        Ok(out["cancelled"].as_u64().unwrap_or_default())
    }

    async fn provider_ids(&self, caller: &Caller) -> ApiResult<Vec<String>> {
        // No probe: the ids, not the models a new adapter would report.
        let out = self
            .call(caller, None, "provider.list", json!({"probe": false}))
            .await?;
        Ok(out
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p["id"].as_str().map(String::from))
            .collect())
    }
}

// ---------------------------------------------------------------- serving events

/// Kv key of the id of this database's event log.
const LOG_KEY: &str = "agent_events.log";

/// [`EVENTS`] params.
#[derive(Debug, Default, Deserialize, JsonSchema)]
struct EventsParams {
    /// The log the `from` seq belongs to.
    #[serde(default)]
    log: Option<String>,
    /// Without `log`: start at the first event recorded at or after this time (ms).
    #[serde(default)]
    after_ms: Option<i64>,
}

/// The snapshot an [`EVENTS`] subscription opens with.
#[derive(Debug, Default, Serialize, Deserialize)]
struct FeedHead {
    log: String,
    resumed: bool,
}

/// Record an agent event: in the change log, where [`EVENTS`] serves it, and
/// on this process's event bus. The runtime records; host services follow.
pub async fn record(ctx: &Ctx, agent_id: &str, kind: &str, data: Value) {
    let delta = json!({"kind": kind, "data": data});
    if let Err(e) = ctx.changes.emit(EVENTS, agent_id, delta).await {
        tracing::warn!(agent = %agent_id, kind, "agent event not recorded: {e}");
    }
    ctx.events.emit(kind, data);
}

/// Serve [`EVENTS`] from this process's change log, where [`record`] writes.
/// The agent runtime registers it; tests that record events do too.
pub fn register_events(reg: &mut Registry) {
    reg.topic::<EventsParams, _, _>(
        EVENTS,
        MethodOpts::internal(
            "Agent events for host services (notifications, hooks, turn checkpoints, \
             attention), resumable by log and seq",
        ),
        |req| async move {
            let p: EventsParams = serde_json::from_value(req.params.clone()).unwrap_or_default();
            let ctx = req.ctx.clone();
            let log = ctx
                .db
                .kv_get_or_insert_with(LOG_KEY, || crate::ids::secret(9))
                .await
                .map_err(internal)?;
            let from = match (&p.log, req.from) {
                (Some(l), Some(seq)) if *l == log => Some(seq),
                // Another store's cursor: everything this one still has.
                (Some(_), _) => Some(first_since(&ctx, 0).await?),
                (None, _) => match p.after_ms {
                    Some(ms) => Some(first_since(&ctx, ms).await?),
                    None => None,
                },
            };
            let head = json!({"log": log, "resumed": false});
            let mut sub = ctx
                .changes
                .subscribe(EVENTS, None, from, async move { Ok(head) }.boxed())
                .await?;
            if sub.snapshot.is_none() {
                sub.snapshot = Some(json!({"log": log, "resumed": true}));
            }
            Ok(sub)
        },
    );
}

/// The seq right before the first event recorded at or after `ms`, else the
/// log's position.
async fn first_since(ctx: &Ctx, ms: i64) -> ApiResult<u64> {
    let current = ctx.changes.current_seq();
    let first: Option<i64> = ctx
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT MIN(seq) FROM changes WHERE topic=?1 AND at>=?2 AND seq<=?3",
                params![EVENTS, ms, current as i64],
                |r| r.get(0),
            )?)
        })
        .await
        .map_err(internal)?;
    Ok(first.map_or(current, |s| (s as u64).saturating_sub(1)))
}

/// The seq of the last event recorded in this process's log (0 for none).
pub async fn last_recorded(ctx: &Ctx) -> ApiResult<u64> {
    let last: Option<i64> = ctx
        .db
        .call(|c| {
            Ok(c.query_row(
                "SELECT MAX(seq) FROM changes WHERE topic=?1",
                [EVENTS],
                |r| r.get(0),
            )?)
        })
        .await
        .map_err(internal)?;
    Ok(last.unwrap_or_default() as u64)
}

// ---------------------------------------------------------------- following events

/// A host service that follows agent events; see [`follow`].
#[derive(Debug, Clone)]
pub struct Listener {
    name: &'static str,
    kinds: &'static [&'static str],
    durable: bool,
    ordered: bool,
    since_ms: i64,
}

impl Listener {
    /// Keeps its cursor in this daemon's database (kv
    /// `agent_events.cursor.<name>`): after a restart or a replacement it
    /// resumes where the last one stopped, so every event is handled once
    /// whichever process records it. The first run starts at this call.
    pub fn durable(name: &'static str, kinds: &'static [&'static str]) -> Self {
        Self {
            name,
            kinds,
            durable: true,
            ordered: false,
            since_ms: now_ms(),
        }
    }

    /// From this call on, while this process runs.
    pub fn live(name: &'static str, kinds: &'static [&'static str]) -> Self {
        Self {
            durable: false,
            ..Self::durable(name, kinds)
        }
    }

    /// One event at a time, in order. Without it, handlers run concurrently
    /// (each starts in order).
    pub fn ordered(mut self) -> Self {
        self.ordered = true;
        self
    }

    /// Start a first run at `ms` instead of now.
    pub fn since(mut self, ms: i64) -> Self {
        self.since_ms = ms;
        self
    }

    fn key(&self) -> String {
        format!("agent_events.cursor.{}", self.name)
    }
}

/// A running [`follow`]. Dropping it leaves the listener running.
pub struct Following {
    /// Every event up to this seq has been handled.
    pub progress: watch::Receiver<u64>,
    task: tokio::task::JoinHandle<()>,
}

impl Following {
    pub fn stop(&self) {
        self.task.abort();
    }

    /// Until every event recorded so far in `ctx`'s own log is handled
    /// (in-process runtimes; tests).
    pub async fn settled(&self, ctx: &Ctx) -> ApiResult<()> {
        wait_handled(ctx, self.progress.clone()).await
    }
}

async fn wait_handled(ctx: &Ctx, mut progress: watch::Receiver<u64>) -> ApiResult<()> {
    let target = last_recorded(ctx).await?;
    tokio::time::timeout(Duration::from_secs(10), progress.wait_for(|p| *p >= target))
        .await
        .map_err(|_| internal(format!("agent events not handled up to {target}")))?
        .map_err(internal)?;
    Ok(())
}

/// The progress of every listener this process started, by name.
#[derive(Default)]
struct Followers(std::sync::Mutex<std::collections::HashMap<&'static str, watch::Receiver<u64>>>);

/// Until listener `name` handled every event recorded so far in `ctx`'s own
/// log (in-process runtimes; tests). Immediate when it never started here.
pub async fn settled(ctx: &Ctx, name: &str) -> ApiResult<()> {
    let progress = ctx
        .services
        .get::<Followers>()
        .and_then(|f| crate::lock(&f.0).get(name).cloned());
    match progress {
        Some(p) => wait_handled(ctx, p).await,
        None => Ok(()),
    }
}

/// Where a listener is: every event up to `seq` of `log` handled, plus the
/// later ones in `done`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Cursor {
    log: String,
    seq: u64,
    #[serde(default)]
    done: BTreeSet<u64>,
}

/// What a durable listener keeps in kv.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum Stored {
    Cursor(Cursor),
    /// A first run that has not attached yet.
    Since {
        since_ms: i64,
    },
}

/// Follow this host's agent events through [`AgentApi::agent_events`]: the
/// in-process runtime's or the agent session holder's, the same way. Calls
/// `handler` for each event of `l`'s kinds; an event counts as handled when
/// its future completes. Reconnects with backoff when the feed ends, from the
/// listener's cursor.
///
/// A durable listener handles each recorded event once across restarts. A
/// process that stops after a handler's side effect and before its cursor
/// write repeats that one event.
pub fn follow<F, Fut>(ctx: &Ctx, l: Listener, handler: F) -> Following
where
    F: Fn(AgentEvent) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (tx, progress) = watch::channel(0);
    let followers = ctx.services.get::<Followers>().unwrap_or_else(|| {
        let f = std::sync::Arc::new(Followers::default());
        ctx.services.put(f.clone());
        f
    });
    crate::lock(&followers.0).insert(l.name, progress.clone());
    let task = tokio::spawn(run(ctx.clone(), l, handler, tx));
    Following { progress, task }
}

struct FollowState {
    ctx: Ctx,
    l: Listener,
    cur: Option<Cursor>,
    /// Started, not finished.
    running: BTreeSet<u64>,
    /// Bumped when the log changes: handlers of the old one no longer count.
    generation: u64,
    progress: watch::Sender<u64>,
}

impl FollowState {
    fn seen(&self, seq: u64) -> bool {
        self.running.contains(&seq)
            || self
                .cur
                .as_ref()
                .is_some_and(|c| seq <= c.seq || c.done.contains(&seq))
    }

    /// A new feed: resume, or start over at its position.
    async fn open(&mut self, log: String, resumed: bool, seq: u64) {
        let same_log = self.cur.as_ref().is_some_and(|c| c.log == log);
        if same_log && resumed {
            if let Some(c) = &self.cur {
                let _ = self.progress.send(c.seq);
            }
            return;
        }
        if same_log {
            tracing::warn!(
                listener = self.l.name,
                "agent events were pruned before this listener read them; continuing from now"
            );
        } else if self.cur.is_some() {
            tracing::info!(listener = self.l.name, "agent events from a new log");
        }
        self.generation += 1;
        self.running.clear();
        self.cur = Some(Cursor {
            log,
            seq,
            done: BTreeSet::new(),
        });
        self.save().await;
    }

    async fn finish(&mut self, seq: u64) {
        self.running.remove(&seq);
        let Some(c) = self.cur.as_mut() else {
            return;
        };
        if seq > c.seq {
            c.done.insert(seq);
        }
        let mark = match self.running.first() {
            Some(first) => first - 1,
            None => c.done.last().copied().unwrap_or(c.seq),
        };
        if mark > c.seq {
            c.seq = mark;
            c.done.retain(|s| *s > mark);
        }
        self.save().await;
    }

    async fn save(&self) {
        let Some(c) = &self.cur else { return };
        let _ = self.progress.send(c.seq);
        if !self.l.durable {
            return;
        }
        let raw = serde_json::to_string(c).unwrap_or_default();
        if let Err(e) = self.ctx.db.kv_set(&self.l.key(), raw).await {
            tracing::warn!(listener = self.l.name, "agent events cursor not saved: {e}");
        }
    }
}

async fn run<F, Fut>(ctx: Ctx, l: Listener, handler: F, progress: watch::Sender<u64>)
where
    F: Fn(AgentEvent) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let mut l = l;
    let cur = if l.durable {
        match ctx.db.kv_get(&l.key()).await {
            Ok(raw) => match raw.and_then(|r| serde_json::from_str::<Stored>(&r).ok()) {
                Some(Stored::Cursor(c)) => Some(c),
                // A first run that stopped before it attached: start where it did.
                Some(Stored::Since { since_ms }) => {
                    l.since_ms = since_ms;
                    None
                }
                None => {
                    let start = serde_json::to_string(&Stored::Since {
                        since_ms: l.since_ms,
                    })
                    .unwrap_or_default();
                    if let Err(e) = ctx.db.kv_set(&l.key(), start).await {
                        tracing::warn!(listener = l.name, "agent events cursor not saved: {e}");
                    }
                    None
                }
            },
            Err(e) => {
                tracing::warn!(listener = l.name, "agent events cursor unreadable: {e}");
                None
            }
        }
    } else {
        None
    };
    let mut st = FollowState {
        ctx: ctx.clone(),
        l,
        cur,
        running: BTreeSet::new(),
        generation: 0,
        progress,
    };
    let mut handlers = FuturesUnordered::new();
    let mut events: Option<BoxStream<'static, SubEvent>> = None;
    let mut backoff = Duration::from_millis(100);
    let mut retry = tokio::time::Instant::now();
    loop {
        if events.is_none() && tokio::time::Instant::now() >= retry {
            let from = match &st.cur {
                Some(c) => EventsFrom::Cursor {
                    log: c.log.clone(),
                    seq: c.seq,
                },
                None => EventsFrom::Since(st.l.since_ms),
            };
            match ctx.agent_events(&Caller::Internal, from).await {
                Ok(feed) => {
                    let EventFeed {
                        log,
                        resumed,
                        seq,
                        events: feed,
                    } = feed;
                    tracing::debug!(listener = st.l.name, %log, resumed, seq, "agent events attached");
                    st.open(log, resumed, seq).await;
                    events = Some(feed);
                    backoff = Duration::from_millis(100);
                }
                Err(e) => {
                    // Before the registry is installed the topic is unknown.
                    if e.code == paseo_protocol::code::UNKNOWN_METHOD {
                        // Before the registry is installed: soon.
                        tracing::debug!(listener = st.l.name, "agent events: {}", e.message);
                        retry = tokio::time::Instant::now() + Duration::from_millis(100);
                    } else {
                        tracing::warn!(listener = st.l.name, "agent events: {}", e.message);
                        retry = tokio::time::Instant::now() + backoff;
                        backoff = (backoff * 2).min(Duration::from_secs(5));
                    }
                }
            }
        }
        let accept = events.is_some() && !(st.l.ordered && !handlers.is_empty());
        tokio::select! {
            _ = ctx.cancel.cancelled() => return,
            Some((generation, seq)) = handlers.next(), if !handlers.is_empty() => {
                if generation == st.generation {
                    st.finish(seq).await;
                }
            }
            ev = async { events.as_mut()?.next().await }, if accept => match ev {
                Some(SubEvent::Delta { seq, delta }) => {
                    if st.seen(seq) {
                        continue;
                    }
                    let kind = delta["kind"].as_str().unwrap_or_default().to_owned();
                    if !st.l.kinds.contains(&kind.as_str()) {
                        st.finish(seq).await;
                        continue;
                    }
                    st.running.insert(seq);
                    let ev = AgentEvent { seq, kind, data: delta["data"].clone() };
                    let generation = st.generation;
                    handlers.push(handler(ev).map(move |()| (generation, seq)));
                }
                Some(SubEvent::Bytes(_)) => {}
                Some(SubEvent::Resync) | Some(SubEvent::Closed(_)) | None => {
                    events = None;
                    retry = tokio::time::Instant::now() + backoff;
                }
            },
            _ = tokio::time::sleep_until(retry), if events.is_none() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::config::Config;
    use crate::db::Db;
    use crate::lock;

    const KINDS: &[&str] = &["agent.finished"];

    fn daemon(db: &Path) -> anyhow::Result<Ctx> {
        let ctx = Ctx::with_db(Config::default(), Db::open(db)?)?;
        let mut reg = ctx.new_registry();
        register_events(&mut reg);
        ctx.install_registry(reg);
        Ok(ctx)
    }

    async fn finished(ctx: &Ctx, agent: &str) {
        record(ctx, agent, "agent.finished", json!({"agent_id": agent})).await;
    }

    /// Handled agents in order; `stuck` never finishes on the first daemon.
    fn listen(ctx: &Ctx, done: &Arc<Mutex<Vec<String>>>, stuck: bool) -> Following {
        let done = done.clone();
        follow(ctx, Listener::durable("test", KINDS), move |ev| {
            let done = done.clone();
            async move {
                let agent = ev.data["agent_id"].as_str().unwrap_or_default().to_owned();
                if stuck && agent == "agt_stuck" {
                    std::future::pending::<()>().await;
                }
                lock(&done).push(agent);
            }
        })
    }

    async fn until(done: &Arc<Mutex<Vec<String>>>, n: usize) -> anyhow::Result<()> {
        for _ in 0..200 {
            if lock(done).len() >= n {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        anyhow::bail!("{n} events expected: {:?}", lock(done))
    }

    /// A daemon replaced while a handler runs and while events are recorded
    /// without it: the next one handles each event once, nothing twice.
    #[tokio::test]
    async fn a_durable_listener_handles_each_event_once_across_daemons() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("paseo.db");
        let done: Arc<Mutex<Vec<String>>> = Arc::default();

        let first = daemon(&db)?;
        // Recorded before the first run: not this listener's.
        finished(&first, "agt_old").await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        let f = listen(&first, &done, true);
        for agent in ["agt_1", "agt_stuck", "agt_2"] {
            finished(&first, agent).await;
        }
        until(&done, 2).await?;
        f.stop();
        first.cancel.cancel();
        assert_eq!(*lock(&done), ["agt_1", "agt_2"]);

        // Recorded while no daemon follows.
        let second = daemon(&db)?;
        finished(&second, "agt_3").await;
        let f = listen(&second, &done, false);
        until(&done, 4).await?;
        f.settled(&second).await?;
        finished(&second, "agt_4").await;
        until(&done, 5).await?;
        f.settled(&second).await?;
        f.stop();
        second.cancel.cancel();

        let third = daemon(&db)?;
        let f = listen(&third, &done, false);
        f.settled(&third).await?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            *lock(&done),
            ["agt_1", "agt_2", "agt_stuck", "agt_3", "agt_4"]
        );
        f.stop();
        third.cancel.cancel();
        Ok(())
    }

    /// A first run that stops before it attaches (its registry was never
    /// installed) still starts the next process at the first one's start.
    #[tokio::test]
    async fn a_first_run_keeps_its_start_until_it_attaches() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("paseo.db");
        let done: Arc<Mutex<Vec<String>>> = Arc::default();
        let first = Ctx::with_db(Config::default(), Db::open(&db)?)?;
        let f = listen(&first, &done, false);
        for _ in 0..100 {
            if first.db.kv_get("agent_events.cursor.test").await?.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
        finished(&first, "agt_1").await;
        f.stop();
        first.cancel.cancel();

        tokio::time::sleep(Duration::from_millis(5)).await;
        let second = daemon(&db)?;
        finished(&second, "agt_2").await;
        let f = listen(&second, &done, false);
        until(&done, 2).await?;
        assert_eq!(*lock(&done), ["agt_1", "agt_2"]);
        f.stop();
        Ok(())
    }

    /// A store with another log (the agent session holder's, after the
    /// cutover) replays all of it; a live listener starts now.
    #[tokio::test]
    async fn another_log_replays_and_live_starts_now() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let done: Arc<Mutex<Vec<String>>> = Arc::default();
        let host = daemon(&dir.path().join("host.db"))?;
        let f = listen(&host, &done, false);
        finished(&host, "agt_1").await;
        until(&done, 1).await?;
        f.settled(&host).await?;
        f.stop();
        // The cursor, as a daemon keeps it in its own database.
        let cursor = host.db.kv_get("agent_events.cursor.test").await?;

        let holder = daemon(&dir.path().join("holder.db"))?;
        finished(&holder, "agt_2").await;
        finished(&holder, "agt_3").await;
        if let Some(c) = cursor {
            holder.db.kv_set("agent_events.cursor.test", c).await?;
        }
        let f = listen(&holder, &done, false);
        until(&done, 3).await?;
        assert_eq!(*lock(&done), ["agt_1", "agt_2", "agt_3"]);
        f.stop();

        let live: Arc<Mutex<Vec<String>>> = Arc::default();
        let l = live.clone();
        let f = follow(&holder, Listener::live("live", KINDS), move |ev| {
            lock(&l).push(ev.data["agent_id"].as_str().unwrap_or_default().to_owned());
            async {}
        });
        finished(&holder, "agt_4").await;
        until(&live, 1).await?;
        assert_eq!(*lock(&live), ["agt_4"]);
        f.stop();
        Ok(())
    }
}
