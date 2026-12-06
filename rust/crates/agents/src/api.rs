//! Registered methods and topics (API.md, "agents").

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use paseo_core::{ApiError, ApiResult, Caller, Ctx, Empty, MethodOpts, Registry, internal};
use paseo_plugin::usage::{ProfileTarget, ProfileUsageReport};
use paseo_protocol::types::{Agent, AgentStatus, TimelineItem};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::lineage::Lineage;
use crate::providers::ProviderInfo;
use crate::runtime::{
    AGENTS_TOPIC, AgentRt, Agents, ConfigOption, Image, NewAgent, PendingPermission, Prompt,
    ReactionAnchor, Source, TIMELINE_TOPIC, merge_live,
};
use crate::runtime::{
    BackgroundTask, ProviderSwitch, QUEUE_TOPIC, QueuedPrompt, SteerResult, TASKS_TOPIC,
};
use crate::sessions::ProviderSession;
use crate::store::{self, Page};
use crate::{profiles, search, subagents};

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

/// `agent.tab.set` params.
#[derive(Deserialize, JsonSchema)]
struct TabParams {
    id: String,
    /// The client's own stable id.
    client: String,
    open: bool,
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
    /// Start from another agent's transcript (V1 seeding, see seed.rs).
    #[serde(default)]
    seed: Option<crate::seed::SeedParams>,
    /// Instructions supplied to the provider with this agent's prompts.
    #[serde(default)]
    system_prompt: Option<String>,
    /// A `provider.profiles.set` profile of `provider`: its model, mode and
    /// options apply where this call gives none (options key by key).
    #[serde(default)]
    profile: Option<String>,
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
struct ReactionParams {
    id: String,
    /// The reply's timeline item id.
    item: String,
    /// One emoji; the reply keeps one chip per distinct emoji and anchor.
    emoji: String,
    /// The prompt that goes to the agent: the quote and the emoji.
    text: String,
    /// The quoted span the emoji answers. Omitted for a reaction on the whole reply.
    #[serde(default)]
    anchor: Option<ReactionAnchor>,
}

#[derive(Deserialize, JsonSchema)]
struct SteerParams {
    id: String,
    text: String,
    #[serde(default)]
    images: Vec<Image>,
}

#[derive(Deserialize, JsonSchema)]
struct QueuedParams {
    /// The agent.
    id: String,
    /// The queued prompt's id (from `agent.prompt` or `agent.queue`).
    prompt: String,
}

/// `agent.queue.promote`'s parameters: [`QueuedParams`] plus how the prompt goes in.
#[derive(Deserialize, JsonSchema)]
struct PromoteParams {
    /// The agent.
    id: String,
    /// The queued prompt's id (from `agent.prompt` or `agent.queue`).
    prompt: String,
    /// `steer` (default): into the running turn when the provider can steer, else the turn is
    /// cancelled. `interrupt`: cancel the running turn and run the prompt next, as TS's
    /// "Send now" does.
    #[serde(default)]
    behavior: PromoteBehavior,
}

#[derive(Deserialize, JsonSchema, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PromoteBehavior {
    #[default]
    Steer,
    Interrupt,
}

#[derive(Serialize, JsonSchema)]
struct QueueResult {
    queue: Vec<QueuedPrompt>,
}

#[derive(Deserialize, JsonSchema)]
struct QueuePromptParams {
    /// Agent on this host.
    id: String,
    text: String,
    /// Label shown in `agent.queue` and on the user item (e.g. `thread:<id>`).
    sender: String,
}

