mod outbox;
mod remote;

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use paseo_core::agent_api::{self, AgentEvent, Listener};
use paseo_core::{
    ApiError, ApiResult, Caller, Ctx, MethodOpts, Permission, Registry, agent_ref, internal,
};
use paseo_protocol::types::{Agent, AgentStatus, Timestamp};
use rusqlite::{Connection, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::runtime::{Agents, Prompt, Source};

pub const LISTENER: &str = "agent_subscriptions";
const KINDS: &[&str] = &[
    "agent.finished",
    "agent.error",
    "agent.permission",
    "agent.turn_finished",
];

const MESSAGE_LIMIT: usize = 4000;
const ERROR_LIMIT: usize = 2000;

tokio::task_local! {
    pub(crate) static ARCHIVED_BY: Option<String>;
}

pub(crate) fn init_schema(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS agent_subscriptions (
            id TEXT PRIMARY KEY,
            -- `<host>/<agent id>`: who is told.
            subscriber TEXT NOT NULL,
            -- An agent on this host.
            target TEXT NOT NULL,
            -- Made by `agent.create` for the child's parent (TS `boundToParent`).
            bound_to_parent INTEGER NOT NULL DEFAULT 0,
            -- The agent event log's seq when it was made: older events are not reported.
            since_seq INTEGER NOT NULL DEFAULT 0,
            -- The last settled turn reported (or skipped on purpose), TS `lastNotifiedTurnId`.
            last_notified TEXT,
            -- A turn finished while the target still had work: report it when the target settles.
            pending INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            UNIQUE (subscriber, target));
         CREATE INDEX IF NOT EXISTS agent_subscriptions_target ON agent_subscriptions(target);",
    )?;
    Ok(())
}

pub(crate) fn init_delivery_schema(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "ALTER TABLE agent_subscriptions ADD COLUMN observation TEXT;
         CREATE TABLE agent_subscription_outbox (
            op TEXT PRIMARY KEY,
            subscription_id TEXT,
            subscriber TEXT NOT NULL,
            payload TEXT NOT NULL,
            attempts INTEGER NOT NULL DEFAULT 0,
            retry_at INTEGER NOT NULL DEFAULT 0);
         CREATE INDEX subscription_deliveries ON agent_subscription_outbox(subscription_id);
         CREATE TRIGGER subscription_ended AFTER DELETE ON agent_subscriptions
         BEGIN
            DELETE FROM agent_subscription_outbox WHERE subscription_id = OLD.id;
         END;",
    )?;
    Ok(())
}

#[derive(Debug, Clone)]
struct Row {
    id: String,
    subscriber: String,
    target: String,
    bound_to_parent: bool,
    since_seq: u64,
    last_notified: Option<String>,
    pending: bool,
    created_at: i64,
    observation: Option<remote::Observation>,
    delivering: bool,
}

const COLUMNS: &str =
    "id, subscriber, target, bound_to_parent, since_seq, last_notified, pending, created_at, observation,
     EXISTS(SELECT 1 FROM agent_subscription_outbox WHERE subscription_id = agent_subscriptions.id)";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        id: r.get(0)?,
        subscriber: r.get(1)?,
        target: r.get(2)?,
        bound_to_parent: r.get(3)?,
        since_seq: r.get::<_, i64>(4)? as u64,
        last_notified: r.get(5)?,
        pending: r.get(6)?,
        created_at: r.get(7)?,
        observation: r
            .get::<_, Option<String>>(8)?
            .and_then(|raw| serde_json::from_str(&raw).ok()),
        delivering: r.get(9)?,
    })
}

async fn select(ctx: &Ctx, filter: &'static str, arg: String) -> ApiResult<Vec<Row>> {
    ctx.db
        .call(move |c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {COLUMNS} FROM agent_subscriptions WHERE {filter} ORDER BY created_at, id"
            ))?;
            let rows = stmt.query_map([arg], row)?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .map_err(internal)
}

async fn by_target(ctx: &Ctx, target: &str) -> ApiResult<Vec<Row>> {
    select(ctx, "target = ?1", target.to_owned()).await
}

async fn by_subscriber(ctx: &Ctx, subscriber: &str) -> ApiResult<Vec<Row>> {
    select(ctx, "subscriber = ?1", subscriber.to_owned()).await
}

