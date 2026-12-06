//! `thread.*` methods and the `threads` / `thread` topics.

use std::time::Duration;

use paseo_core::attention;
use paseo_core::protocol::types::AttentionKind;
use paseo_core::protocol::{CollectionDelta, code};
use paseo_core::{
    ApiError, ApiResult, Caller, Ctx, MethodOpts, Registry, Req, SubReq, Subscription, internal,
};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;

use crate::mentions::{self, Mention, USER};
use crate::store::{self, Range};
use crate::{AuthorKind, Member, Post, Thread};

/// Collection of [`Thread`] on this host.
pub const THREADS_TOPIC: &str = "threads";
/// `{id, after_seq?}`: collection of one thread's [`Post`]s.
pub const THREAD_TOPIC: &str = "thread";

const DEFAULT_LIMIT: usize = 200;
const MAX_PAGE: usize = 1000;
/// `thread.wait` default and cap, as for `agent.wait`.
const MAX_WAIT: Duration = Duration::from_secs(10 * 60);
/// Budget for one `agent.get` on an agent's host.
const AGENT_LOOKUP: Duration = Duration::from_secs(2);
/// Budget for queueing one mention's prompt.
const DELIVERY: Duration = Duration::from_secs(5);
/// Longest parent chain followed for the scope check.
const MAX_DEPTH: usize = 64;

// ---- params and results ----

#[derive(Serialize, Deserialize, JsonSchema)]
struct CreateParams {
    title: String,
    /// Workspace on this host the thread belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace: Option<String>,
    /// Agent ids or refs (`<host>/agt_…`; a bare id is on this host). Agents
    /// may list only themselves and their descendants; the creating agent is
    /// always a member.
    #[serde(default)]
    members: Vec<String>,
}