#[derive(Serialize, JsonSchema)]
struct QueuePromptResult {
    /// The queued prompt's id.
    prompt: String,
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
struct CommandsParams {
    /// The agent whose commands to list.
    #[serde(default)]
    id: Option<String>,
    /// Without `id`: the draft's provider.
    #[serde(default)]
    provider: Option<String>,
    /// Without `id`: the draft's directory.
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct CommandsList {
    /// The session's last reported list; for a draft or an agent before its
    /// first session, the one a session of the provider reported last (same
    /// directory first). Empty when none has.
    commands: Vec<crate::commands::SlashCommand>,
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

#[derive(Deserialize, JsonSchema)]
struct ApplyConfigParams {
    id: String,
    provider: String,
    model: Option<String>,
    mode: Option<String>,
    #[serde(default)]
    options: store::Options,
}

#[derive(Deserialize, JsonSchema)]
struct SwitchParams {
    id: String,
    /// The provider to move to; the agent's own provider changes only
    /// the model, mode and options.
    provider: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    /// Session config options for the new session (by id or category).
    #[serde(default)]
    options: store::Options,
    /// Sent once the switch is done. Required while a turn runs: the
    /// switch then waits in the queue with it.
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    images: Vec<Image>,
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
    /// `markdown`: `{markdown}`, the items rendered as a transcript.
    #[serde(default)]
    format: crate::seed::TimelineFormat,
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
    /// The folder the session ran in: the workspace path or a folder inside
    /// it. Default: the workspace path.
    #[serde(default)]
    cwd: Option<String>,
}

/// The folder `agent.import` looks for the session in: `cwd` if given, which
/// must be the workspace path or inside it, else the workspace path.
/// Canonical, so it matches how the providers key their transcripts.
fn import_cwd(workspace: &str, cwd: Option<&str>) -> Result<std::path::PathBuf, ApiError> {
    let root = std::fs::canonicalize(workspace).map_err(internal)?;
    let Some(cwd) = cwd else {
        return Ok(root);
    };
    let dir = std::fs::canonicalize(cwd)
        .map_err(|_| ApiError::bad_request(format!("cwd {cwd} does not exist")))?;
    if !dir.starts_with(&root) {
        return Err(ApiError::bad_request(format!(
            "cwd {cwd} is not inside workspace {workspace}"
        )));
    }
    Ok(dir)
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

pub(crate) async fn scoped(
    ctx: &Ctx,
    agents: &Agents,
    caller: &Caller,
    id: &str,
) -> ApiResult<Arc<AgentRt>> {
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

/// An archived agent comes back only into a live workspace whose directory
/// still exists (`workspace.unarchive` first; a removed worktree cannot
/// host it). Without a workspace service (crate tests) nothing is checked.
async fn check_unarchivable_workspace(ctx: &Ctx, workspace_id: &str) -> ApiResult<()> {
    let w = match ctx.workspace(workspace_id).await {
        Ok(w) => w,
        Err(e) if e.code == paseo_protocol::code::UNAVAILABLE => return Ok(()),
        Err(e) => return Err(e),
    };
    if w.archived {
        return Err(ApiError::conflict(format!(
            "workspace {workspace_id} is archived; unarchive it first (workspace.unarchive)"
        )));
    }
    if !std::path::Path::new(&w.path).is_dir() {
        return Err(ApiError::conflict(format!(
            "the workspace directory {} no longer exists",
            w.path
        )));
    }
    Ok(())
}

/// Agents may prompt, cancel, rename, archive, unarchive or delete only
/// their own descendants: a sibling or a parent may run in a more
/// permissive mode than the caller.
pub(crate) async fn check_descendant(ctx: &Ctx, caller: &Caller, target: &str) -> ApiResult<()> {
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

#[derive(Deserialize, JsonSchema)]
struct SearchParams {
    /// Words that must all appear; the last also matches as a prefix.
    query: String,
    #[serde(default)]
    workspace_id: Option<String>,
    /// Only archived (`true`) or live (`false`) agents; both without it.
    #[serde(default)]
    archived: Option<bool>,
    /// Default 20, at most 200.
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
struct ProfilesListParams {
    #[serde(default)]
    provider: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct ProfilesReplaceParams {
    profiles: Vec<profiles::Profile>,
}

#[derive(Serialize, JsonSchema)]
struct AdvisorProfiles {
    /// Each usage report a listed profile references, by id; absent when none applies.
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<std::collections::BTreeMap<String, Value>>,
    profiles: Vec<DelegationProfile>,
}

/// The profiles with the usage their targets read, and the report ids each one references
/// (`usageReportIds`). The reports come from the injected [`ProfileUsage`] resolver, in target
/// order, one list per profile.
fn advisor_profiles(
    profiles: Vec<profiles::Profile>,
    reports: Vec<Vec<ProfileUsageReport>>,
) -> AdvisorProfiles {
    let mut usage = std::collections::BTreeMap::new();
    let mut listed = Vec::with_capacity(profiles.len());
    for (index, profile) in profiles.into_iter().enumerate() {
        let mut delegation = DelegationProfile::from(profile);
        for report in reports.get(index).into_iter().flatten() {
            usage.insert(report.id.clone(), report.compact.clone());
            delegation.usage_report_ids.push(report.id.clone());
        }
        listed.push(delegation);
    }
    AdvisorProfiles {
        usage: (!usage.is_empty()).then_some(usage),
        profiles: listed,
    }
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct DelegationProfile {
    name: String,
    provider: String,
    model: Option<String>,
    mode_id: Option<String>,
    thinking_option_id: Option<String>,
    system_prompt: Option<String>,
    notes: Option<String>,
    options: std::collections::BTreeMap<String, Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    usage_report_ids: Vec<String>,
}

impl From<profiles::Profile> for DelegationProfile {
    fn from(p: profiles::Profile) -> Self {
        let mut options = p.options;
        let thought_level = options.remove("thought_level");
        Self {
            name: p.name,
            provider: p.provider,
            model: p.model,
            mode_id: p.mode,
            usage_report_ids: Vec::new(),
            thinking_option_id: p.details.thinking_option_id.or(thought_level),
            system_prompt: p.details.system_prompt,
            notes: p.details.notes,
            options: p.details.launch_options.unwrap_or_else(|| {
                options
                    .into_iter()
                    .map(|(key, value)| (key, Value::String(value)))
                    .collect()
            }),
        }
    }
}

/// `{deleted: id}`: what `agent.delete` / `provider.profiles.delete` removed.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Deleted {
    /// The agent id or profile name.
    pub deleted: String,
}

/// `agent.tasks` params.
#[derive(Deserialize, JsonSchema)]
struct TaskListParams {
    /// The agent.
    id: String,
}

/// `agent.task.stop` params.
#[derive(Deserialize, JsonSchema)]
struct TaskStopParams {
    /// The agent.
    id: String,
    /// The background task to stop; all of them when absent.
    #[serde(default)]
    task_id: Option<String>,
}

/// `agent.subagents` params.
#[derive(Deserialize, JsonSchema)]
struct SubagentListParams {
    /// The agent.
    id: String,
}

/// `agent.subagent.timeline` params: the newest `limit` items, or those
/// right after `after` / right before `before` (item indexes).
#[derive(Deserialize, JsonSchema)]
struct SubagentTimelineParams {
    /// The agent.
    id: String,
    /// The subagent's `id` from `agent.subagents`.
    subagent: String,
    #[serde(default)]
    after: Option<u64>,
    #[serde(default)]
    before: Option<u64>,
    /// Default 200, at most 1000.
    #[serde(default)]
    limit: Option<usize>,
}

/// The provider session an agent's subagents are read from, when its
/// provider keeps transcripts and it has a session yet.
async fn subagent_session(
    ctx: &Ctx,
    agents: &Agents,
    agent: &Agent,
) -> ApiResult<Option<subagents::Session>> {
    let Some(session_id) = agent.session_id.clone() else {
        return Ok(None);
    };
    let Some((transcripts, state_dir)) = agents.providers.transcripts(&agent.provider) else {
        return Ok(None);
    };
    let cwd = ctx.workspace(&agent.workspace_id).await?.path;
    Ok(Some(subagents::Session {
        transcripts,
        state_dir,
        cwd: cwd.into(),
        session_id,
    }))
}

/// One `agent.timeline` delta (API.md "Streaming text goes out as appends").
/// Built as JSON by `runtime::merge_live`; this type is its schema.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum TimelineDelta {
    /// Insert or replace the item with this `id`.
    Upsert { item: TimelineItem },
    /// Drop the item with this `id`: a rewind retired it.
    Remove { id: String },
    /// Set `item.data.text = item.data.text.slice(0, offset) + text`, and
    /// take `rev` when present.
    Append {
        id: String,
        /// UTF-16 code units of text the client already holds.
        offset: u64,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rev: Option<u64>,
    },
}

#[derive(Deserialize, JsonSchema)]
struct ProfileKeyParams {
    provider: String,
    name: String,
}

/// V12 methods: timeline search and provider profiles.
fn register_v12(reg: &mut Registry, agents: &Arc<Agents>) {
    reg.method(
        "agent.search",
        MethodOpts::agent(
            "Full-text search over this host's timelines (messages and tool titles), best first",
        ),
        move |req, p: SearchParams| async move {
            if let Some(ws) = &p.workspace_id {
                req.ctx.check_workspace(&req.caller, ws).await?;
            }
            let limit = p
                .limit
                .unwrap_or(search::DEFAULT_LIMIT)
                .clamp(1, search::MAX_LIMIT);
            let mut hits =
                search::search(&req.ctx, &p.query, p.workspace_id, p.archived, limit).await?;
            req.ctx
                .retain_in_scope(&req.caller, &mut hits, |h| &h.workspace_id)
                .await;
            ApiResult::<Vec<search::SearchHit>>::Ok(hits)
        },
    );

    reg.method(
        "provider.profiles.list",
        MethodOpts::agent(
            "Provider profiles (named model, mode and options), by provider and name",
        ),
        move |req, p: ProfilesListParams| async move { profiles::list(&req.ctx, p.provider).await },
    );

    let a = agents.clone();
    reg.method(
        "provider.profiles.set",
        MethodOpts::client(
            "Create or replace a provider profile, chosen at agent.create {profile}",
        ),
        move |req, p: profiles::Profile| {
            let a = a.clone();
            async move {
                if !a.providers.exists(&p.provider) {
                    return Err(ApiError::bad_request(format!(
                        "unknown provider {}",
                        p.provider
                    )));
                }
                profiles::set(&req.ctx, p).await
            }
        },
    );

    reg.method(
        "provider.profiles.replace",
        MethodOpts::client("Save the host's complete agent profile list atomically"),
        |req, p: ProfilesReplaceParams| async move { profiles::replace(&req.ctx, p.profiles).await },
    );
    let a = agents.clone();
    reg.method(
        "profiles.list",
        MethodOpts::agent("List named launch profiles, including their delegation notes").mcp(),
        move |req, p: ProfilesListParams| {
            let a = a.clone();
            async move {
                let profiles = profiles::list(&req.ctx, p.provider).await?;
                let targets: Vec<ProfileTarget> = profiles
                    .iter()
                    .map(|profile| ProfileTarget {
                        provider: profile.provider.clone(),
                        model: profile.model.clone(),
                    })
                    .collect();
                let reports = match a.profile_usage() {
                    Some(usage) if !targets.is_empty() => usage.profile_usage(&targets).await,
                    _ => Vec::new(),
                };
                ApiResult::<AdvisorProfiles>::Ok(advisor_profiles(profiles, reports))
            }
        },
    );
    reg.capability("agent_profiles");

    reg.method(
        "provider.profiles.delete",
        MethodOpts::client("Delete a provider profile"),
        move |req, p: ProfileKeyParams| async move {
            if !profiles::delete(&req.ctx, &p.provider, &p.name).await? {
                return Err(ApiError::not_found(format!(
                    "no {} profile {:?}",
                    p.provider, p.name
                )));
            }
            Ok::<_, ApiError>(Deleted { deleted: p.name })
        },
    );
}

pub fn register(reg: &mut Registry, agents: Arc<Agents>) {
    register_v12(reg, &agents);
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
                let mut p = p;
                if let Some(name) = p
                    .profile
                    .as_deref()
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                {
                    let prof = profiles::get(&req.ctx, &p.provider, name)
                        .await?
                        .ok_or_else(|| {
                            ApiError::not_found(format!("no {} profile {name:?}", p.provider))
                        })?;
                    if p.system_prompt.is_none() {
                        p.system_prompt = prof.details.system_prompt.clone();
                    }
                    let chosen = prof.apply(profiles::Chosen {
                        model: p.model.take(),
                        mode: p.mode.take(),
                        options: std::mem::take(&mut p.options),
                    });
                    (p.model, p.mode, p.options) = (chosen.model, chosen.mode, chosen.options);
                }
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
                // Read the source first: a bad seed must not leave an agent behind.
                let seed = match p.seed {
                    Some(s) => Some(crate::seed::build(&req.ctx, &req.caller, s).await?),
                    None => None,
                };
                let rt = a
                    .create(NewAgent {
                        workspace_id: p.workspace_id.clone(),
                        provider: p.provider,
                        title: p.title.filter(|t| !t.trim().is_empty()),
                        model: p.model,
                        mode,
                        parent,
                        session_id: None,
                        cwd: None,
                        options: p.options,
                        system_prompt: p.system_prompt.filter(|s| !s.trim().is_empty()),
                        create_op: op.map(String::from),
                    })
                    .await?;
                if let Some(seed) = seed {
                    crate::seed::attach(&req.ctx, &rt, seed).await?;
                }
                drop(held);
                if let Some(text) = p.prompt.filter(|t| !t.trim().is_empty()) {
                    rt.prompt(Prompt {
                        text,
                        images: vec![],
                        sender: req.caller.name().to_string(),
                        source: source(&req.ctx, &a, &req.caller).await,
                        switch: None,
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
                    .prompt_with_op(
                        Prompt {
                            text: p.text,
                            images: p.images,
                            sender: req.caller.name().to_string(),
                            source: source(&req.ctx, &a, &req.caller).await,
                            switch: None,
                        },
                        op,
                    )
                    .await?;
                if let Some(op) = op.filter(|_| !res.queued) {
                    let v = serde_json::to_value(&res).map_err(internal)?;
                    store::save_prompt_op(&req.ctx, &p.id, op, &v).await?;
                }
                Ok(res)
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.reaction.add",
        MethodOpts::client(
            "React to a reply with an emoji: stores a chip on it and sends `text` (the quote and the emoji) as a prompt, queued while a turn runs",
        ),
        move |req, p: ReactionParams| {
            let a = a.clone();
            async move {
                let emoji = p.emoji.trim();
                if emoji.is_empty() || emoji.len() > 32 || emoji.chars().any(char::is_control) {
                    return Err(ApiError::bad_request("not an emoji"));
                }
                if p.text.trim().is_empty() {
                    return Err(ApiError::bad_request("empty prompt"));
                }
                if p.anchor.as_ref().is_some_and(|a| a.quote.trim().is_empty()) {
                    return Err(ApiError::bad_request("empty anchor"));
                }
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                rt.react(
                    &p.item,
                    emoji,
                    p.anchor,
                    req.caller.name(),
                    Prompt {
                        text: p.text,
                        images: vec![],
                        sender: req.caller.name().to_string(),
                        source: None,
                        switch: None,
                    },
                )
                .await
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
        "agent.queue",
        MethodOpts::agent("An agent's queued prompts, next first"),
        move |req, p: IdParams| {
            let a = a.clone();
            async move {
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                ApiResult::<Vec<QueuedPrompt>>::Ok(rt.queue())
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.queue.promote",
        MethodOpts::client(
            "Run a queued prompt next. `behavior` `steer` (default) steers it into the running turn when the agent has the `steer` capability, else cancels the turn; `interrupt` cancels the turn and runs it next. The rest of the queue is kept",
        ),
        move |req, p: PromoteParams| {
            let a = a.clone();
            async move {
                let rt = a.get(&p.id).await?;
                rt.promote(&p.prompt, req.caller.name(), p.behavior).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.queue.remove",
        MethodOpts::client("Drop a queued prompt"),
        move |_req, p: QueuedParams| {
            let a = a.clone();
            async move {
                let rt = a.get(&p.id).await?;
                let queue = rt.remove_queued(&p.prompt).await?;
                ApiResult::<QueueResult>::Ok(QueueResult { queue })
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.queue_prompt",
        MethodOpts::internal(
            "Queue a prompt for an agent on this host as `sender`; never interrupts (other crates, e.g. thread mentions)",
        ),
        move |_req, p: QueuePromptParams| {
            let a = a.clone();
            async move {
                let prompt = a.queue_prompt(&p.id, p.text, &p.sender).await?;
                ApiResult::<QueuePromptResult>::Ok(QueuePromptResult { prompt })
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
            async move {
                let lock = op_lock(&format!("config:{}", p.id));
                let _guard = lock.lock().await;
                a.get(&p.id).await?.set_model(&p.model).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.set_mode",
        MethodOpts::client("Switch the agent's mode"),
        move |_req, p: ModeParams| {
            let a = a.clone();
            async move {
                let lock = op_lock(&format!("config:{}", p.id));
                let _guard = lock.lock().await;
                a.get(&p.id).await?.set_mode(&p.mode).await
            }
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
            async move {
                let lock = op_lock(&format!("config:{}", p.id));
                let _guard = lock.lock().await;
                a.get(&p.id).await?.set_option(&p.key, &p.value).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.config.apply",
        MethodOpts::client("Apply an agent's model, mode and session options together"),
        move |_req, p: ApplyConfigParams| {
            let a = a.clone();
            async move {
                let lock = op_lock(&format!("config:{}", p.id));
                let _guard = lock.lock().await;
                let rt = a.get(&p.id).await?;
                if rt.agent().provider != p.provider {
                    return Err(ApiError::conflict("the agent's provider changed"));
                }
                if let Some(model) = p.model {
                    rt.set_model(&model).await?;
                }
                if let Some(mode) = p.mode {
                    rt.set_mode(&mode).await?;
                }
                for (key, value) in p.options {
                    rt.set_option(&key, &value).await?;
                }
                Ok(rt.agent())
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.provider.switch",
        MethodOpts::client(
            "Move an agent to another provider, keeping its timeline; the new provider's session starts with the conversation so far. Queued behind a running turn with its prompt",
        ),
        move |req, p: SwitchParams| {
            let a = a.clone();
            async move {
                let lock = op_lock(&format!("config:{}", p.id));
                let _guard = lock.lock().await;
                let rt = a.get(&p.id).await?;
                let text = p.prompt.unwrap_or_default();
                let prompt = (!text.trim().is_empty() || !p.images.is_empty()).then(|| Prompt {
                    text,
                    images: p.images,
                    sender: req.caller.name().to_string(),
                    source: None,
                    switch: None,
                });
                let sw = ProviderSwitch {
                    provider: p.provider,
                    model: p.model.filter(|m| !m.trim().is_empty()),
                    mode: p.mode.filter(|m| !m.trim().is_empty()),
                    options: p.options,
                };
                rt.switch_provider(sw, prompt, None).await
            }
        },
    );
    reg.capability("provider_switching");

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
        "agent.commands.list",
        MethodOpts::client(
            "The slash commands (commands, skills, prompts) an agent's session offers, or a draft's: of an agent by `id`, else of `provider` in `cwd`",
        ),
        move |req, p: CommandsParams| {
            let a = a.clone();
            async move {
                let (provider, cwd) = match p.id {
                    Some(id) => {
                        let agent = scoped(&req.ctx, &a, &req.caller, &id).await?.agent();
                        if let Some(list) = crate::commands::of_agent(&req.ctx, &id, &agent.provider).await? {
                            return ApiResult::Ok(CommandsList { commands: list });
                        }
                        let ws = req.ctx.workspace(&agent.workspace_id).await?;
                        (agent.provider, ws.path)
                    }
                    None => (
                        p.provider
                            .ok_or_else(|| ApiError::bad_request("give `id`, or `provider` and `cwd`"))?,
                        p.cwd.unwrap_or_default(),
                    ),
                };
                let commands = crate::commands::of_provider(&req.ctx, &provider, &cwd).await?;
                ApiResult::Ok(CommandsList { commands })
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
        "agent.tab.set",
        MethodOpts::client(
            "Mark an agent open or closed in one client's tab; parent archive detaches a child open in any client's tab instead of archiving it",
        ),
        move |req, p: TabParams| {
            let a = a.clone();
            async move {
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                rt.set_open_tab(&p.client, p.open).await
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
                let agent = rt.agent();
                if agent.archived {
                    check_unarchivable_workspace(&req.ctx, &agent.workspace_id).await?;
                }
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
                Ok::<_, ApiError>(Deleted { deleted: p.id })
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
                let items = rt.items(page).await?;
                ApiResult::Ok(match p.format {
                    crate::seed::TimelineFormat::Json => crate::seed::TimelineGet::Items(items),
                    crate::seed::TimelineFormat::Markdown => crate::seed::TimelineGet::Markdown {
                        markdown: crate::seed::render(&items),
                    },
                })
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
                // The session ran in the workspace's directory, or in the
                // `cwd` the caller names inside it. The agent then runs in
                // that folder, so the provider resumes the session there.
                let root = req.ctx.workspace(&p.workspace_id).await?.path;
                let cwd = import_cwd(&root, p.cwd.as_deref())?;
                // A provider whose transcripts we can read: check the session ran there.
                if let Some((transcripts, dir)) = a.providers.transcripts(&p.provider) {
                    let (id, look) = (p.session_id.clone(), cwd.clone());
                    let found =
                        tokio::task::spawn_blocking(move || transcripts.ran_in(&dir, &look, &id))
                            .await
                            .map_err(internal)?;
                    if !found {
                        return Err(ApiError::bad_request(format!(
                            "no {} session {} in {}",
                            p.provider,
                            p.session_id,
                            cwd.display()
                        )));
                    }
                }
                let root_dir = std::fs::canonicalize(&root).map_err(internal)?;
                let subfolder = (cwd != root_dir).then(|| cwd.to_string_lossy().into_owned());
                a.import(NewAgent {
                    workspace_id: p.workspace_id,
                    provider: p.provider,
                    title: None,
                    model: None,
                    mode: None,
                    parent: None,
                    session_id: Some(p.session_id),
                    cwd: subfolder,
                    options: Default::default(),
                    system_prompt: None,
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
            "Recent provider sessions in a directory that no agent here has adopted, newest first (for agent.import)",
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
                        let (transcripts, dir) = a.providers.transcripts(&id)?;
                        Some((id, transcripts, dir))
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
                    for (id, transcripts, dir) in wanted {
                        all.extend(
                            transcripts
                                .list(&dir, std::path::Path::new(&cwd), limit.saturating_add(adopted.len()))
                                .into_iter()
                                .map(|s| ProviderSession::new(&id, s))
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

    let a = agents.clone();
    reg.method(
        "agent.steer",
        MethodOpts::agent(
            "Send text into the running turn (agents with the `steer` capability); with no turn running it is sent as the next prompt",
        )
        .mcp(),
        move |req, p: SteerParams| {
            let a = a.clone();
            async move {
                if p.text.trim().is_empty() && p.images.is_empty() {
                    return Err(ApiError::bad_request("empty prompt"));
                }
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                check_descendant(&req.ctx, &req.caller, &p.id).await?;
                let r: SteerResult = rt
                    .steer(Prompt {
                        text: p.text,
                        images: p.images,
                        sender: req.caller.name().to_string(),
                        source: source(&req.ctx, &a, &req.caller).await,
                        switch: None,
                    })
                    .await?;
                Ok(r)
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.tasks",
        MethodOpts::client(
            "Background tasks the agent left running (agents with the `background_tasks` capability)",
        ),
        move |req, p: TaskListParams| {
            let a = a.clone();
            async move {
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                rt.tasks().await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.task.stop",
        MethodOpts::client(
            "Stop a background task, or all of them without `task_id` (agents with the `background_tasks` capability)",
        ),
        move |req, p: TaskStopParams| {
            let a = a.clone();
            async move {
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                rt.stop_task(p.task_id.as_deref()).await?;
                Ok(paseo_core::Done::ok())
            }
        },
    );

    // Provider subagents come from the provider's transcripts on each call;
    // see `subagents` and rust/API.md.
    let a = agents.clone();
    reg.method(
        "agent.subagents",
        MethodOpts::client(
            "Subagents the agent's provider session launched (Claude Code Task/Agent subagents, Codex child threads)",
        ),
        move |req, p: SubagentListParams| {
            let a = a.clone();
            async move {
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                let agent = rt.agent();
                let subagents = match subagent_session(&req.ctx, &a, &agent).await? {
                    Some(s) => tokio::task::spawn_blocking(move || subagents::list(&s))
                        .await
                        .map_err(internal)?,
                    None => vec![],
                };
                let busy = matches!(
                    agent.status,
                    AgentStatus::Starting | AgentStatus::Running | AgentStatus::Blocked
                );
                let active = busy
                    || subagents
                        .iter()
                        .any(|s| s.status == subagents::SubagentStatus::Running);
                Ok(subagents::SubagentList { subagents, active })
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.subagent.timeline",
        MethodOpts::client("A page of one provider subagent's timeline, read from its transcript"),
        move |req, p: SubagentTimelineParams| {
            let a = a.clone();
            async move {
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                let agent = rt.agent();
                let not_found = || ApiError::not_found(format!("subagent {}", p.subagent));
                let s = subagent_session(&req.ctx, &a, &agent)
                    .await?
                    .ok_or_else(not_found)?;
                let page = subagents::Page {
                    after: p.after,
                    before: p.before,
                    limit: p.limit,
                };
                let (agent_id, sub) = (agent.id.clone(), p.subagent.clone());
                tokio::task::spawn_blocking(move || subagents::timeline(&s, &agent_id, &sub, page))
                    .await
                    .map_err(internal)?
                    .ok_or_else(not_found)
            }
        },
    );
    reg.capability("provider_subagents");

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
    reg.topic_events::<Vec<Agent>, paseo_protocol::CollectionChange<Agent>>(AGENTS_TOPIC);

    let a = agents.clone();
    reg.topic::<IdParams, _, _>(
        QUEUE_TOPIC,
        MethodOpts::client(
            "An agent's queued prompts: snapshot = `agent.queue`, delta = the full new queue",
        ),
        move |req| {
            let a = a.clone();
            async move {
                let p: IdParams = serde_json::from_value(req.params)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                let mut rx = rt.queue_watch();
                let snapshot = serde_json::to_value(&*rx.borrow_and_update()).map_err(internal)?;
                let events = futures::stream::unfold((rx, 0u64), |(mut rx, seq)| async move {
                    rx.changed().await.ok()?;
                    let delta = serde_json::to_value(&*rx.borrow_and_update()).ok()?;
                    let seq = seq + 1;
                    Some((paseo_core::SubEvent::Delta { seq, delta }, (rx, seq)))
                })
                .boxed();
                Ok(paseo_core::Subscription {
                    snapshot: Some(snapshot),
                    seq: 0,
                    binary: false,
                    watch: None,
                    events,
                })
            }
        },
    );
    reg.topic_events::<Vec<QueuedPrompt>, Vec<QueuedPrompt>>(QUEUE_TOPIC);

    let a = agents.clone();
    reg.topic::<IdParams, _, _>(
        TASKS_TOPIC,
        MethodOpts::client(
            "An agent's background tasks: snapshot = `agent.tasks`, delta = the full new list",
        ),
        move |req| {
            let a = a.clone();
            async move {
                let p: IdParams = serde_json::from_value(req.params)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                let rt = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                let mut rx = rt.tasks_watch();
                let snapshot = serde_json::to_value(&*rx.borrow_and_update()).map_err(internal)?;
                let events = futures::stream::unfold((rx, 0u64), |(mut rx, seq)| async move {
                    rx.changed().await.ok()?;
                    let delta = serde_json::to_value(&*rx.borrow_and_update()).ok()?;
                    let seq = seq + 1;
                    Some((paseo_core::SubEvent::Delta { seq, delta }, (rx, seq)))
                })
                .boxed();
                Ok(paseo_core::Subscription {
                    snapshot: Some(snapshot),
                    seq: 0,
                    binary: false,
                    watch: None,
                    events,
                })
            }
        },
    );
    reg.topic_events::<Vec<BackgroundTask>, Vec<BackgroundTask>>(TASKS_TOPIC);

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
    reg.topic_events::<Vec<TimelineItem>, TimelineDelta>(TIMELINE_TOPIC);
}

#[cfg(test)]
mod advisor_profile_tests {
    use super::*;
    use paseo_plugin::usage::ProfileUsageReport;

    fn profile(name: &str, provider: &str, model: Option<&str>) -> profiles::Profile {
        serde_json::from_value(json!({
            "provider": provider,
            "name": name,
            "model": model,
            "updatedAt": 0,
        }))
        .expect("a profile")
    }

    fn report(id: &str) -> ProfileUsageReport {
        ProfileUsageReport {
            id: id.into(),
            compact: json!({"status": "available"}),
        }
    }

    #[test]
    fn a_profile_references_the_reports_of_its_target_by_id() {
        let listed = advisor_profiles(
            vec![
                profile("fast", "claude", Some("haiku")),
                profile("plain", "codex", None),
            ],
            vec![vec![report("claude-usage:work")], vec![]],
        );
        let value = serde_json::to_value(&listed).unwrap();
        assert_eq!(
            value["profiles"][0]["usageReportIds"],
            json!(["claude-usage:work"])
        );
        assert!(
            value["profiles"][1].get("usageReportIds").is_none(),
            "no reports, no ids"
        );
        assert_eq!(
            value["usage"]["claude-usage:work"],
            json!({"status": "available"})
        );
    }

    #[test]
    fn no_reports_means_no_usage_key() {
        let listed = advisor_profiles(vec![profile("fast", "claude", None)], vec![vec![]]);
        let value = serde_json::to_value(&listed).unwrap();
        assert!(value.get("usage").is_none());
    }
}