pub(crate) async fn subscribers(ctx: &Ctx) -> ApiResult<Vec<String>> {
    let prefix = format!("{}/", ctx.host_id);
    ctx.db
        .call(move |c| {
            let mut stmt = c.prepare("SELECT DISTINCT subscriber FROM agent_subscriptions")?;
            let refs = stmt.query_map([], |r| r.get::<_, String>(0))?;
            let mut ids = Vec::new();
            for subscriber in refs {
                if let Some(id) = subscriber?.strip_prefix(&prefix) {
                    ids.push(id.to_owned());
                }
            }
            Ok(ids)
        })
        .await
        .map_err(internal)
}

async fn pending_rows(ctx: &Ctx) -> ApiResult<Vec<Row>> {
    select(ctx, "pending = ?1", "1".to_owned()).await
}

async fn update(ctx: &Ctx, id: &str, last_notified: Option<String>, pending: bool) {
    let id = id.to_owned();
    let res = ctx
        .db
        .call(move |c| {
            c.execute(
                "UPDATE agent_subscriptions SET last_notified = COALESCE(?2, last_notified), pending = ?3, updated_at = ?4 WHERE id = ?1",
                params![id, last_notified, pending, paseo_core::ids::now_ms()],
            )?;
            Ok(())
        })
        .await;
    if let Err(e) = res {
        tracing::warn!("agent subscription not updated: {e}");
    }
}

async fn remove(ctx: &Ctx, id: &str) {
    let id = id.to_owned();
    if let Err(e) = ctx
        .db
        .call(move |c| Ok(c.execute("DELETE FROM agent_subscriptions WHERE id = ?1", [id])?))
        .await
    {
        tracing::warn!("agent subscription not removed: {e}");
    }
}

pub(crate) fn insert(
    c: &Connection,
    subscriber: &str,
    target: &str,
    bound: bool,
) -> anyhow::Result<()> {
    c.execute(
        "INSERT INTO agent_subscriptions (id, subscriber, target, bound_to_parent, since_seq, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, COALESCE((SELECT MAX(seq) FROM changes WHERE topic=?5),0), ?6, ?6)
         ON CONFLICT (subscriber, target) DO NOTHING",
        params![paseo_core::ids::new_id("sub"), subscriber, target, bound, agent_api::EVENTS, paseo_core::ids::now_ms()],
    )?;
    Ok(())
}

pub(crate) async fn is_subscribed(ctx: &Ctx, subscriber: &str, target: &str) -> ApiResult<bool> {
    Ok(by_target(ctx, target)
        .await?
        .iter()
        .any(|r| r.subscriber == subscriber))
}

pub(crate) fn detach(c: &Connection, target: &str) -> anyhow::Result<()> {
    c.execute(
        "DELETE FROM agent_subscriptions WHERE target=?1 AND bound_to_parent=1",
        [target],
    )?;
    Ok(())
}

async fn unsubscribe(ctx: &Ctx, subscriber: &str, target: &str) -> ApiResult<bool> {
    let (subscriber, target) = (subscriber.to_owned(), target.to_owned());
    ctx.db
        .call(move |c| {
            Ok(c.execute(
                "DELETE FROM agent_subscriptions WHERE subscriber = ?1 AND target = ?2",
                params![subscriber, target],
            )? > 0)
        })
        .await
        .map_err(internal)
}

pub(crate) async fn forget(ctx: &Ctx, id: &str) {
    let (me, id) = (agent_ref(&ctx.host_id, id), id.to_owned());
    if let Err(e) = ctx
        .db
        .call(move |c| {
            Ok(c.execute(
                "DELETE FROM agent_subscriptions WHERE subscriber = ?1 OR target = ?2",
                params![me, id],
            )?)
        })
        .await
    {
        tracing::warn!("agent subscriptions not removed: {e}");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
    Finished,
    Errored,
    NeedsPermission,
    Canceled,
    Archived,
}

impl Reason {
    fn text(self) -> &'static str {
        match self {
            Reason::Finished => "finished",
            Reason::Errored => "errored",
            Reason::NeedsPermission => "needs permission",
            Reason::Canceled => "was canceled",
            Reason::Archived => "was archived",
        }
    }

    fn event(self) -> &'static str {
        match self {
            Reason::Finished => "finished",
            Reason::Errored | Reason::Canceled => "errored",
            Reason::NeedsPermission => "permission-required",
            Reason::Archived => "closed",
        }
    }
}

struct Notice {
    target: String,
    server: String,
    title: String,
    reason: Reason,
    reply: Option<String>,
    error: Option<String>,
    permission: Option<Value>,
}

fn clip(text: &str, limit: usize, note: &str) -> String {
    let total = text.chars().count();
    if total <= limit {
        return text.to_owned();
    }
    let kept: String = text.chars().take(limit).collect();
    format!("{kept}\n[truncated {} chars{note}]", total - limit)
}

