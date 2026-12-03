//! Registered methods and topics (API.md, "agents").

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use paseo_core::{ApiError, ApiResult, Caller, Ctx, Empty, MethodOpts, Registry, internal};
use paseo_protocol::types::{Agent, TimelineItem};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::lineage::Lineage;
use crate::providers::ProviderInfo;
use crate::runtime::{
    AGENTS_TOPIC, AgentRt, Agents, ConfigOption, Image, NewAgent, PendingPermission, Prompt,
    Source, TIMELINE_TOPIC, merge_live,
};
use crate::sessions::{self, ProviderSession};
use crate::store::{self, Page};

/// How long `provider.list` waits for the catalog probes it starts.
const PROBE_WAIT: Duration = Duration::from_secs(15);
/// `agent.wait` without `timeout_ms`.
const DEFAULT_WAIT: Duration = Duration::from_secs(10 * 60);
const DEFAULT_TIMELINE_LIMIT: u64 = 200;
/// Largest `limit` of `agent.timeline.page`.
const MAX_PAGE: u64 = 1000;

#[derive(Deserialize, JsonSchema)]
struct WorkspaceIdParams {
    workspace_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct IdParams {
    id: String,
}

#[derive(Deserialize, JsonSchema)]
struct ProviderListParams {
    /// `false`: answer from the cache without starting catalog probes.
    #[serde(default)]
    probe: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct CreateParams {
    workspace_id: String,
    provider: String,
    /// Sent as the first prompt right away.
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    title: Option<String>,
    /// Session config options, applied at session start like `agent.set_option`:
    /// `{"thought_level": "high"}`.
    #[serde(default)]
    options: store::Options,
    /// Parent agent, `<host>/<agent id>` (a bare id means this host). Agents
    /// creating children always get themselves.
    #[serde(default)]
    parent: Option<String>,
    /// Idempotency key: a retried create with the same `op` returns the
    /// agent the first call made instead of making another.
    #[serde(default)]
    op: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct ListParams {
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    archived: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct PromptParams {
    id: String,
    text: String,
    #[serde(default)]
    images: Vec<Image>,
    /// Idempotency key: a retried prompt with the same `op` returns the
    /// first call's result instead of sending again.
    #[serde(default)]
    op: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct RespondParams {
    id: String,
    request_id: String,
    option_id: String,
    /// For a question item (`data.question`) with `option_id` `submit`:
    /// the answer to each question, keyed by its question text.
    #[serde(default)]
    answers: Option<std::collections::BTreeMap<String, String>>,
}

#[derive(Deserialize, JsonSchema)]
struct RenameParams {
    id: String,
    title: String,
}

#[derive(Deserialize, JsonSchema)]
struct ModelParams {
    id: String,
    model: String,
}

#[derive(Deserialize, JsonSchema)]
struct ModeParams {
    id: String,
    mode: String,
}

#[derive(Deserialize, JsonSchema)]
struct OptionParams {
    id: String,
    /// A config option's id, or its category (`thought_level`).
    key: String,
    value: String,
}

#[derive(Serialize, JsonSchema)]
struct OptionsList {
    /// Empty until the agent's adapter has started once.
    options: Vec<ConfigOption>,
}

#[derive(Deserialize, JsonSchema)]
struct WaitParams {
    id: String,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
struct TimelineParams {
    id: String,
    /// Only items with a larger index, oldest first. Without it: the latest `limit` items.
    #[serde(default)]
    after: Option<u64>,
    #[serde(default)]
    limit: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
struct PageParams {
    id: String,
    /// Only items with a smaller index. Without it: the newest items.
    #[serde(default)]
    before: Option<u64>,
    /// Default 200, at most 1000.
    #[serde(default)]
    limit: Option<u64>,
}

#[derive(Serialize, JsonSchema)]
struct TimelinePage {
    /// Oldest first.
    items: Vec<TimelineItem>,
    /// Older items exist: ask again with `before` = the first item's index.
    has_more: bool,
}

#[derive(Deserialize, JsonSchema)]
struct TimelineSubParams {
    id: String,
    /// Resume: the snapshot holds only items with a larger `rev` (plus the
    /// one still streaming); merge them by id into what you kept.
    #[serde(default)]
    since_rev: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
struct OptIdParams {
    #[serde(default)]
    id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct ImportParams {
    provider: String,
    session_id: String,
    workspace_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct SessionsParams {
    /// Sessions run in this workspace's directory. Give this or `cwd`.
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    /// Only this provider's sessions (`claude` or `codex`).
    #[serde(default)]
    provider: Option<String>,
    /// Default 20.
    #[serde(default)]
    limit: Option<usize>,
}

/// Default `limit` of `agent.sessions.list`.
const DEFAULT_SESSIONS: usize = 20;
/// Largest `limit` of `agent.sessions.list`.
const MAX_SESSIONS: usize = 200;

/// The agent, if `caller` may touch it (the agent-scope rule on `Caller`).
/// The lock `agent.create` (keyed by workspace) and `agent.prompt` (keyed
/// by `prompt:<agent id>`) hold while they look up and record an `op`.
fn op_lock(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    > = std::sync::LazyLock::new(Default::default);
    let mut all = paseo_core::lock(&LOCKS);
    // Drop locks nobody holds or waits on.
    all.retain(|_, l| Arc::strong_count(l) > 1);
    all.entry(key.to_string()).or_default().clone()
}

async fn scoped(ctx: &Ctx, agents: &Agents, caller: &Caller, id: &str) -> ApiResult<Arc<AgentRt>> {
    let rt = agents.get(id).await?;
    if !ctx.allows_workspace(caller, &rt.agent().workspace_id).await {
        return Err(ApiError::forbidden(format!(
            "agent {id} is outside your scope"
        )));
    }
    Ok(rt)
}

/// Where a prompt comes from: another agent's prompts go in an envelope.
async fn source(ctx: &Ctx, agents: &Agents, caller: &Caller) -> Option<Source> {
    let Caller::Agent { agent_id, host, .. } = caller else {
        return None;
    };
    let title = if host == &ctx.host_id {
        agents.get(agent_id).await.ok().map(|rt| rt.agent().title)
    } else {
        None
    };
    Some(Source {
        host: host.clone(),
        agent_id: agent_id.clone(),
        title,
    })
}

/// The calling agent's own record, on whichever host it lives.
async fn caller_agent(ctx: &Ctx, agents: &Agents, caller: &Caller) -> Option<Agent> {
    let Caller::Agent { agent_id, host, .. } = caller else {
        return None;
    };
    if host == &ctx.host_id {
        return agents.get(agent_id).await.ok().map(|rt| rt.agent());
    }
    let v = ctx
        .call(caller, Some(host), "agent.get", json!({ "id": agent_id }))
        .await
        .ok()?;
    serde_json::from_value(v).ok()
}

/// The mode a new agent starts in. Clients choose freely. An agent's child
/// runs in the agent's own mode (same provider) or the provider's default
/// (another provider): anything else could skip the permission prompts the
/// agent runs under, so asking for it is `forbidden`.
async fn child_mode(
    ctx: &Ctx,
    agents: &Agents,
    caller: &Caller,
    provider: &str,
    mode: Option<String>,
) -> ApiResult<Option<String>> {
    if !caller.is_agent() {
        return Ok(mode);
    }
    let Some(me) = caller_agent(ctx, agents, caller).await else {
        return Err(ApiError::forbidden(
            "could not look up the calling agent to check the child's mode",
        ));
    };
    let inherited = if me.provider == provider {
        me.mode
    } else {
        None
    };
    if mode.is_some() && mode != inherited {
        return Err(ApiError::forbidden(
            "agents may not choose a mode for their children other than their own",
        ));
    }
    Ok(inherited)
}

/// Where an agent may start a child: a workspace already in its scope, or,
/// on its own host, any workspace of its own project. The child records the
/// caller as parent, which keeps that workspace in the caller's scope.
async fn check_child_workspace(ctx: &Ctx, caller: &Caller, workspace_id: &str) -> ApiResult<()> {
    let Caller::Agent {
        workspace_id: own,
        host,
        ..
    } = caller
    else {
        return Ok(());
    };
    if ctx.allows_workspace(caller, workspace_id).await {
        return Ok(());
    }
    if host == &ctx.host_id {
        let target = ctx.workspace(workspace_id).await?;
        let mine = ctx.workspace(own).await?;
        if mine.project_id == target.project_id {
            return Ok(());
        }
    }
    Err(ApiError::forbidden(format!(
        "agents may start children only in their own project or in workspaces in their scope, not {workspace_id}"
    )))
}

/// Agents may prompt, cancel, rename, archive, unarchive or delete only
/// their own descendants: a sibling or a parent may run in a more
/// permissive mode than the caller.
async fn check_descendant(ctx: &Ctx, caller: &Caller, target: &str) -> ApiResult<()> {
    let Some(me) = caller.agent_ref() else {
        return Ok(());
    };
    if Lineage::load(ctx).await?.is_descendant(&me, target).await {
        return Ok(());
    }
    Err(ApiError::forbidden(format!(
        "agent {target} is not one of your child agents"
    )))
}

pub fn register(reg: &mut Registry, agents: Arc<Agents>) {
    let a = agents.clone();
    reg.method(
        "provider.list",
        MethodOpts::agent("Agent providers with availability and last-seen models and modes").mcp(),
        move |_req, p: ProviderListParams| {
            let a = a.clone();
            async move {
                if p.probe.unwrap_or(true) {
                    a.probe_catalogs(PROBE_WAIT).await;
                }
                ApiResult::<Vec<ProviderInfo>>::Ok(a.providers.list().await)
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.create",
        MethodOpts::agent("Create an agent in a workspace, optionally sending a first prompt")
            .mcp(),
        move |req, p: CreateParams| {
            let a = a.clone();
            async move {
                check_child_workspace(&req.ctx, &req.caller, &p.workspace_id).await?;
                if req.caller.is_agent() && p.options.contains_key("mode") {
                    return Err(ApiError::forbidden(
                        "agents may not set their children's mode through options",
                    ));
                }
                let mode = child_mode(&req.ctx, &a, &req.caller, &p.provider, p.mode).await?;
                let parent = match req.caller.agent_ref() {
                    Some(me) => Some(me),
                    None => p.parent.map(|p| {
                        if p.contains('/') {
                            p
                        } else {
                            paseo_core::agent_ref(&req.ctx.host_id, &p)
                        }
                    }),
                };
                // Held until the row exists, so a concurrent retry with the same `op` finds it.
                let lock = op_lock(&p.workspace_id);
                let op = p.op.as_deref().map(str::trim).filter(|o| !o.is_empty());
                let held = match op {
                    Some(_) => Some(lock.lock().await),
                    None => None,
                };
                if let Some(op) = op
                    && let Some(existing) = store::agent_by_op(&req.ctx, op).await?
                {
                    if existing.workspace_id != p.workspace_id {
                        return Err(ApiError::conflict(format!(
                            "op {op:?} already created an agent in another workspace"
                        )));
                    }
                    return Ok(a.get(&existing.id).await?.agent());
                }
                let rt = a
                    .create(NewAgent {
                        workspace_id: p.workspace_id.clone(),
                        provider: p.provider,
                        title: p.title.filter(|t| !t.trim().is_empty()),
                        model: p.model,
                        mode,
                        parent,
                        session_id: None,
                        options: p.options,
                        create_op: op.map(String::from),
                    })
                    .await?;
                drop(held);
                if let Some(text) = p.prompt.filter(|t| !t.trim().is_empty()) {
                    rt.prompt(Prompt {
                        text,
                        images: vec![],
                        sender: req.caller.name().to_string(),
                        source: source(&req.ctx, &a, &req.caller).await,
                    })
                    .await?;
                }
                ApiResult::<Agent>::Ok(rt.agent())
            }
        },
    );

    reg.method(
        "agent.list",
        MethodOpts::agent("List agents, optionally by workspace and archived state").mcp(),
        move |req, p: ListParams| async move {
            if let Some(ws) = &p.workspace_id {
                req.ctx.check_workspace(&req.caller, ws).await?;
            }
            let mut all = store::list_agents(&req.ctx, p.workspace_id, p.archived).await?;
            req.ctx
                .retain_in_scope(&req.caller, &mut all, |a| &a.workspace_id)
                .await;
            ApiResult::<Vec<Agent>>::Ok(all)
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.get",
        MethodOpts::agent("One agent: its status, provider, model, mode and title").mcp(),
        move |req, p: IdParams| {
            let a = a.clone();
            async move {
                ApiResult::<Agent>::Ok(scoped(&req.ctx, &a, &req.caller, &p.id).await?.agent())
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.prompt",
        MethodOpts::agent("Send a prompt; queued while a turn runs").mcp(),
        move |req, p: PromptParams| {
            let a = a.clone();
            async move {
                if p.text.trim().is_empty() && p.images.is_empty() {
                    return Err(ApiError::bad_request("empty prompt"));
                }
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                check_descendant(&req.ctx, &req.caller, &p.id).await?;
                // Held until the result is recorded, so a concurrent retry finds it.
                let lock = op_lock(&format!("prompt:{}", p.id));
                let op = p.op.as_deref().map(str::trim).filter(|o| !o.is_empty());
                let _held = match op {
                    Some(op) => {
                        let held = lock.lock().await;
                        if let Some(first) = store::prompt_op(&req.ctx, &p.id, op).await? {
                            return serde_json::from_value(first).map_err(internal);
                        }
                        Some(held)
                    }
                    None => None,
                };
                let res = rt
                    .prompt(Prompt {
                        text: p.text,
                        images: p.images,
                        sender: req.caller.name().to_string(),
                        source: source(&req.ctx, &a, &req.caller).await,
                    })
                    .await?;
                if let Some(op) = op {
                    let v = serde_json::to_value(&res).map_err(internal)?;
                    store::save_prompt_op(&req.ctx, &p.id, op, &v).await?;
                }
                Ok(res)
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.cancel",
        MethodOpts::agent("Cancel the running turn and drop queued prompts").mcp(),
        move |req, p: IdParams| {
            let a = a.clone();
            async move {
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                check_descendant(&req.ctx, &req.caller, &p.id).await?;
                rt.cancel(req.caller.name()).await?;
                ApiResult::<Agent>::Ok(rt.agent())
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.permission.respond",
        MethodOpts::client("Answer a permission request with one of its options"),
        move |req, p: RespondParams| {
            let a = a.clone();
            async move {
                let rt = a.get(&p.id).await?;
                rt.respond(
                    &p.request_id,
                    &p.option_id,
                    p.answers.as_ref(),
                    req.caller.name(),
                )
                .await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.set_model",
        MethodOpts::client("Switch the agent's model"),
        move |_req, p: ModelParams| {
            let a = a.clone();
            async move { a.get(&p.id).await?.set_model(&p.model).await }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.set_mode",
        MethodOpts::client("Switch the agent's mode"),
        move |_req, p: ModeParams| {
            let a = a.clone();
            async move { a.get(&p.id).await?.set_mode(&p.mode).await }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.set_option",
        MethodOpts::client(
            "Set a session config option such as the thinking level: `key` is its id or category",
        ),
        move |_req, p: OptionParams| {
            let a = a.clone();
            async move { a.get(&p.id).await?.set_option(&p.key, &p.value).await }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.options.list",
        MethodOpts::client("The session config options the agent's adapter offers"),
        move |_req, p: IdParams| {
            let a = a.clone();
            async move {
                let options = a.get(&p.id).await?.options().await;
                ApiResult::Ok(OptionsList { options })
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.archive",
        MethodOpts::agent(
            "Archive an agent and its children in the same workspace: stops their processes and revokes their tokens",
        )
        .mcp(),
        move |req, p: IdParams| {
            let a = a.clone();
            async move {
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                check_descendant(&req.ctx, &req.caller, &p.id).await?;
                a.archive(&rt).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.archive_workspace",
        MethodOpts::internal("Archive every live agent in a workspace (workspace.archive)"),
        move |_req, p: WorkspaceIdParams| {
            let a = a.clone();
            async move {
                let archived = a.archive_workspace(&p.workspace_id).await?;
                Ok::<_, ApiError>(serde_json::json!({ "archived": archived }))
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.unarchive",
        MethodOpts::agent("Restore an archived agent"),
        move |req, p: IdParams| {
            let a = a.clone();
            async move {
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                check_descendant(&req.ctx, &req.caller, &p.id).await?;
                rt.unarchive().await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.rename",
        MethodOpts::agent("Set an agent's title").mcp(),
        move |req, p: RenameParams| {
            let a = a.clone();
            async move {
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                check_descendant(&req.ctx, &req.caller, &p.id).await?;
                rt.rename(&p.title).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.delete",
        MethodOpts::agent("Delete an archived agent and its timeline").mcp(),
        move |req, p: IdParams| {
            let a = a.clone();
            async move {
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                check_descendant(&req.ctx, &req.caller, &p.id).await?;
                a.delete(&rt).await?;
                Ok::<_, ApiError>(json!({ "deleted": p.id }))
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.wait",
        MethodOpts::agent(
            "Wait until the agent is not running (or the timeout passes); returns it",
        )
        .mcp(),
        move |req, p: WaitParams| {
            let a = a.clone();
            async move {
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                let timeout = p
                    .timeout_ms
                    .map(Duration::from_millis)
                    .unwrap_or(DEFAULT_WAIT);
                ApiResult::<Agent>::Ok(rt.wait(Some(timeout)).await)
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.timeline.get",
        MethodOpts::agent(
            "Timeline items of an agent, oldest first: the latest `limit`, or those after `after`",
        )
        .mcp(),
        move |req, p: TimelineParams| {
            let a = a.clone();
            async move {
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                let limit = p.limit.unwrap_or(DEFAULT_TIMELINE_LIMIT).clamp(1, MAX_PAGE);
                let page = match p.after {
                    Some(after) => Page::After(Some(after), Some(limit)),
                    None => Page::Before(None, limit),
                };
                rt.items(page).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.timeline.page",
        MethodOpts::agent(
            "Page back through a timeline: up to `limit` items before index `before`, oldest first",
        ),
        move |req, p: PageParams| {
            let a = a.clone();
            async move {
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                let limit = p.limit.unwrap_or(DEFAULT_TIMELINE_LIMIT).clamp(1, MAX_PAGE);
                // One extra tells whether there is more.
                let mut items = rt.items(Page::Before(p.before, limit + 1)).await?;
                let has_more = items.len() as u64 > limit;
                if has_more {
                    items.remove(0);
                }
                ApiResult::Ok(TimelinePage { items, has_more })
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.permissions",
        MethodOpts::agent(
            "Permission requests waiting for an answer, oldest first: of one agent, or of all",
        )
        .mcp(),
        move |req, p: OptIdParams| {
            let a = a.clone();
            async move {
                let pending: Vec<PendingPermission> = match &p.id {
                    Some(id) => {
                        scoped(&req.ctx, &a, &req.caller, id)
                            .await?
                            .pending_permissions()
                            .await
                    }
                    None => {
                        let mut visible = vec![];
                        for pp in a.pending_permissions().await {
                            if scoped(&req.ctx, &a, &req.caller, &pp.agent_id)
                                .await
                                .is_ok()
                            {
                                visible.push(pp);
                            }
                        }
                        visible
                    }
                };
                ApiResult::Ok(pending)
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.import",
        MethodOpts::client("Adopt a provider session started outside Paseo, with its history"),
        move |req, p: ImportParams| {
            let a = a.clone();
            async move {
                // Claude Code and Codex keep transcripts we can read: the
                // session must have run in the workspace's directory.
                let env = a.providers.env(&p.provider);
                let lookup = |k: &str| env.get(k).cloned().or_else(|| std::env::var(k).ok());
                if let Some(dir) = sessions::state_dir(&p.provider, &lookup) {
                    let cwd = req.ctx.workspace(&p.workspace_id).await?.path;
                    let (provider, id) = (p.provider.clone(), p.session_id.clone());
                    let found = tokio::task::spawn_blocking(move || {
                        sessions::ran_in(&provider, &dir, std::path::Path::new(&cwd), &id)
                    })
                    .await
                    .map_err(internal)?;
                    if !found {
                        return Err(ApiError::bad_request(format!(
                            "no {} session {} in this workspace's directory",
                            p.provider, p.session_id
                        )));
                    }
                }
                a.import(NewAgent {
                    workspace_id: p.workspace_id,
                    provider: p.provider,
                    title: None,
                    model: None,
                    mode: None,
                    parent: None,
                    session_id: Some(p.session_id),
                    options: Default::default(),
                    create_op: None,
                })
                .await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.sessions.list",
        MethodOpts::client(
            "Recent Claude Code and Codex sessions in a directory that no agent here has adopted, newest first (for agent.import)",
        ),
        move |req, p: SessionsParams| {
            let a = a.clone();
            async move {
                let cwd = match (p.cwd, p.workspace_id) {
                    (Some(cwd), _) => cwd,
                    (None, Some(ws)) => req.ctx.workspace(&ws).await?.path,
                    (None, None) => {
                        return Err(ApiError::bad_request("give workspace_id or cwd"));
                    }
                };
                if let Some(id) = &p.provider
                    && !a.providers.exists(id)
                {
                    return Err(ApiError::bad_request(format!("unknown provider {id}")));
                }
                let limit = p.limit.unwrap_or(DEFAULT_SESSIONS).clamp(1, MAX_SESSIONS);
                let wanted: Vec<_> = a
                    .providers
                    .ids()
                    .into_iter()
                    .filter(|id| p.provider.as_ref().is_none_or(|p| p == id))
                    .filter_map(|id| {
                        let env = a.providers.env(&id);
                        let lookup = |k: &str| env.get(k).cloned().or_else(|| std::env::var(k).ok());
                        let dir = sessions::state_dir(&id, &lookup)?;
                        Some((id, dir))
                    })
                    .collect();
                // Hidden: sessions an agent here already resumes.
                let adopted: std::collections::HashSet<(String, String)> =
                    store::list_agents(&req.ctx, None, None)
                        .await?
                        .into_iter()
                        .filter_map(|ag| Some((ag.provider, ag.session_id?)))
                        .collect();
                let mut found = tokio::task::spawn_blocking(move || {
                    let mut all = vec![];
                    for (id, dir) in wanted {
                        all.extend(
                            sessions::list(&id, &dir, std::path::Path::new(&cwd), limit.saturating_add(adopted.len()))
                                .into_iter()
                                .filter(|s| {
                                    !adopted.contains(&(s.provider.clone(), s.session_id.clone()))
                                }),
                        );
                    }
                    all
                })
                .await
                .map_err(internal)?;
                found.sort_by_key(|s| std::cmp::Reverse(s.last_activity_at));
                found.truncate(limit);
                ApiResult::<Vec<ProviderSession>>::Ok(found)
            }
        },
    );

    for (name, what) in [
        ("agent.steer", "Steering a running turn"),
        ("agent.rewind", "Rewinding a conversation"),
        ("agent.task.stop", "Stopping a background task"),
    ] {
        reg.method(
            name,
            MethodOpts::client("Not supported over ACP in v1"),
            move |_req, _p: Value| async move {
                ApiResult::<Value>::Err(ApiError::unsupported(format!(
                    "{what} is not supported in v1"
                )))
            },
        );
    }

    reg.topic::<Empty, _, _>(
        AGENTS_TOPIC,
        MethodOpts::client("Agents: snapshot then upsert deltas"),
        |req| async move {
            let ctx = req.ctx.clone();
            let snap = Box::pin(async move {
                serde_json::to_value(store::list_agents(&ctx, None, None).await?).map_err(internal)
            });
            req.ctx
                .changes
                .subscribe(AGENTS_TOPIC, Some(""), req.from, snap)
                .await
        },
    );

    let a = agents;
    reg.topic::<TimelineSubParams, _, _>(
        TIMELINE_TOPIC,
        MethodOpts::client(
            "An agent's timeline: snapshot then item upserts; watches the agent. With `since_rev`, the snapshot has only newer items",
        ),
        move |req| {
            let a = a.clone();
            async move {
                let p: TimelineSubParams = serde_json::from_value(req.params)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                // Before the snapshot, so no live version is missed.
                let live = rt.live_items();
                let page = match p.since_rev {
                    Some(rev) => Page::SinceRev(rev),
                    None => Page::After(None, None),
                };
                let snap = Box::pin(async move {
                    serde_json::to_value(rt.items(page).await?).map_err(internal)
                });
                let mut sub = req
                    .ctx
                    .changes
                    .subscribe(TIMELINE_TOPIC, Some(&p.id), req.from, snap)
                    .await?;
                let events = std::mem::replace(&mut sub.events, futures::stream::empty().boxed());
                sub.events = merge_live(events, live, sub.seq);
                sub.watch = Some(p.id);
                Ok(sub)
            }
        },
    );
}
