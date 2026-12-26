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

pub const AGENT_ACCOUNT_CHANGED: &str = "agent.account.changed";

pub const HOST_APPROVAL_ASK: &str = "agent.host_approval.ask";

pub const PROVIDER_PLUGINS_RELOAD: &str = "provider.plugins.reload";

pub const PROVIDER_ACCOUNTS: &str = "provider.instances.launches";

pub const EVENTS: &str = "agent.events";

pub const TOPICS: &[&str] = &[EVENTS];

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

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AgentView {
    pub id: String,
    pub workspace_id: String,
    pub title: String,
    pub status: String,
    pub parent: Option<String>,
    pub archived: bool,
    pub provider: String,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub created_at: i64,
    pub last_user_message_at: Option<i64>,
    pub archived_at: Option<i64>,
    pub updated_at: i64,
}

impl AgentView {
    pub fn busy(&self) -> bool {
        matches!(self.status.as_str(), "starting" | "running" | "blocked")
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct NewAgent {
    pub workspace_id: String,
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub op: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unattended: bool,
}

#[derive(Debug, Clone)]
pub enum EventsFrom {
    Cursor { log: String, seq: u64 },
    Since(i64),
}

pub struct EventFeed {
    pub log: String,
    pub resumed: bool,
    pub seq: u64,
    pub events: BoxStream<'static, SubEvent>,
}

#[derive(Debug, Clone)]
pub struct AgentEvent {
    pub seq: u64,
    pub kind: String,
    pub data: Value,
}

#[async_trait]
pub trait AgentApi: Send + Sync {
    async fn agent_get(&self, caller: &Caller, agent: &str) -> ApiResult<AgentView>;
    async fn agent_list(
        &self,
        caller: &Caller,
        workspace_id: Option<&str>,
        archived: Option<bool>,
    ) -> ApiResult<Vec<AgentView>> {
        self.agent_list_with_background(caller, workspace_id, archived, false)
            .await
    }
    async fn agent_list_with_background(
        &self,
        caller: &Caller,
        workspace_id: Option<&str>,
        archived: Option<bool>,
        include_background: bool,
    ) -> ApiResult<Vec<AgentView>>;
    async fn agent_create(&self, caller: &Caller, new: &NewAgent) -> ApiResult<AgentView>;
    async fn agent_wait(&self, caller: &Caller, agent: &str) -> ApiResult<AgentView>;
    async fn agent_archive(&self, caller: &Caller, agent: &str) -> ApiResult<()>;
    async fn agent_archive_workspace(&self, caller: &Caller, workspace_id: &str) -> ApiResult<u64>;
    async fn agent_handoff(
        &self,
        caller: &Caller,
        agent: &str,
        host: &str,
        workspace_id: &str,
    ) -> ApiResult<String>;
    async fn agent_events(&self, caller: &Caller, from: EventsFrom) -> ApiResult<EventFeed>;
    async fn agent_queue_prompt(
        &self,
        caller: &Caller,
        agent: &str,
        text: &str,
        sender: &str,
    ) -> ApiResult<String>;
    async fn provider_plugins_reload(&self, caller: &Caller) -> ApiResult<()>;
    async fn provider_ids(&self, caller: &Caller) -> ApiResult<Vec<String>>;
    async fn agent_account_changed(&self, caller: &Caller, account_id: &str) -> ApiResult<u64>;
}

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

#[derive(Debug, Default, Serialize, Deserialize)]
struct FeedHead {
    log: String,
    resumed: bool,
}

pub async fn record(ctx: &Ctx, agent_id: &str, kind: &str, data: Value) {
    let delta = json!({"kind": kind, "data": data});
    if let Err(e) = ctx.changes.emit(EVENTS, agent_id, delta).await {
        tracing::warn!(agent = %agent_id, kind, "agent event not recorded: {e}");
    }
    ctx.events.emit(kind, data);
}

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

#[derive(Debug, Clone)]
pub struct Listener {
    name: &'static str,
    kinds: &'static [&'static str],
    durable: bool,
    ordered: bool,
    since_ms: i64,
}

impl Listener {
    pub fn durable(name: &'static str, kinds: &'static [&'static str]) -> Self {
        Self {
            name,
            kinds,
            durable: true,
            ordered: false,
            since_ms: now_ms(),
        }
    }

    pub fn live(name: &'static str, kinds: &'static [&'static str]) -> Self {
        Self {
            durable: false,
            ..Self::durable(name, kinds)
        }
    }

    pub fn ordered(mut self) -> Self {
        self.ordered = true;
        self
    }

    pub fn since(mut self, ms: i64) -> Self {
        self.since_ms = ms;
        self
    }

    fn key(&self) -> String {
        format!("agent_events.cursor.{}", self.name)
    }
}

pub struct Following {
    pub progress: watch::Receiver<u64>,
    task: tokio::task::JoinHandle<()>,
}

impl Following {
    pub fn stop(&self) {
        self.task.abort();
    }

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

#[derive(Default)]
struct Followers(std::sync::Mutex<std::collections::HashMap<&'static str, watch::Receiver<u64>>>);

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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Cursor {
    log: String,
    seq: u64,
    #[serde(default)]
    done: BTreeSet<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum Stored {
    Cursor(Cursor),
    Since { since_ms: i64 },
}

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
    running: BTreeSet<u64>,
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
                    if e.code == paseo_protocol::code::UNKNOWN_METHOD {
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

    #[tokio::test]
    async fn a_durable_listener_handles_each_event_once_across_daemons() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("paseo.db");
        let done: Arc<Mutex<Vec<String>>> = Arc::default();

        let first = daemon(&db)?;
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