fn notice_body(n: &Notice) -> String {
    let mut sections = vec![
        format!("Agent {} ({}) {}.", n.target, n.title, n.reason.text()),
        format!("Server: {}", n.server),
    ];
    if matches!(n.reason, Reason::Errored | Reason::Canceled)
        && let Some(error) = n.error.as_deref().map(str::trim).filter(|e| !e.is_empty())
    {
        sections.push(format!("Error: {}", clip(error, ERROR_LIMIT, "")));
    }
    if n.reason == Reason::Archived {
        sections.push("Your subscription to this agent has been removed.".into());
    }
    if n.reason == Reason::NeedsPermission
        && let Some(request) = &n.permission
    {
        sections.push(
            "Respond with `agent_permission_respond` using the `id` and `request_id` below.".into(),
        );
        let detail = json!({
            "id": n.target,
            "host": n.server,
            "request_id": request["request_id"],
            "request": request,
        });
        sections.push(format!(
            "<permission-request>\n{}\n</permission-request>",
            serde_json::to_string_pretty(&detail).unwrap_or_default()
        ));
    }
    if let Some(reply) = n.reply.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
        let reply = clip(
            reply,
            MESSAGE_LIMIT,
            "; use agent_timeline_get for the full response",
        );
        sections.push(format!("<agent-response>\n{reply}\n</agent-response>"));
    }
    sections.join("\n\n")
}

async fn root_work(
    agents: &Agents,
    id: &str,
    excluded: &BTreeSet<String>,
    watches: &HashMap<String, usize>,
) -> bool {
    let Ok(w) = agents.work(id).await else {
        return false;
    };
    if w.agent.archived {
        return false;
    }
    if w.permissions
        || w.agent.background_tasks > 0
        || watches.get(id).copied().unwrap_or_default() > 0
    {
        return true;
    }
    let real = |from: &Option<String>| from.as_ref().is_none_or(|f| !excluded.contains(f));
    if w.busy
        && w.turn_notices
            .as_ref()
            .is_none_or(|n| !n.is_subset(excluded))
    {
        return true;
    }
    w.queued.iter().any(real)
}

fn reaches_work<'a>(
    agents: &'a Agents,
    ctx: &'a Ctx,
    row: &'a Row,
    visited: &'a BTreeSet<String>,
    local_only: bool,
    watches: &'a HashMap<String, usize>,
) -> BoxFuture<'a, bool> {
    async move {
        if row.target.contains('/') {
            return !local_only
                && !visited.contains(&row.target)
                && row.observation.as_ref().is_none_or(|o| o.active);
        }
        let target = agent_ref(&ctx.host_id, &row.target);
        if visited.contains(&target) {
            return false;
        }
        if row.delivering || root_work(agents, &row.target, visited, watches).await {
            return true;
        }
        let mut next = visited.clone();
        next.insert(target);
        awaits(agents, ctx, &row.target, next, local_only, watches).await
    }
    .boxed()
}

async fn awaits(
    agents: &Agents,
    ctx: &Ctx,
    id: &str,
    visited: BTreeSet<String>,
    local_only: bool,
    watches: &HashMap<String, usize>,
) -> bool {
    let Ok(rows) = by_subscriber(ctx, &agent_ref(&ctx.host_id, id)).await else {
        return false;
    };
    for r in rows {
        if reaches_work(agents, ctx, &r, &visited, local_only, watches).await {
            return true;
        }
    }
    false
}

async fn targets(
    agents: &Agents,
    ctx: &Ctx,
    id: &str,
    local_only: bool,
    watches: &HashMap<String, usize>,
) -> ApiResult<Vec<String>> {
    let me = agent_ref(&ctx.host_id, id);
    let rows = by_subscriber(ctx, &me).await?;
    let visited = BTreeSet::from([me]);
    let mut active = Vec::new();
    for r in rows {
        if reaches_work(agents, ctx, &r, &visited, local_only, watches).await {
            active.push(if r.target.contains('/') {
                r.target
            } else {
                agent_ref(&ctx.host_id, &r.target)
            });
        }
    }
    Ok(active)
}

pub(crate) async fn active_targets(
    agents: &Agents,
    ctx: &Ctx,
    id: &str,
    watches: &HashMap<String, usize>,
) -> ApiResult<Vec<String>> {
    targets(agents, ctx, id, false, watches).await
}