#[derive(Serialize, Deserialize, JsonSchema, Default)]
struct ListParams {
    /// List archived threads instead of live ones.
    #[serde(default)]
    archived: bool,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct GetParams {
    /// Thread id, host-qualified (`<host>/thr_…`) or local.
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<usize>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct GetResult {
    thread: Thread,
    posts: Vec<Post>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct PostParams {
    id: String,
    text: String,
    /// Extra mentions besides those written as `@…` in `text`: `user`, agent
    /// ids or refs, or member names.
    #[serde(default)]
    mentions: Vec<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct PostResult {
    post: Post,
    /// Agent refs a prompt was queued for.
    delivered: Vec<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct MemberParams {
    id: String,
    /// Agent id or ref.
    agent: String,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct IdParams {
    id: String,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct WaitParams {
    id: String,
    /// Return posts with a larger seq (the `last_seq` you have read).
    after_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeout_ms: Option<u64>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct WaitResult {
    /// New posts, oldest first (at most 200); empty on timeout.
    posts: Vec<Post>,
    timed_out: bool,
}

/// `agent.queue_prompt` (internal, `paseo-agents`) on the agent's host.
#[derive(Serialize, Deserialize, JsonSchema)]
struct DeliverParams {
    /// Agent id on the receiving host.
    id: String,
    text: String,
    /// Label shown in `agent.queue` and on the timeline (`thread:<thread id>`).
    sender: String,
}

#[derive(Deserialize, JsonSchema)]
struct TopicParams {
    id: String,
    /// Snapshot only posts with a larger seq; the client merges them into
    /// what it kept.
    #[serde(default)]
    after_seq: Option<u64>,
}

// ---- routing ----

/// Where a thread lives.
enum Loc {
    Local(String),
    Remote { host: String, id: String },
}

fn locate(ctx: &Ctx, id: &str) -> ApiResult<Loc> {
    let id = id.trim();
    let (host, local) = match id.split_once('/') {
        Some((h, i)) => (Some(h), i),
        None => (None, id),
    };
    if local.is_empty() || local.contains('/') {
        return Err(ApiError::bad_request(format!("bad thread id {id:?}")));
    }
    Ok(match host {
        Some(h) if !ctx.is_local_host(Some(h)) => Loc::Remote {
            host: h.into(),
            id: local.into(),
        },
        _ => Loc::Local(local.into()),
    })
}

/// Send the same call to the thread's host with the local id; the caller
/// travels along, so that host checks membership and scope.
async fn forward<P: Serialize, R: DeserializeOwned>(
    req: &Req,
    host: &str,
    id: &str,
    method: &str,
    params: &P,
) -> ApiResult<R> {
    let mut v = serde_json::to_value(params).map_err(internal)?;
    v["id"] = Value::String(id.into());
    let out = req.ctx.call(&req.caller, Some(host), method, v).await?;
    serde_json::from_value(out).map_err(internal)
}

macro_rules! local_or_forward {
    ($req:expr, $p:expr, $method:expr) => {
        match locate(&$req.ctx, &$p.id)? {
            Loc::Local(id) => id,
            Loc::Remote { host, id } => {
                return forward(&$req, &host, &id, $method, &$p).await;
            }
        }
    };
}

// ---- agents ----

struct AgentInfo {
    title: String,
    parent: Option<String>,
}

/// `agent.get` on the agent's host.
async fn agent_info(ctx: &Ctx, agent: &str) -> ApiResult<AgentInfo> {
    let (host, id) = agent
        .split_once('/')
        .ok_or_else(|| ApiError::bad_request(format!("bad agent ref {agent:?}")))?;
    let call = ctx.call(
        &Caller::Internal,
        Some(host),
        "agent.get",
        json!({ "id": id }),
    );
    let a = tokio::time::timeout(AGENT_LOOKUP, call)
        .await
        .map_err(|_| ApiError::unavailable(format!("host {host} did not answer for {agent}")))?
        .map_err(|e| ApiError::new(&e.code, format!("agent {agent}: {}", e.message)))?;
    Ok(AgentInfo {
        title: a["title"].as_str().unwrap_or(id).to_string(),
        parent: a["parent"].as_str().map(String::from),
    })
}

/// Agent scope (see `paseo_core::Caller`): `target` is `me` or descends from
/// it, following parent refs through other hosts.
async fn in_scope(ctx: &Ctx, me: &str, target: &str) -> bool {
    let mut cur = target.to_string();
    for _ in 0..MAX_DEPTH {
        if cur == me {
            return true;
        }
        match agent_info(ctx, &cur).await {
            Ok(AgentInfo {
                parent: Some(p), ..
            }) => cur = p,
            _ => return false,
        }
    }
    false
}

async fn check_scope(ctx: &Ctx, caller: &Caller, target: &str) -> ApiResult<()> {
    let Some(me) = caller.agent_ref() else {
        return Ok(());
    };
    if in_scope(ctx, &me, target).await {
        Ok(())
    } else {
        Err(ApiError::forbidden(format!(
            "agent {target} is not you or one of your child agents"
        )))
    }
}

/// Agents may use only threads they are members of.
fn check_member(caller: &Caller, members: &[Member]) -> ApiResult<()> {
    match caller.agent_ref() {
        Some(me) if !members.iter().any(|m| m.agent == me) => Err(ApiError::forbidden(
            "agents may use only threads they are members of",
        )),
        _ => Ok(()),
    }
}

/// Who the caller is, as a thread author: kind, id and display name.
async fn author(ctx: &Ctx, caller: &Caller, members: &[Member]) -> (AuthorKind, String, String) {
    match caller {
        Caller::Client { name } => (AuthorKind::User, USER.into(), name.clone()),
        Caller::Agent { agent_id, .. } => {
            let me = caller.agent_ref().unwrap_or_default();
            let name = match members.iter().find(|m| m.agent == me) {
                Some(m) => m.name.clone(),
                None => agent_info(ctx, &me)
                    .await
                    .map(|a| a.title)
                    .unwrap_or_else(|_| agent_id.clone()),
            };
            (AuthorKind::Agent, me, name)
        }
        Caller::Peer { .. } | Caller::Internal => {
            (AuthorKind::System, "daemon".into(), "daemon".into())
        }
    }
}

fn created_by(caller: &Caller) -> String {
    match caller {
        Caller::Client { .. } => USER.into(),
        Caller::Agent { .. } => caller.agent_ref().unwrap_or_default(),
        Caller::Peer { .. } | Caller::Internal => "daemon".into(),
    }
}

/// The one place a thread post reaches an agent: `agent.queue_prompt` on the
/// agent's host, which queues the prompt there through the normal queue (sent
/// at once when idle). Posting never interrupts. A registry call rather than a
/// crate dependency: feature crates never depend on each other.
async fn deliver(ctx: &Ctx, agent: &str, thread_id: &str, text: &str) -> ApiResult<()> {
    let (host, id) = agent
        .split_once('/')
        .ok_or_else(|| ApiError::bad_request(format!("bad agent ref {agent:?}")))?;
    let params = DeliverParams {
        id: id.into(),
        text: text.into(),
        sender: format!("thread:{thread_id}"),
    };
    let call = ctx.call(
        &Caller::Internal,
        Some(host),
        "agent.queue_prompt",
        serde_json::to_value(params).map_err(internal)?,
    );
    tokio::time::timeout(DELIVERY, call)
        .await
        .map_err(|_| ApiError::unavailable(format!("host {host} did not answer")))??;
    Ok(())
}

fn prompt_text(thread: &Thread, author: &str, text: &str) -> String {
    format!(
        "New post in thread \"{}\" from {author}:\n\n{text}\n\nReply with `thread.post` (id `{}`); read the thread with `thread.get`.",
        thread.title, thread.id
    )
}

// ---- reads ----

async fn load(ctx: &Ctx, id: &str) -> ApiResult<Thread> {
    store::get(ctx, id).await
}

async fn read_posts(ctx: &Ctx, id: &str, range: Range) -> ApiResult<Vec<Post>> {
    let (id, q) = (id.to_string(), paseo_core::agent_ref(&ctx.host_id, id));
    ctx.db
        .call(move |c| store::posts(c, &id, &q, range))
        .await
        .map_err(internal)
}

/// Write `f`'s changes and upsert the thread on `threads`; returns it.
async fn write_thread<F>(ctx: &Ctx, id: &str, f: F) -> ApiResult<Thread>
where
    F: FnOnce(&mut paseo_core::changes::ChangeTx<'_>) -> anyhow::Result<()> + Send + 'static,
{
    let (host, id) = (ctx.host_id.clone(), id.to_string());
    ctx.changes
        .write(move |tx| {
            f(tx)?;
            let t = store::thread(tx, &host, &id)?
                .ok_or_else(|| anyhow::anyhow!("thread {id} vanished"))?;
            tx.upsert(THREADS_TOPIC, &t)?;
            Ok(t)
        })
        .await
        .map_err(internal)
}

// ---- handlers ----

async fn create(req: Req, p: CreateParams) -> ApiResult<Thread> {
    let ctx = &req.ctx;
    let title = p.title.trim().to_string();
    if title.is_empty() {
        return Err(ApiError::bad_request("empty title"));
    }
    let workspace = p
        .workspace
        .map(|w| w.trim().to_string())
        .filter(|w| !w.is_empty());
    if let Some(w) = &workspace {
        ctx.check_workspace(&req.caller, w).await?;
        // Without a workspace service (crate tests) the id is taken on trust.
        if let Err(e) = ctx.workspace(w).await
            && e.code == code::NOT_FOUND
        {
            return Err(e);
        }
    }
    let mut refs: Vec<String> = req.caller.agent_ref().into_iter().collect();
    for m in &p.members {
        let r = mentions::agent_ref(&ctx.host_id, m.trim());
        if !refs.contains(&r) {
            refs.push(r);
        }
    }
    let now = paseo_core::ids::now_ms();
    let mut members = vec![];
    for r in refs {
        check_scope(ctx, &req.caller, &r).await?;
        let info = agent_info(ctx, &r).await?;
        members.push(Member {
            agent: r,
            name: info.title,
            joined_at: now,
        });
    }
    let row = store::Row {
        id: paseo_core::ids::new_id("thr"),
        title,
        workspace,
        created_by: created_by(&req.caller),
        archived: false,
        created_at: now,
    };
    let id = row.id.clone();
    let t = write_thread(ctx, &id.clone(), move |tx| {
        store::insert_thread(tx, &row)?;
        for m in &members {
            store::add_member(tx, &row.id, m)?;
        }
        Ok(())
    })
    .await?;
    tracing::info!(thread = %id, by = %req.caller.name(), "thread created");
    Ok(t)
}

async fn list(req: Req, p: ListParams) -> ApiResult<Vec<Thread>> {
    let mut out = store::list(&req.ctx, p.archived).await?;
    if let Some(me) = req.caller.agent_ref() {
        out.retain(|t| t.members.iter().any(|m| m.agent == me));
    }
    Ok(out)
}

async fn get(req: Req, p: GetParams) -> ApiResult<GetResult> {
    let id = local_or_forward!(req, p, "thread.get");
    let thread = load(&req.ctx, &id).await?;
    check_member(&req.caller, &thread.members)?;
    let limit = p.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_PAGE);
    let range = match p.after_seq {
        Some(after) => Range::After(after, limit),
        None => Range::Latest(limit),
    };
    let posts = read_posts(&req.ctx, &id, range).await?;
    Ok(GetResult { thread, posts })
}

async fn post(req: Req, p: PostParams) -> ApiResult<PostResult> {
    let id = local_or_forward!(req, p, "thread.post");
    let ctx = req.ctx.clone();
    if p.text.trim().is_empty() {
        return Err(ApiError::bad_request("empty post"));
    }
    let thread = load(&ctx, &id).await?;
    if thread.archived {
        return Err(ApiError::conflict(format!("thread {id} is archived")));
    }
    check_member(&req.caller, &thread.members)?;
    let (kind, author_id, author_name) = author(&ctx, &req.caller, &thread.members).await;

    // Written mentions that cannot be resolved or delivered are plain text;
    // explicit ones must work.
    let mut found: Vec<(Mention, bool)> = mentions::parse(&p.text, &thread.members, &ctx.host_id)
        .into_iter()
        .map(|m| (m, false))
        .collect();
    for s in &p.mentions {
        let m = mentions::resolve_one(s, &thread.members, &ctx.host_id)
            .ok_or_else(|| ApiError::bad_request(format!("unknown mention {s:?}")))?;
        match found.iter_mut().find(|(f, _)| *f == m) {
            Some(f) => f.1 = true,
            None => found.push((m, true)),
        }
    }
    let now = paseo_core::ids::now_ms();
    let mut joins: Vec<Member> = vec![];
    let mut resolved: Vec<String> = vec![];
    for (m, explicit) in found {
        let r = match m {
            Mention::User => {
                resolved.push(USER.into());
                continue;
            }
            Mention::Agent(r) => r,
        };
        if !thread.members.iter().any(|x| x.agent == r) {
            // A mentioned non-member joins, so it can reply. Agents may add
            // only themselves and their descendants.
            let joined = match check_scope(&ctx, &req.caller, &r).await {
                Ok(()) => agent_info(&ctx, &r).await,
                Err(e) => Err(e),
            };
            match joined {
                Ok(info) => joins.push(Member {
                    agent: r.clone(),
                    name: info.title,
                    joined_at: now,
                }),
                Err(e) if explicit => return Err(e),
                Err(_) => continue,
            }
        }
        resolved.push(r);
    }

    let mut post = Post {
        id: String::new(),
        thread: thread.id.clone(),
        seq: 0,
        author_kind: kind,
        author_id: author_id.clone(),
        author_name: author_name.clone(),
        text: p.text.clone(),
        mentions: resolved.clone(),
        created_at: now,
    };
    let (host, lid) = (ctx.host_id.clone(), id.clone());
    let (post, thread) = ctx
        .changes
        .write(move |tx| {
            for m in &joins {
                store::add_member(tx, &lid, m)?;
            }
            store::insert_post(tx, &lid, &mut post)?;
            tx.emit(THREAD_TOPIC, &lid, CollectionDelta::upsert(&post)?)?;
            let t = store::thread(tx, &host, &lid)?
                .ok_or_else(|| anyhow::anyhow!("thread {lid} vanished"))?;
            tx.upsert(THREADS_TOPIC, &t)?;
            Ok((post, t))
        })
        .await
        .map_err(internal)?;

    // Attention: the user's own posts clear it.
    if kind == AuthorKind::User {
        attention::clear(
            &ctx,
            None,
            Some(id.clone()),
            Some(AttentionKind::ThreadPost),
        )
        .await?;
    } else if resolved.iter().any(|m| m == USER)
        || (thread.created_by == USER && !ctx.is_watched(&id))
    {
        let title = format!("{author_name} in {}", thread.title);
        attention::raise(
            &ctx,
            AttentionKind::ThreadPost,
            &id,
            thread.workspace.as_deref().unwrap_or_default(),
            &title,
        )
        .await?;
    }

    let text = prompt_text(&thread, &author_name, &post.text);
    let mut delivered = vec![];
    for r in resolved.iter().filter(|r| *r != USER && **r != author_id) {
        match deliver(&ctx, r, &id, &text).await {
            Ok(()) => delivered.push(r.clone()),
            Err(e) => tracing::warn!(thread = %id, agent = %r, "thread mention not delivered: {e}"),
        }
    }
    Ok(PostResult { post, delivered })
}

async fn join(req: Req, mut p: MemberParams) -> ApiResult<Thread> {
    // Qualify a bare agent id here: it names an agent on the host the caller
    // asked, not on the thread's host the call may be forwarded to.
    p.agent = mentions::agent_ref(&req.ctx.host_id, p.agent.trim());
    let id = local_or_forward!(req, p, "thread.join");
    let ctx = req.ctx.clone();
    let thread = load(&ctx, &id).await?;
    if thread.archived {
        return Err(ApiError::conflict(format!("thread {id} is archived")));
    }
    check_member(&req.caller, &thread.members)?;
    let agent = mentions::agent_ref(&ctx.host_id, p.agent.trim());
    check_scope(&ctx, &req.caller, &agent).await?;
    let info = agent_info(&ctx, &agent).await?;
    let m = Member {
        agent,
        name: info.title,
        joined_at: paseo_core::ids::now_ms(),
    };
    let lid = id.clone();
    write_thread(&ctx, &id, move |tx| store::add_member(tx, &lid, &m)).await
}

async fn leave(req: Req, mut p: MemberParams) -> ApiResult<Thread> {
    // Qualify a bare agent id here: it names an agent on the host the caller
    // asked, not on the thread's host the call may be forwarded to.
    p.agent = mentions::agent_ref(&req.ctx.host_id, p.agent.trim());
    let id = local_or_forward!(req, p, "thread.leave");
    let ctx = req.ctx.clone();
    let thread = load(&ctx, &id).await?;
    let agent = mentions::agent_ref(&ctx.host_id, p.agent.trim());
    if !thread.members.iter().any(|m| m.agent == agent) {
        return Err(ApiError::not_found(format!(
            "{agent} is not a member of thread {id}"
        )));
    }
    check_scope(&ctx, &req.caller, &agent).await?;
    let lid = id.clone();
    write_thread(&ctx, &id, move |tx| store::remove_member(tx, &lid, &agent)).await
}

async fn archive(req: Req, p: IdParams) -> ApiResult<Thread> {
    let id = local_or_forward!(req, p, "thread.archive");
    let ctx = req.ctx.clone();
    let thread = load(&ctx, &id).await?;
    if let Some(me) = req.caller.agent_ref()
        && thread.created_by != me
    {
        return Err(ApiError::forbidden(
            "agents may archive only threads they created",
        ));
    }
    let lid = id.clone();
    let t = write_thread(&ctx, &id, move |tx| store::set_archived(tx, &lid, true)).await?;
    attention::clear(&ctx, None, Some(id), Some(AttentionKind::ThreadPost)).await?;
    Ok(t)
}

async fn wait(req: Req, p: WaitParams) -> ApiResult<WaitResult> {
    let id = local_or_forward!(req, p, "thread.wait");
    let ctx = req.ctx.clone();
    // Listen before reading, so a post in between is not missed.
    let mut rx = ctx.changes.listen();
    let thread = load(&ctx, &id).await?;
    check_member(&req.caller, &thread.members)?;
    let timeout = p
        .timeout_ms
        .map(Duration::from_millis)
        .unwrap_or(MAX_WAIT)
        .min(MAX_WAIT);
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let posts = read_posts(&ctx, &id, Range::After(p.after_seq, DEFAULT_LIMIT)).await?;
        if !posts.is_empty() {
            return Ok(WaitResult {
                posts,
                timed_out: false,
            });
        }
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Err(_) | Ok(Err(RecvError::Closed)) => {
                    return Ok(WaitResult {
                        posts: vec![],
                        timed_out: true,
                    });
                }
                Ok(Err(RecvError::Lagged(_))) => break,
                Ok(Ok(c)) if c.topic == THREAD_TOPIC && c.key == id => break,
                Ok(Ok(_)) => {}
            }
        }
    }
}

async fn subscribe_thread(req: SubReq) -> ApiResult<Subscription> {
    let p: TopicParams = serde_json::from_value(req.params.clone())
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let id = match locate(&req.ctx, &p.id)? {
        Loc::Local(id) => id,
        Loc::Remote { host, id } => {
            let mut params = req.params.clone();
            params["id"] = Value::String(id);
            return req
                .ctx
                .subscribe(&req.caller, Some(&host), THREAD_TOPIC, params, req.from)
                .await;
        }
    };
    load(&req.ctx, &id).await?;
    let ctx = req.ctx.clone();
    let sid = id.clone();
    let snap = Box::pin(async move {
        let range = match p.after_seq {
            Some(after) => Range::After(after, MAX_PAGE),
            None => Range::Latest(MAX_PAGE),
        };
        serde_json::to_value(read_posts(&ctx, &sid, range).await?).map_err(internal)
    });
    let mut sub = req
        .ctx
        .changes
        .subscribe(THREAD_TOPIC, Some(&id), req.from, snap)
        .await?;
    // A watched thread raises no attention for unmentioned posts.
    sub.watch = Some(id);
    Ok(sub)
}

pub fn register(reg: &mut Registry) {
    reg.method(
        "thread.create",
        MethodOpts::agent("Create a shared thread; agents may add only themselves and their descendants as members").mcp(),
        create,
    );
    reg.method(
        "thread.list",
        MethodOpts::agent("Threads on this host (agents: those they are members of)").mcp(),
        list,
    );
    reg.method(
        "thread.get",
        MethodOpts::agent("A thread and its posts: the latest `limit`, or those after `after_seq`")
            .mcp(),
        get,
    );
    reg.method(
        "thread.post",
        MethodOpts::agent(
            "Post in a thread; mentioned agents get a queued prompt, nobody is interrupted",
        )
        .mcp(),
        post,
    );
    reg.method(
        "thread.join",
        MethodOpts::agent("Add an agent to a thread").mcp(),
        join,
    );
    reg.method(
        "thread.leave",
        MethodOpts::agent("Remove an agent from a thread").mcp(),
        leave,
    );
    reg.method(
        "thread.archive",
        MethodOpts::agent("Archive a thread; it takes no more posts").mcp(),
        archive,
    );
    reg.method(
        "thread.wait",
        MethodOpts::agent("Wait for posts after `after_seq` (or the timeout); returns them").mcp(),
        wait,
    );
    reg.topic::<paseo_core::Empty, _, _>(
        THREADS_TOPIC,
        MethodOpts::client("Threads on this host: snapshot then upsert deltas"),
        |req| async move {
            let ctx = req.ctx.clone();
            let snap = Box::pin(async move {
                let mut all = store::list(&ctx, false).await?;
                all.extend(store::list(&ctx, true).await?);
                serde_json::to_value(all).map_err(internal)
            });
            req.ctx
                .changes
                .subscribe(THREADS_TOPIC, Some(""), req.from, snap)
                .await
        },
    );
    reg.topic_events::<Vec<Thread>, paseo_core::protocol::CollectionChange<Thread>>(THREADS_TOPIC);
    reg.topic::<TopicParams, _, _>(
        THREAD_TOPIC,
        MethodOpts::client("One thread's posts: snapshot (after `after_seq`) then upsert deltas"),
        subscribe_thread,
    );
    reg.topic_events::<Vec<Post>, paseo_core::protocol::CollectionChange<Post>>(THREAD_TOPIC);
}

#[cfg(test)]
mod tests;