async fn waiting_on(
    agents: &Agents,
    ctx: &Ctx,
    agent: &Agent,
    local_only: bool,
    watches: &HashMap<String, usize>,
) -> ApiResult<usize> {
    Ok(agent.background_tasks as usize
        + watches.get(&agent.id).copied().unwrap_or_default()
        + targets(agents, ctx, &agent.id, local_only, watches)
            .await?
            .len())
}

pub(crate) async fn awaiting_children(ctx: &Ctx, id: &str) -> bool {
    let Some(agents) = ctx.services.get::<Agents>() else {
        return false;
    };
    let Ok(watches) = agent_api::change_request_counts(ctx).await else {
        return true;
    };
    awaits(
        &agents,
        ctx,
        id,
        BTreeSet::from([agent_ref(&ctx.host_id, id)]),
        false,
        &watches,
    )
    .await
}

async fn settled(agents: &Agents, ctx: &Ctx, r: &Row) -> bool {
    let mut visited = BTreeSet::from([r.subscriber.clone()]);
    let Ok(watches) = agent_api::change_request_counts(ctx).await else {
        return false;
    };
    if root_work(agents, &r.target, &visited, &watches).await {
        return false;
    }
    visited.insert(agent_ref(&ctx.host_id, &r.target));
    !awaits(agents, ctx, &r.target, visited, false, &watches).await
}

struct Completion {
    token: String,
    reply: Option<String>,
    notices: Option<BTreeSet<String>>,
}

async fn completion(ctx: &Ctx, id: &str) -> ApiResult<Option<Completion>> {
    let id = id.to_owned();
    ctx.db
        .call(move |c| {
            let mut stmt = c.prepare(
                "SELECT id, kind, data FROM timeline_items
             WHERE agent_id = ?1 AND retired_by IS NULL
               AND kind IN ('user_message', 'assistant_message', 'turn_end', 'error')
             ORDER BY idx DESC",
            )?;
            let mut rows = stmt.query([id])?;
            let Some(end) = rows.next()? else {
                return Ok(None);
            };
            if end.get::<_, String>(1)? != "turn_end" {
                return Ok(None);
            }
            let data: Value = serde_json::from_str(&end.get::<_, String>(2)?)?;
            if matches!(
                data["reason"].as_str(),
                Some("cancelled" | "interrupted" | "failed")
            ) {
                return Ok(None);
            }
            let mut turn = Completion {
                token: end.get(0)?,
                reply: None,
                notices: Some(BTreeSet::new()),
            };
            while let Some(row) = rows.next()? {
                let kind: String = row.get(1)?;
                match kind.as_str() {
                    "turn_end" | "error" => break,
                    "assistant_message" if turn.reply.is_none() => {
                        let data: Value = serde_json::from_str(&row.get::<_, String>(2)?)?;
                        turn.reply = data["text"].as_str().map(str::to_owned);
                    }
                    "user_message" => {
                        let data: Value = serde_json::from_str(&row.get::<_, String>(2)?)?;
                        match (
                            data["notice"].as_str(),
                            data["from_agent"].as_str(),
                            &mut turn.notices,
                        ) {
                            (Some(_), Some(source), Some(sources)) => {
                                sources.insert(source.to_owned());
                            }
                            _ => turn.notices = None,
                        }
                        if data["steered"] != true && turn.notices.is_none() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            Ok(Some(turn))
        })
        .await
        .map_err(internal)
}

enum Undelivered {
    Gone,
    Failed(ApiError),
}

async fn deliver(agents: &Agents, ctx: &Ctx, r: &Row, n: Notice, op: String) -> bool {
    let text = notice_body(&n);
    let from = NoticeFrom {
        agent_id: n.target,
        title: n.title,
        event: n.reason.event().to_owned(),
    };
    let subscription = (n.reason != Reason::Archived).then_some(r.id.as_str());
    outbox::enqueue(
        agents,
        ctx,
        subscription,
        &r.subscriber,
        outbox::Message {
            text,
            from,
            op,
            host: n.server,
        },
    )
    .await
}

/// Who a notice is about, as `agent.notice` takes it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
struct NoticeFrom {
    /// The target, an agent on the sending host.
    agent_id: String,
    title: String,
    /// `finished`, `errored`, `permission-required` or `closed`.
    event: String,
}

async fn notify(
    agents: &Agents,
    host: &str,
    id: &str,
    text: String,
    from: NoticeFrom,
    op: String,
) -> Result<(), Undelivered> {
    match agents.get(id).await {
        Ok(a) if !a.archived => {}
        Ok(_) => return Err(Undelivered::Gone),
        Err(e) if e.code == "not_found" => return Err(Undelivered::Gone),
        Err(e) => return Err(Undelivered::Failed(e)),
    }
    let prompt = Prompt {
        text,
        images: vec![],
        uploaded_images: Vec::new(),
        sender: from.title.clone(),
        source: Some(Source {
            host: host.to_owned(),
            agent_id: from.agent_id,
            title: Some(from.title).filter(|t| !t.is_empty()),
            notice: Some(from.event),
        }),
        switch: None,
        origin: None,
    };
    match agents.prompt(id, prompt, Some(&op)).await {
        Ok(_) => Ok(()),
        Err(e) if e.code == "not_found" => Err(Undelivered::Gone),
        Err(e) => match agents.get(id).await {
            Ok(a) if a.archived => Err(Undelivered::Gone),
            _ => Err(Undelivered::Failed(e)),
        },
    }
}

fn title_of(a: &Agent) -> String {
    if a.title.trim().is_empty() {
        a.id.clone()
    } else {
        a.title.clone()
    }
}

pub(crate) fn is_send_tool(data: &Value) -> bool {
    let name = data["tool_name"]
        .as_str()
        .or_else(|| data["title"].as_str())
        .unwrap_or("");
    matches!(
        name,
        "agent_prompt" | "paseo_agent_prompt" | "mcp_paseo_agent_prompt"
    ) || name.ends_with("__agent_prompt")
        || name.ends_with(".agent_prompt")
}

async fn report_settled(agents: &Agents, ctx: &Ctx, r: &Row) {
    let Ok(w) = agents.work(&r.target).await else {
        return;
    };
    if w.agent.archived || w.agent.status == AgentStatus::Error {
        return;
    }
    if !settled(agents, ctx, r).await {
        if !r.pending {
            update(ctx, &r.id, None, true).await;
        }
        return;
    }
    if w.busy {
        return;
    }
    let turn = match completion(ctx, &r.target).await {
        Ok(Some(turn)) => turn,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!("reading finished turn: {}", e.message);
            update(ctx, &r.id, None, true).await;
            return;
        }
    };
    let token = turn.token;
    if r.last_notified.as_deref() == Some(token.as_str()) {
        if r.pending {
            update(ctx, &r.id, None, false).await;
        }
        return;
    }
    if w.reported_to.contains(&r.subscriber)
        || turn
            .notices
            .as_ref()
            .is_some_and(|n| n.len() == 1 && n.contains(&r.subscriber))
    {
        update(ctx, &r.id, Some(token), false).await;
        return;
    }
    let notice = Notice {
        target: r.target.clone(),
        server: ctx.host_id.clone(),
        title: title_of(&w.agent),
        reason: Reason::Finished,
        reply: turn.reply,
        error: None,
        permission: None,
    };
    let op = format!("subscription:{}:finished:{token}", r.id);
    if deliver(agents, ctx, r, notice, op).await {
        update(ctx, &r.id, Some(token), false).await;
    } else {
        update(ctx, &r.id, None, true).await;
    }
}

pub(crate) async fn recheck(agents: &Agents, ctx: &Ctx) {
    let Ok(rows) = pending_rows(ctx).await else {
        return;
    };
    for r in rows {
        report_settled(agents, ctx, &r).await;
    }
}

async fn on_event(agents: Arc<Agents>, ev: AgentEvent) {
    if ev.kind == "agent.turn_finished" && ev.data["reason"] != "cancelled" {
        return;
    }
    let ctx = agents.ctx.clone();
    let Some(target) = ev.data["agent_id"].as_str().map(str::to_owned) else {
        return;
    };
    let rows = match by_target(&ctx, &target).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("agent subscriptions unreadable: {}", e.message);
            return;
        }
    };
    for r in rows.iter().filter(|r| ev.seq > r.since_seq) {
        match ev.kind.as_str() {
            "agent.finished" => report_settled(&agents, &ctx, r).await,
            "agent.error" => {
                let title = agents
                    .get(&target)
                    .await
                    .map(|a| title_of(&a))
                    .unwrap_or_else(|_| target.clone());
                let notice = Notice {
                    target: target.clone(),
                    server: ctx.host_id.clone(),
                    title,
                    reason: Reason::Errored,
                    reply: None,
                    error: ev.data["message"].as_str().map(str::to_owned),
                    permission: None,
                };
                let op = format!("subscription:{}:errored:{}", r.id, ev.seq);
                if deliver(&agents, &ctx, r, notice, op).await {
                    update(&ctx, &r.id, Some(format!("error:{}", ev.seq)), false).await;
                }
            }
            "agent.permission" => {
                let Some(request_id) = ev.data["request_id"].as_str() else {
                    continue;
                };
                let request = agents
                    .pending_permissions()
                    .await
                    .into_iter()
                    .find(|p| p.agent_id == target && p.request_id == request_id);
                let Some(request) = request else { continue };
                let notice = Notice {
                    target: target.clone(),
                    server: ctx.host_id.clone(),
                    title: agents
                        .get(&target)
                        .await
                        .map(|a| title_of(&a))
                        .unwrap_or_else(|_| target.clone()),
                    reason: Reason::NeedsPermission,
                    reply: None,
                    error: None,
                    permission: serde_json::to_value(&request).ok(),
                };
                let op = format!("subscription:{}:permission:{request_id}", r.id);
                deliver(&agents, &ctx, r, notice, op).await;
            }
            "agent.turn_finished" if ev.data["reason"] == "cancelled" => {
                let Ok(w) = agents.work(&target).await else {
                    continue;
                };
                if w.busy || w.agent.archived || w.agent.status != AgentStatus::Idle {
                    continue;
                }
                let notice = Notice {
                    target: target.clone(),
                    server: ctx.host_id.clone(),
                    title: title_of(&w.agent),
                    reason: Reason::Canceled,
                    reply: None,
                    error: None,
                    permission: None,
                };
                let op = format!("subscription:{}:canceled:{}", r.id, ev.seq);
                if deliver(&agents, &ctx, r, notice, op).await {
                    update(&ctx, &r.id, Some(format!("canceled:{}", ev.seq)), false).await;
                }
            }
            _ => {}
        }
    }
    recheck(&agents, &ctx).await;
}

pub(crate) fn start(agents: Arc<Agents>) {
    let ctx = agents.ctx.clone();
    remote::start(agents.clone());
    outbox::start(agents.clone());
    let recovery = agents.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
        loop {
            tokio::select! {
                _ = recovery.ctx.cancel.cancelled() => break,
                _ = tick.tick() => recheck(&recovery, &recovery.ctx).await,
            }
        }
    });
    agent_api::follow(
        &ctx,
        Listener::durable(LISTENER, KINDS).ordered(),
        move |ev| on_event(agents.clone(), ev),
    );
}

pub(crate) async fn archived(
    agents: Arc<Agents>,
    agent: Agent,
    was_active: bool,
    actor: Option<String>,
    dropped: Vec<(String, String)>,
) {
    let ctx = agents.ctx.clone();
    let me = agent_ref(&ctx.host_id, &agent.id);
    let (outgoing, incoming) = match (
        by_subscriber(&ctx, &me).await,
        by_target(&ctx, &agent.id).await,
    ) {
        (Ok(o), Ok(i)) => (o, i),
        (Err(e), _) | (_, Err(e)) => {
            tracing::warn!("agent subscriptions unreadable: {}", e.message);
            return;
        }
    };
    for r in &outgoing {
        if r.target.contains('/') {
            remote::retire(&ctx, r).await;
        } else {
            remove(&ctx, &r.id).await;
        }
    }
    let mut senders = BTreeSet::new();
    let title = title_of(&agent);
    let label = if title == agent.id {
        agent.id.clone()
    } else {
        format!("{} ({title})", agent.id)
    };
    for (subscriber, message) in dropped {
        if actor.as_ref() == Some(&subscriber) {
            continue;
        }
        senders.insert(subscriber.clone());
        let text = format!(
            "Agent {label} was archived before your queued message ({message}) was delivered.\n\nServer: {}",
            ctx.host_id
        );
        let from = NoticeFrom {
            agent_id: agent.id.clone(),
            title: title.clone(),
            event: Reason::Archived.event().to_owned(),
        };
        let op = format!("undelivered:{}:{message}", agent.id);
        outbox::enqueue(
            &agents,
            &ctx,
            None,
            &subscriber,
            outbox::Message {
                text,
                from,
                op,
                host: ctx.host_id.clone(),
            },
        )
        .await;
    }
    for r in &incoming {
        remove(&ctx, &r.id).await;
        if !was_active || actor.as_ref() == Some(&r.subscriber) || senders.contains(&r.subscriber) {
            continue;
        }
        let notice = Notice {
            target: agent.id.clone(),
            server: ctx.host_id.clone(),
            title: title_of(&agent),
            reason: Reason::Archived,
            reply: None,
            error: None,
            permission: None,
        };
        let op = format!("subscription:{}:closed", r.id);
        deliver(&agents, &ctx, r, notice, op).await;
    }
    recheck(&agents, &ctx).await;
}

#[derive(Deserialize, JsonSchema)]
struct TargetParams {
    /// The agent to subscribe to, on this host. Pass `host` to reach one on another host.
    id: String,
}

#[derive(Deserialize, JsonSchema)]
struct NoticeParams {
    /// The subscriber, an agent on this host.
    id: String,
    text: String,
    from: NoticeFrom,
    /// Idempotency key: the same notice is queued once.
    op: String,
}

/// One subscription, as `agent.subscription.list` shows it.
#[derive(Debug, Serialize, JsonSchema)]
struct SubscriptionView {
    /// The target agent's id on `host`.
    agent: String,
    host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<AgentStatus>,
    /// Background tasks plus subscribed agents with work on this host.
    #[serde(skip_serializing_if = "Option::is_none")]
    target_waiting_on: Option<usize>,
    /// Made by `agent.create` for the agent's parent.
    bound_to_parent: bool,
    created_at: Timestamp,
}

/// `agent.notice`'s answer.
#[derive(Debug, Serialize, JsonSchema)]
struct Delivered {
    /// The subscriber is archived or deleted: the subscription ends.
    gone: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Removed {
    removed: bool,
}

fn subscriber_of(caller: &Caller) -> ApiResult<String> {
    caller
        .agent_ref()
        .ok_or_else(|| ApiError::bad_request("only an agent can subscribe to agents"))
}

async fn view(agents: &Agents, ctx: &Ctx, r: Row) -> SubscriptionView {
    if let Some((host, id)) = r.target.split_once('/') {
        return SubscriptionView {
            host: host.to_owned(),
            agent: id.to_owned(),
            title: r.observation.as_ref().map(|o| o.title.clone()),
            status: r.observation.as_ref().map(|o| o.status),
            target_waiting_on: r.observation.map(|o| o.waiting_on),
            bound_to_parent: r.bound_to_parent,
            created_at: r.created_at,
        };
    }
    let agent = agents.get(&r.target).await.ok();
    let target_waiting_on = match &agent {
        Some(agent) => match agent_api::change_request_counts(ctx).await {
            Ok(watches) => waiting_on(agents, ctx, agent, false, &watches).await.ok(),
            Err(_) => None,
        },
        None => None,
    };
    SubscriptionView {
        target_waiting_on,
        title: agent.as_ref().map(title_of),
        status: agent.map(|a| a.status),
        agent: r.target,
        host: ctx.host_id.clone(),
        bound_to_parent: r.bound_to_parent,
        created_at: r.created_at,
    }
}

pub(crate) fn register(reg: &mut Registry, agents: Arc<Agents>) {
    remote::register(reg, agents.clone());
    let a = agents.clone();
    reg.method(
        "agent.subscription.add",
        MethodOpts::agent(
            "Subscribe to another agent: you get a notice in your queue when it finishes (once nothing it waits on still runs), errors, is cancelled, needs a permission, or is archived while working. Lasts until you unsubscribe or either agent is archived; survives daemon restarts",
        )
        .permission(Permission::WorkspaceRead)
        .mcp(),
        move |req, p: TargetParams| {
            let a = a.clone();
            async move {
                let me = subscriber_of(&req.caller)?;
                if me == agent_ref(&req.ctx.host_id, &p.id) {
                    return Err(ApiError::bad_request("an agent cannot subscribe to itself"));
                }
                let target = a.get(&p.id).await?;
                if target.archived {
                    return Err(ApiError::conflict(format!("agent {} is archived", p.id)));
                }
                let subscriber = me.clone();
                let id = p.id.clone();
                req.ctx.db.call(move |c| insert(c,&subscriber,&id,false)).await.map_err(internal)?;
                let rows = by_subscriber(&req.ctx, &me).await?;
                let r = rows
                    .into_iter()
                    .find(|r| r.target == p.id)
                    .ok_or_else(|| internal("subscription not saved"))?;
                Ok(view(&a, &req.ctx, r).await)
            }
        },
    );

    reg.method(
        "agent.subscription.remove",
        MethodOpts::agent(
            "Unsubscribe from an agent; `removed` is false when you were not subscribed",
        )
        .permission(Permission::WorkspaceRead)
        .mcp(),
        move |req, p: TargetParams| async move {
            let me = subscriber_of(&req.caller)?;
            let removed = unsubscribe(&req.ctx, &me, &p.id).await?;
            if removed && let Some(agents) = req.ctx.services.get::<Agents>() {
                recheck(&agents, &req.ctx).await;
            }
            Ok(Removed { removed })
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.subscription.list",
        MethodOpts::agent("The agents you subscribe to across hosts, with their status")
            .permission(Permission::WorkspaceRead)
            .mcp(),
        move |req, _: paseo_core::Empty| {
            let a = a.clone();
            async move {
                let me = subscriber_of(&req.caller)?;
                let mut out = Vec::new();
                for r in by_subscriber(&req.ctx, &me).await? {
                    out.push(view(&a, &req.ctx, r).await);
                }
                Ok(out)
            }
        },
    );

    let a = agents;
    reg.method(
        "agent.notice",
        MethodOpts::internal(
            "Queue an agent subscription's notice for an agent on this host (from the target's host)",
        ),
        move |req, p: NoticeParams| {
            let a = a.clone();
            async move {
                let Caller::Peer { host } = &req.caller else {
                    return Err(ApiError::forbidden("agent.notice is for cluster peers"));
                };
                if p.from.event != "closed" {
                    let subscriber=agent_ref(&req.ctx.host_id,&p.id);
                    let target=agent_ref(host,&p.from.agent_id);
                    if remote::retired(&req.ctx,&subscriber,&target,&p.op).await? {
                        return Ok(Delivered { gone: true });
                    }
                }
                match notify(&a, host, &p.id, p.text, p.from, p.op).await {
                    Ok(()) => Ok(Delivered { gone: false }),
                    Err(Undelivered::Gone) => Ok(Delivered { gone: true }),
                    Err(Undelivered::Failed(e)) => Err(e),
                }
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice(reason: Reason) -> Notice {
        Notice {
            target: "agt_1".into(),
            server: "hst_1".into(),
            title: "Fix tests".into(),
            reason,
            reply: None,
            error: None,
            permission: None,
        }
    }

    #[test]
    fn a_finished_notice_carries_the_reply() {
        let mut n = notice(Reason::Finished);
        n.reply = Some("  All green.  ".into());
        assert_eq!(
            notice_body(&n),
            "Agent agt_1 (Fix tests) finished.\n\nServer: hst_1\n\n<agent-response>\nAll green.\n</agent-response>"
        );
        assert_eq!(Reason::Finished.event(), "finished");
    }

    #[test]
    fn a_finished_turn_without_a_reply_has_no_response_section() {
        assert_eq!(
            notice_body(&notice(Reason::Finished)),
            "Agent agt_1 (Fix tests) finished.\n\nServer: hst_1"
        );
    }

    #[test]
    fn long_replies_and_errors_are_truncated() {
        let mut n = notice(Reason::Errored);
        n.error = Some("e".repeat(2005));
        n.reply = Some("r".repeat(4010));
        let body = notice_body(&n);
        assert!(body.contains(&format!("Error: {}\n[truncated 5 chars]", "e".repeat(2000))));
        assert!(body.contains(&format!(
            "{}\n[truncated 10 chars; use agent_timeline_get for the full response]",
            "r".repeat(4000)
        )));
        assert_eq!(Reason::Errored.event(), "errored");
    }

    #[test]
    fn an_error_shows_only_on_errored_and_canceled_notices() {
        let mut n = notice(Reason::Canceled);
        n.error = Some("boom".into());
        assert_eq!(
            notice_body(&n),
            "Agent agt_1 (Fix tests) was canceled.\n\nServer: hst_1\n\nError: boom"
        );
        assert_eq!(Reason::Canceled.event(), "errored");
        n.reason = Reason::Finished;
        assert!(!notice_body(&n).contains("boom"));
    }

    #[test]
    fn an_archived_notice_says_the_subscription_ended() {
        assert_eq!(
            notice_body(&notice(Reason::Archived)),
            "Agent agt_1 (Fix tests) was archived.\n\nServer: hst_1\n\nYour subscription to this agent has been removed."
        );
        assert_eq!(Reason::Archived.event(), "closed");
    }

    #[test]
    fn a_permission_notice_carries_the_request() {
        let mut n = notice(Reason::NeedsPermission);
        n.permission = Some(json!({"request_id": "req_1", "title": "Edit main.rs"}));
        let body = notice_body(&n);
        assert!(body.starts_with("Agent agt_1 (Fix tests) needs permission.\n\nServer: hst_1\n\nRespond with `agent_permission_respond`"), "{body}");
        assert!(body.contains("<permission-request>\n{"), "{body}");
        assert!(body.contains("\"request_id\": \"req_1\""), "{body}");
        assert_eq!(Reason::NeedsPermission.event(), "permission-required");
    }
}
