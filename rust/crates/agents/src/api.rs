//! Registered methods and topics (API.md, "agents").

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use paseo_core::Permission;
use paseo_core::agent_api::AgentApi;
use paseo_core::{ApiError, ApiResult, Caller, Ctx, Empty, MethodOpts, Registry, internal};
use paseo_plugin::usage::{ProfileTarget, ProfileUsage, ProfileUsageReport};
use paseo_protocol::types::{Agent, AgentStatus, Project, TimelineItem, Workspace};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::instances::{AccountSecretsParams, AccountsPatch};
use crate::lineage::Lineage;
use crate::providers::ProviderInfo;
use crate::runtime::{
    AGENTS_TOPIC, Agents, ConfigOption, Configuration, Image, NewAgent, PendingPermission, Prompt,
    ReactionAnchor, ReactionResult, RespondParams, Source, TIMELINE_TOPIC,
};
use crate::runtime::{
    BackgroundTask, PromoteBehavior, ProviderSwitch, QUEUE_TOPIC, QueuedPrompt, SteerResult,
    TASKS_TOPIC,
};
use crate::runtime::{HostApprovalParams, Page, SessionOptions, without_background};
use crate::{profiles, search, subagents};

/// How long `provider.list` waits for the catalog probes it starts.
pub(crate) const PROBE_WAIT: Duration = Duration::from_secs(15);
/// `agent.wait` without `timeout_ms`.
const DEFAULT_WAIT: Duration = Duration::from_secs(10 * 60);
const DEFAULT_TIMELINE_LIMIT: u64 = 200;
/// Largest `limit` of `agent.timeline.page`.
const MAX_PAGE: u64 = 1000;

#[derive(Deserialize, JsonSchema)]
struct AccountChangedParams {
    account_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct WorkspaceIdParams {
    workspace_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct IdParams {
    id: String,
}

/// `agent.cancel` and `agent.archive` params.
#[derive(Deserialize, JsonSchema)]
struct StopParams {
    id: String,
    /// For an agent you did not start: pass true only when the user asked you to stop this agent.
    #[serde(default)]
    user_requested: bool,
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

pub const SET_PROVIDER_ENABLED: &str = "provider.settings.set_enabled";
pub const REFRESH_PROVIDER_CATALOG: &str = "provider.catalog.refresh";
pub const UPDATE_PROVIDER_CLI: &str = "provider.installation.update.request";
pub const PROVIDER_CLI_UPDATE: &str = "provider_cli_update";
pub const INSPECT_PROVIDER_CLI: &str = "provider.installation.inspect.request";
/// Advertised with [`INSPECT_PROVIDER_CLI`].
pub const PROVIDER_CLI_INSPECT: &str = "provider_cli_inspect";
const DRAFT_CONTROLS: &str = "provider.controls.list";
const PROVIDER_CONTROLS: &str = "provider_controls";
pub const PROVIDER_SETTINGS: &str = "provider_settings";
/// Several accounts of one provider ([`crate::instances`]).
pub const PROVIDER_INSTANCES: &str = "provider_instances";
pub const LIST_INSTANCES: &str = "provider.instances.list";
pub const PATCH_INSTANCES: &str = "provider.instances.patch";
pub const SET_INSTANCE_SECRETS: &str = "provider.instances.secrets.set";
const PROVIDER_SWITCHING: &str = "provider_switching";
/// `agent.create` takes `tool_policy` (TS `server_info.features.toolPolicyEvaluation`).
const TOOL_POLICY: &str = "tool_policy";
const SUBAGENT_ARCHIVE: &str = "agent.provider_subagents.archive";
const PROVIDER_SUBAGENT_ARCHIVE: &str = "provider_subagent_archive";
const PROVIDER_SUBAGENTS: &str = "provider_subagents";
const UPDATE_TOPIC: &str = "provider.installation.update";
pub const TOPIC_CAPABILITIES: &[(&str, &str)] = &[
    ("agent_directory_live", AGENTS_TOPIC),
    ("provider_update_tracking", UPDATE_TOPIC),
];

/// Every method capability [`register`] advertises, with the methods that serve it.
/// A daemon that forwards these methods to the agent holder advertises the
/// capability when it registered all of them; the holder's method table
/// carries no capabilities. `lifecycle.rs` fails when a capability is
/// registered here and missing from this table.
pub const METHOD_CAPABILITIES: &[(&str, &[&str])] = &[
    (
        crate::idle_cleanup::CAPABILITY,
        &[crate::idle_cleanup::GET, crate::idle_cleanup::PATCH],
    ),
    (
        PROVIDER_SETTINGS,
        &[SET_PROVIDER_ENABLED, REFRESH_PROVIDER_CATALOG],
    ),
    (
        PROVIDER_INSTANCES,
        &[LIST_INSTANCES, PATCH_INSTANCES, SET_INSTANCE_SECRETS],
    ),
    ("project_suggestions", &["agent.sessions.recent"]),
    (PROVIDER_CONTROLS, &[DRAFT_CONTROLS]),
    (PROVIDER_CLI_UPDATE, &[UPDATE_PROVIDER_CLI]),
    (PROVIDER_CLI_INSPECT, &[INSPECT_PROVIDER_CLI]),
    (PROVIDER_SWITCHING, &["agent.provider.switch"]),
    (crate::fleet::CAPABILITY, &[crate::fleet::METHOD]),
    (
        PROVIDER_SUBAGENTS,
        &["agent.subagents", "agent.subagent.timeline"],
    ),
    (PROVIDER_SUBAGENT_ARCHIVE, &[SUBAGENT_ARCHIVE]),
    (crate::origin::CAPABILITY, &["agent.origin"]),
    (TOOL_POLICY, &["agent.create"]),
];

#[derive(Deserialize, JsonSchema)]
pub(crate) struct DraftControlsParams {
    pub provider: String,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub thought_level: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct ProviderEnabledParams {
    providers: BTreeMap<String, bool>,
}

#[derive(Deserialize, JsonSchema)]
struct UpdateProviderCliParams {
    provider: String,
}

#[derive(Deserialize, JsonSchema)]
struct InspectProviderCliParams {
    provider: String,
    /// Skip the cached read and run `<cli> --version` again.
    #[serde(default)]
    refresh: bool,
}

#[derive(Deserialize, JsonSchema)]
struct RefreshProviderCatalogParams {
    /// Omit to refresh each available, enabled provider.
    providers: Option<BTreeSet<String>>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct CreateParams {
    #[serde(default)]
    labels: BTreeMap<String, String>,
    /// Omit to share the calling agent's workspace on this host. Required otherwise.
    workspace_id: Option<String>,
    provider: String,
    /// Sent as the first prompt right away.
    #[serde(default)]
    prompt: Option<String>,
    /// Images sent with the first prompt; with no `prompt` text they make the first prompt alone.
    #[serde(default)]
    images: Vec<Image>,
    #[serde(default)]
    model: Option<String>,
    /// Omitted, the provider's default. For an agent's child: the agent's own mode on the same
    /// provider, and on another one its unattended mode if the agent runs unattended itself. An
    /// agent whose mode asks for permission must name a mode of another provider, and cannot
    /// name a more permissive one than its own (`permission_tier` in `provider.list`).
    #[serde(default)]
    mode: Option<String>,
    /// Nobody watches this agent, as in a scheduled run: without `mode` it starts in the
    /// provider's unattended mode, which does not ask for permission. It gives an agent's child
    /// no more than `mode` could.
    #[serde(default)]
    unattended: bool,
    #[serde(default)]
    title: Option<String>,
    /// Session config options, applied at session start like `agent.set_option`:
    /// `{"thought_level": "high"}`.
    #[serde(default)]
    options: SessionOptions,
    /// Parent agent, `<host>/<agent id>` (a bare id means this host). Agents
    /// creating attached children always get themselves.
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
    /// How the daemon answers this agent's permission requests and questions:
    /// `preapproved` tools are allowed unasked; with `unmatched: "deny"` every
    /// other one is refused with `deny_message`. A child of an agent that
    /// refuses unmatched requests refuses them too.
    #[serde(default)]
    tool_policy: Option<paseo_protocol::types::ToolPolicy>,
    /// A `provider.profiles.set` profile of `provider`: its model, mode and
    /// options apply where this call gives none (options key by key).
    #[serde(default)]
    profile: Option<String>,
    /// A background agent: hidden from default listings, and it raises no attention. Omitted,
    /// it inherits from the calling agent.
    #[serde(default)]
    background: Option<bool>,
    /// Hidden: no tab opens for it in the user's app until they open it; it still shows in your
    /// subagent list and raises attention. Omitted, it is hidden when an agent creates it and
    /// shown otherwise. Pass `false` when the user asked you to create this agent.
    #[serde(default)]
    hidden: Option<bool>,
    /// No parent: the new agent is not your child (you cannot cancel or archive it, and archiving
    /// you leaves it running). Default false.
    #[serde(default)]
    detached: Option<bool>,
    /// Subscribe to the new agent (`agent.subscription.add`): you get a notice in your queue when
    /// it finishes, errors, is cancelled, needs a permission or is archived while working.
    /// Default true for an agent creating an attached child, false otherwise.
    #[serde(default)]
    subscribe: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct HiddenParams {
    id: String,
    /// `true` keeps the agent out of auto-opened tabs; `false` shows it.
    hidden: bool,
}

#[derive(Default, Deserialize, JsonSchema)]
struct ListParams {
    /// Match every supplied key and value exactly.
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    archived: Option<bool>,
    /// Include background agents and agents in background workspaces. Omitted, they are left out.
    #[serde(default)]
    include_background: Option<bool>,
    /// Search ranked across the title, id, directory, workspace title and bookmark, project
    /// name, provider and model: every word must appear in some field. Best matches first,
    /// then the most recent.
    #[serde(default)]
    query: Option<String>,
    /// Only agents running in this directory or below it (a leading `~` is expanded).
    #[serde(default)]
    cwd: Option<String>,
    /// Only agents in one of these statuses.
    #[serde(default)]
    statuses: Option<Vec<AgentStatus>>,
    /// Return a page of at most this many (1 to 100) as `{agents, total_count, has_more}`:
    /// without `query`, agents waiting on a permission first, then running, then the most
    /// recent. Omitted: every match, as a list. The MCP tool `list_agents` always pages, 20 by
    /// default.
    #[serde(default)]
    limit: Option<usize>,
}

/// `agent.list`: every match, or a page when `limit` is given.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
enum AgentList {
    All(Vec<Agent>),
    Page(AgentPage),
}

/// A bounded `agent.list` result.
#[derive(Debug, Serialize, JsonSchema)]
struct AgentPage {
    agents: Vec<Agent>,
    /// How many agents matched in all.
    total_count: usize,
    /// More matched than `agents` holds.
    has_more: bool,
}

/// When an agent was last active (TS `resolveAgentListActivityTime`).
fn agent_recency(a: &Agent) -> i64 {
    a.updated_at
        .max(a.last_user_message_at.unwrap_or_default())
        .max(a.created_at)
}

/// TS `compareAgentListItems`: an agent waiting on the user first, then by status, then the
/// most recent.
fn attention_rank(status: AgentStatus) -> u8 {
    match status {
        AgentStatus::Blocked => 0,
        AgentStatus::Running => 1,
        AgentStatus::Starting => 2,
        AgentStatus::Idle => 3,
        AgentStatus::Error => 4,
        AgentStatus::Closed => 5,
    }
}

/// Filter, rank and bound `agents` as `agent.list` asks (TS `queryAgents`). Workspaces and
/// projects supply search fields and the working directory for compact pages.
async fn query_agents(ctx: &Ctx, agents: Vec<Agent>, p: &ListParams) -> ApiResult<AgentList> {
    let mut workspaces = HashMap::new();
    let mut projects = HashMap::new();
    let has_query = p.query.as_deref().is_some_and(|q| !q.trim().is_empty());
    if p.limit.is_some() || has_query || p.cwd.as_deref().is_some_and(|c| !c.trim().is_empty()) {
        for agent in &agents {
            if let std::collections::hash_map::Entry::Vacant(slot) =
                workspaces.entry(agent.workspace_id.clone())
            {
                slot.insert(ctx.workspace(&agent.workspace_id).await.ok());
            }
        }
    }
    if has_query {
        let list: Vec<Project> = ctx
            .call_internal("project.list", serde_json::json!({}))
            .await
            .unwrap_or_default();
        projects = list.into_iter().map(|p| (p.id, p.name)).collect();
    }
    Ok(select_agents(agents, &workspaces, &projects, p))
}

/// [`query_agents`] once the agents' workspaces (by id) and project names (by project id) are
/// known.
fn select_agents(
    mut agents: Vec<Agent>,
    workspaces: &HashMap<String, Option<Workspace>>,
    projects: &HashMap<String, String>,
    p: &ListParams,
) -> AgentList {
    use paseo_core::discovery::{
        MatchClass, clamp_limit, compare_ranked, matches_cwd, text_fields_match_class,
    };
    let query = p.query.as_deref().map(str::trim).unwrap_or_default();
    let cwd = p.cwd.as_deref().map(str::trim).filter(|c| !c.is_empty());
    if let Some(statuses) = p.statuses.as_ref().filter(|s| !s.is_empty()) {
        agents.retain(|a| statuses.contains(&a.status));
    }
    if !p.labels.is_empty() {
        agents.retain(|a| p.labels.iter().all(|(k, v)| a.labels.get(k) == Some(v)));
    }
    let mut matched: Vec<(Agent, Option<MatchClass>)> = Vec::with_capacity(agents.len());
    for mut agent in agents {
        if p.limit.is_some() && agent.cwd.is_none() {
            agent.cwd = workspaces
                .get(&agent.workspace_id)
                .and_then(Option::as_ref)
                .map(|ws| ws.path.clone());
        }
        if query.is_empty() && cwd.is_none() {
            matched.push((agent, None));
            continue;
        }
        let ws = workspaces.get(&agent.workspace_id).and_then(Option::as_ref);
        // Absent, the agent runs in its workspace's directory.
        let dir = agent
            .cwd
            .clone()
            .or_else(|| ws.map(|w| w.path.clone()))
            .unwrap_or_default();
        if !matches_cwd(cwd, &dir) {
            continue;
        }
        if query.is_empty() {
            matched.push((agent, None));
            continue;
        }
        let project = ws
            .and_then(|w| projects.get(&w.project_id))
            .map(String::as_str)
            .unwrap_or_default();
        let model = agent.model.as_deref().unwrap_or_default();
        let provider_model = if model.is_empty() {
            String::new()
        } else {
            format!("{}/{model}", agent.provider)
        };
        let fields = [
            agent.title.as_str(),
            agent.id.as_str(),
            dir.as_str(),
            ws.map_or("", |w| w.title.as_str()),
            ws.and_then(|w| w.bookmark.as_deref()).unwrap_or_default(),
            project,
            agent.provider.as_str(),
            model,
            provider_model.as_str(),
        ];
        if let Some(class) = text_fields_match_class(query, &fields) {
            matched.push((agent, Some(class)));
        }
    }
    let ranked = |matched: &mut Vec<(Agent, Option<MatchClass>)>| {
        matched.sort_by(|(a, ca), (b, cb)| {
            compare_ranked(
                (*ca, agent_recency(a), &a.id),
                (*cb, agent_recency(b), &b.id),
            )
        });
    };
    let Some(limit) = p.limit else {
        if !query.is_empty() {
            ranked(&mut matched);
        }
        return AgentList::All(matched.into_iter().map(|(a, _)| a).collect());
    };
    if query.is_empty() {
        matched.sort_by(|(a, _), (b, _)| {
            attention_rank(a.status)
                .cmp(&attention_rank(b.status))
                .then_with(|| agent_recency(b).cmp(&agent_recency(a)))
                .then_with(|| a.id.cmp(&b.id))
        });
    } else {
        ranked(&mut matched);
    }
    let total_count = matched.len();
    let limit = clamp_limit(limit);
    AgentList::Page(AgentPage {
        agents: matched.into_iter().take(limit).map(|(a, _)| a).collect(),
        total_count,
        has_more: total_count > limit,
    })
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
    /// Omit to store only the chip. Older clients include a prompt to send.
    #[serde(default)]
    text: Option<String>,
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

#[derive(Serialize, JsonSchema)]
struct QueueDraft {
    text: String,
    images: Vec<Image>,
    #[serde(skip_serializing_if = "Option::is_none")]
    switch: Option<ProviderSwitch>,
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
    /// Idempotency key: a retried call with the same `op` returns the first
    /// call's prompt id instead of queueing again.
    #[serde(default)]
    op: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct VoiceModeParams {
    /// Agent on this host.
    id: String,
    /// Voice mode is talking to the agent: its `speak` calls are approved unasked.
    enabled: bool,
    /// Sent ahead of the agent's next prompt, once; omitted clears what is waiting.
    #[serde(default)]
    instructions: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct QueuePromptResult {
    /// The queued prompt's id.
    prompt: String,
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
    options: SessionOptions,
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
    options: SessionOptions,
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
pub(crate) async fn scoped(
    ctx: &Ctx,
    agents: &Agents,
    caller: &Caller,
    id: &str,
) -> ApiResult<Agent> {
    let agent = agents.get(id).await?;
    if !ctx.allows_workspace(caller, &agent.workspace_id).await {
        return Err(ApiError::forbidden(format!(
            "agent {id} is outside your scope"
        )));
    }
    Ok(agent)
}

/// Any agent, for the methods every caller may use on every agent: get,
/// wait, the timeline, prompt and steer. Agents message and read each other
/// across workspaces and hosts, as in the TypeScript daemon; the narrower
/// [`scoped`] and [`check_descendant`] keep the destructive methods.
pub(crate) async fn open(agents: &Agents, id: &str) -> ApiResult<Agent> {
    agents.get(id).await
}

/// An agent may not prompt or steer itself.
pub(crate) fn check_not_self(ctx: &Ctx, caller: &Caller, target: &str) -> ApiResult<()> {
    match caller {
        Caller::Agent { agent_id, host, .. } if agent_id == target && *host == ctx.host_id => Err(
            ApiError::forbidden(format!("agent {target} cannot prompt itself")),
        ),
        _ => Ok(()),
    }
}

/// `agent.prompt` after the target lookup: the self check, the sender and source, then the runtime's op-keyed admission. The
/// holder runs this for a marked daemon, so both routes keep one order.
pub(crate) async fn prompt_as(
    ctx: &Ctx,
    agents: &Agents,
    caller: &Caller,
    id: &str,
    text: String,
    images: Vec<Image>,
    op: Option<String>,
) -> ApiResult<crate::PromptResult> {
    check_not_self(ctx, caller, id)?;
    let prompt = Prompt {
        text,
        uploaded_images: Vec::new(),
        images,
        sender: caller.name().to_string(),
        source: source(ctx, agents, caller).await,
        switch: None,
        origin: paseo_core::origin::current(),
    };
    let mut receipt = agents.prompt(id, prompt, op.as_deref()).await?;
    if let Some(me) = caller.agent_ref() {
        receipt.subscribed = Some(crate::subscriptions::is_subscribed(ctx, &me, id).await?);
    }
    Ok(receipt)
}

/// `agent.create` after the caller's workspace check
/// ([`check_child_workspace`]): profile, mode and parent rules, the first
/// prompt's attribution, seeding and the runtime's op-keyed create. The
/// holder runs this for a marked daemon, so both routes keep one order.
pub(crate) async fn create_as(
    ctx: &Ctx,
    agents: &Agents,
    caller: &Caller,
    mut p: CreateParams,
) -> ApiResult<Agent> {
    if let Some(name) = p
        .profile
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        let prof = profiles::lookup(ctx, &p.provider, name)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("no {} profile {name:?}", p.provider)))?;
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
    // Like the mode: approvals an agent gave its child would skip the
    // prompts it runs under. A refusal only narrows them.
    if caller.is_agent()
        && p.tool_policy
            .as_ref()
            .is_some_and(|t| !t.preapproved.is_empty())
    {
        return Err(ApiError::forbidden(
            "agents may not preapprove tools for their children",
        ));
    }
    if caller.is_agent() && p.options.contains_key("mode") {
        return Err(ApiError::forbidden(
            "agents may not set their children's mode through options",
        ));
    }
    let caller_background = match caller {
        Caller::Agent { agent_id, host, .. } if host == &ctx.host_id => {
            agents.get(agent_id).await?.background
        }
        _ => false,
    };
    let background = p.background.unwrap_or(caller_background);
    // Never inherited: an agent's own children are hidden unless it says otherwise.
    let hidden = p.hidden.unwrap_or(caller.is_agent());
    let parent_mode = match caller {
        Caller::Agent { .. } => Some(caller_mode(ctx, agents, caller).await.map_err(|e| {
            ApiError::forbidden(format!(
                "could not look up the calling agent to check the child's mode: {e}"
            ))
        })?),
        _ => None,
    };
    let mode = agents
        .start_mode(&p.provider, p.mode, parent_mode, p.unattended)
        .await?;
    let detached = p.detached.unwrap_or(false);
    // TS create_agent: `subscribe` defaults to `!detached` for an agent caller.
    let subscriber = caller
        .agent_ref()
        .filter(|_| p.subscribe.unwrap_or(!detached));
    let parent = match caller.agent_ref() {
        _ if detached => None,
        Some(me) => Some(me),
        None => p.parent.map(|p| {
            if p.contains('/') {
                p
            } else {
                paseo_core::agent_ref(&ctx.host_id, &p)
            }
        }),
    };
    let text = p.prompt.filter(|t| !t.trim().is_empty());
    let first_prompt = if text.is_some() || !p.images.is_empty() {
        Some(Prompt {
            text: text.unwrap_or_default(),
            uploaded_images: Vec::new(),
            images: p.images,
            sender: caller.name().to_string(),
            source: source(ctx, agents, caller).await,
            switch: None,
            origin: paseo_core::origin::current(),
        })
    } else {
        None
    };
    let seed = async {
        match p.seed {
            Some(s) => crate::seed::build(ctx, caller, s).await.map(Some),
            None => Ok(None),
        }
    };
    agents
        .create(
            NewAgent {
                labels: p.labels,
                workspace_id: p
                    .workspace_id
                    .ok_or_else(|| ApiError::bad_request("workspace_id is required"))?,
                provider: p.provider,
                title: p.title.filter(|t| !t.trim().is_empty()),
                model: p.model,
                mode,
                parent,
                session_id: None,
                cwd: None,
                options: p.options,
                system_prompt: p.system_prompt.filter(|s| !s.trim().is_empty()),
                subscriber,
                tool_policy: p.tool_policy,
                create_op: p.op,
                background,
                hidden,
                account: caller.grant_account().map(str::to_owned),
            },
            seed,
            first_prompt,
        )
        .await
}

/// Where a prompt comes from: another agent's prompts go in an envelope.
async fn source(ctx: &Ctx, agents: &Agents, caller: &Caller) -> Option<Source> {
    let Caller::Agent { agent_id, host, .. } = caller else {
        return None;
    };
    let title = if host == &ctx.host_id {
        agents.get(agent_id).await.ok().map(|agent| agent.title)
    } else {
        None
    };
    Some(Source {
        host: host.clone(),
        agent_id: agent_id.clone(),
        title,
        notice: None,
    })
}

/// The folder a calling agent on this host works in; `None` for any other caller.
async fn caller_cwd(ctx: &Ctx, agents: &Agents, caller: &Caller) -> Option<std::path::PathBuf> {
    let Caller::Agent { agent_id, host, .. } = caller else {
        return None;
    };
    if host != &ctx.host_id {
        return None;
    }
    let me = agents.get(agent_id).await.ok()?;
    let cwd = match me.cwd {
        Some(cwd) => cwd,
        None => ctx.workspace(&me.workspace_id).await.ok()?.path,
    };
    Some(cwd.into())
}

/// The calling agent's provider and mode, on whichever host it lives.
pub(crate) async fn caller_mode(
    ctx: &Ctx,
    agents: &Agents,
    caller: &Caller,
) -> ApiResult<(String, Option<String>)> {
    let Caller::Agent { agent_id, host, .. } = caller else {
        return Err(ApiError::forbidden("expected an agent caller"));
    };
    if host == &ctx.host_id {
        let me = agents.get(agent_id).await?;
        return Ok((me.provider, me.mode));
    }
    let v = crate::runtime::Route::CallerMode {
        caller: caller.clone(),
    }
    .run(ctx)
    .await?;
    serde_json::from_value(v).map_err(internal)
}

/// Where a new agent starts: the workspace named, else the calling agent's own. As in TS
/// `create_agent`, an agent may name any workspace on any host. A child records the caller as
/// parent, which brings that workspace into the caller's scope.
pub(crate) async fn check_child_workspace(
    ctx: &Ctx,
    caller: &Caller,
    requested: Option<String>,
) -> ApiResult<String> {
    match (requested, caller) {
        (Some(id), _) => Ok(id),
        (
            None,
            Caller::Agent {
                host, workspace_id, ..
            },
        ) if host == &ctx.host_id => Ok(workspace_id.clone()),
        _ => Err(ApiError::bad_request(
            "workspace_id is required unless creating a child on the same host",
        )),
    }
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

/// Agents may cancel, rename, archive, unarchive, reload or delete only their
/// own descendants: these stop or remove another agent's work.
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

/// Whether `caller` may cancel or archive `target`: its own descendants, or any agent when it says
/// the user asked. The daemon cannot see that request, so like TS `archive_workspace`'s `force`
/// this guards against mistakes only.
async fn check_stop(ctx: &Ctx, agents: &Agents, caller: &Caller, p: &StopParams) -> ApiResult<()> {
    if !caller.is_agent() {
        return scoped(ctx, agents, caller, &p.id).await.map(drop);
    }
    open(agents, &p.id).await?;
    if p.user_requested {
        tracing::info!(agent = %p.id, by = %caller.name(), "stop requested by the user through an agent");
        return Ok(());
    }
    check_descendant(ctx, caller, &p.id).await.map_err(|e| {
        ApiError::forbidden(format!(
            "{}. If the user asked you to stop it, pass user_requested: true",
            e.message
        ))
    })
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
    #[serde(default)]
    include_archived: bool,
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
    let a = agents.clone();
    reg.method(
        "agent.search",
        MethodOpts::agent(
            "Full-text search over this host's timelines (messages and tool titles), best first",
        )
        .permission(Permission::WorkspaceRead),
        move |req, p: SearchParams| {
            let a = a.clone();
            async move {
                if let Some(ws) = &p.workspace_id {
                    req.ctx.check_workspace(&req.caller, ws).await?;
                }
                let limit = p
                    .limit
                    .unwrap_or(search::DEFAULT_LIMIT)
                    .clamp(1, search::MAX_LIMIT);
                let mut hits = a
                    .search(&p.query, p.workspace_id, p.archived, limit)
                    .await?;
                req.ctx
                    .retain_in_scope(&req.caller, &mut hits, |h| &h.workspace_id)
                    .await;
                ApiResult::<Vec<search::SearchHit>>::Ok(hits)
            }
        },
    );
}

/// The provider profile methods. Profiles are the daemon's, kept in its
/// database: the daemon registers these whichever runtime runs its agents,
/// and the runtime reads a profile at `agent.create` through
/// [`profiles::ProfileReader`]. Profile listings read the usage of the
/// [`ProfileUsage`] in `ctx.services`, when the daemon put one there.
pub fn register_profiles(ctx: &Ctx, reg: &mut Registry) -> anyhow::Result<()> {
    ctx.db
        .with(|c| profiles::init_schema(c).and_then(|()| profiles::init_preferences(c)))?;
    reg.method(
        "daemon.mcp_injection.get",
        MethodOpts::client("Read the host MCP injection preference")
            .permission(Permission::DaemonRead),
        move |req, _: Empty| async move {
            Ok(McpInjectionResponse {
                enabled: profiles::mcp_injection_enabled(&req.ctx).await?,
            })
        },
    );
    reg.method(
        "daemon.mcp_injection.set",
        MethodOpts::client("Set MCP injection for future agent sessions")
            .permission(Permission::DaemonManage),
        move |req, p: McpInjectionParams| async move {
            profiles::set_mcp_injection_enabled(&req.ctx, p.enabled).await?;
            Ok(McpInjectionResponse { enabled: p.enabled })
        },
    );
    reg.capability("mcp_injection_preference");
    reg.method(
        "provider.profiles.list",
        MethodOpts::agent(
            "Provider profiles (named model, mode and options), by provider and name",
        )
        .permission(Permission::DaemonRead),
        move |req, p: ProfilesListParams| async move { profiles::list(&req.ctx, p.provider).await },
    );

    reg.method(
        "provider.profiles.set",
        MethodOpts::client(
            "Create or replace a provider profile, chosen at agent.create {profile}",
        )
        .permission(Permission::DaemonManage),
        move |req, p: profiles::Profile| async move {
            let providers = req.ctx.provider_ids(&Caller::Internal).await?;
            if !providers.contains(&p.provider) {
                return Err(ApiError::bad_request(format!(
                    "unknown provider {}",
                    p.provider
                )));
            }
            profiles::set(&req.ctx, p).await
        },
    );

    reg.method(
        "provider.profiles.replace",
        MethodOpts::client("Save the host's complete agent profile list atomically").permission(Permission::DaemonManage),
        |req, p: ProfilesReplaceParams| async move { profiles::replace(&req.ctx, p.profiles).await },
    );
    reg.method(
        "profiles.list",
        MethodOpts::agent("List named launch profiles, including their delegation notes")
            .permission(Permission::DaemonRead)
            .mcp(),
        move |req, p: ProfilesListParams| async move {
            let profiles = profiles::list(&req.ctx, p.provider).await?;
            let targets: Vec<ProfileTarget> = profiles
                .iter()
                .map(|profile| ProfileTarget {
                    provider: profile.provider.clone(),
                    model: profile.model.clone(),
                })
                .collect();
            let reports = match req.ctx.services.get::<dyn ProfileUsage>() {
                Some(usage) if !targets.is_empty() => usage.profile_usage(&targets).await,
                _ => Vec::new(),
            };
            ApiResult::<AdvisorProfiles>::Ok(advisor_profiles(profiles, reports))
        },
    );
    reg.capability("agent_profiles");

    reg.method(
        "provider.profiles.delete",
        MethodOpts::client("Delete a provider profile").permission(Permission::DaemonManage),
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
    Ok(())
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct McpInjectionParams {
    enabled: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
struct McpInjectionResponse {
    enabled: bool,
}

pub fn register(reg: &mut Registry, agents: Arc<Agents>) {
    register_v12(reg, &agents);
    crate::idle_cleanup::register(reg);
    crate::origin::register(reg, agents.clone());
    // The runtime's events, for host services (`AgentApi::agent_events`).
    paseo_core::agent_api::register_events(reg);
    reg.capability("project_suggestions");
    let a = agents.clone();
    reg.method(
        "agent.sessions.recent",
        MethodOpts::internal("Session folders and activity times for project discovery"),
        move |_req, p: crate::sessions::RecentParams| {
            let providers = a.providers.clone();
            async move {
                tokio::task::spawn_blocking(move || crate::sessions::recent(&providers, p))
                    .await
                    .map_err(internal)
            }
        },
    );
    reg.capability(PROVIDER_CONTROLS);
    let a = agents.clone();
    reg.method(
        DRAFT_CONTROLS,
        MethodOpts::client("Read provider controls for a draft from an isolated session")
            .permission(Permission::DaemonRead),
        move |_req, params: DraftControlsParams| {
            let a = a.clone();
            async move { a.draft_controls(params).await }
        },
    );
    reg.capability(PROVIDER_SETTINGS);
    let a = agents.clone();
    reg.method(
        SET_PROVIDER_ENABLED,
        MethodOpts::client("Set which providers can be selected for new agents on this host")
            .permission(Permission::DaemonManage)
            .ordered(),
        move |req, p: ProviderEnabledParams| {
            let a = a.clone();
            async move {
                a.providers.set_enabled(&req.ctx, p.providers).await?;
                Ok::<_, ApiError>(a.providers.list().await)
            }
        },
    );
    reg.capability(PROVIDER_INSTANCES);
    let a = agents.clone();
    reg.method(
        LIST_INSTANCES,
        MethodOpts::client("Provider accounts with their settings forms and which secrets are set")
            .permission(Permission::DaemonRead),
        move |_req, _: Empty| {
            let a = a.clone();
            async move { ApiResult::Ok(a.providers.account_list().await) }
        },
    );
    let a = agents.clone();
    reg.method(
        PATCH_INSTANCES,
        MethodOpts::client("Add, edit and remove provider accounts on this host")
            .permission(Permission::DaemonManage)
            .ordered(),
        move |_req, p: AccountsPatch| {
            let a = a.clone();
            async move {
                a.patch_accounts(p).await?;
                ApiResult::Ok(a.providers.account_list().await)
            }
        },
    );
    let a = agents.clone();
    reg.method(
        SET_INSTANCE_SECRETS,
        MethodOpts::client("Store or clear secrets of a provider account; they are never returned")
            .permission(Permission::DaemonManage)
            .ordered(),
        move |_req, p: AccountSecretsParams| {
            let a = a.clone();
            async move { a.providers.set_account_secrets(p).await }
        },
    );
    let a = agents.clone();
    reg.method(
        REFRESH_PROVIDER_CATALOG,
        MethodOpts::client("Probe providers for their current models and modes")
            .permission(Permission::DaemonRead),
        move |_req, p: RefreshProviderCatalogParams| {
            let a = a.clone();
            async move {
                let providers = match p.providers {
                    Some(ids) => ids,
                    None => a
                        .providers
                        .list()
                        .await
                        .into_iter()
                        .filter(|p| p.available && p.enabled != Some(false))
                        .map(|p| p.id)
                        .collect(),
                };
                let outcomes = futures::future::join_all(
                    providers.into_iter().map(|id| a.refresh_catalog(id)),
                )
                .await;
                for outcome in outcomes {
                    outcome?;
                }
                Ok::<_, ApiError>(a.providers.list().await)
            }
        },
    );
    let a = agents.clone();
    reg.method(
        "provider.installation.check_updates.request",
        MethodOpts::client("Check the installed provider CLI's release channel")
            .permission(Permission::DaemonRead),
        move |_req, p: InspectProviderCliParams| {
            let a = a.clone();
            async move { a.check_cli_updates(&p.provider, p.refresh).await }
        },
    );
    let a = agents.clone();
    reg.method(
        "provider.installation.update.start",
        MethodOpts::client("Start or join an update and return its current operation")
            .permission(Permission::DaemonManage),
        move |_req, p: UpdateProviderCliParams| {
            let a = a.clone();
            async move { a.start_cli_update(p.provider, false).await }
        },
    );
    let a = agents.clone();
    reg.topic::<UpdateProviderCliParams, _, _>(
        UPDATE_TOPIC,
        MethodOpts::client("Current update with bounded output, replaced as it progresses")
            .permission(Permission::DaemonRead),
        move |req| {
            let a = a.clone();
            async move {
                let p: UpdateProviderCliParams = serde_json::from_value(req.params)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                a.subscribe_cli_updates(&p.provider)
            }
        },
    );
    reg.topic_events::<crate::runtime::CliUpdateSnapshot, crate::runtime::CliUpdateSnapshot>(
        UPDATE_TOPIC,
    );
    let a = agents.clone();
    reg.capability(PROVIDER_CLI_UPDATE);
    reg.method(
        UPDATE_PROVIDER_CLI,
        MethodOpts::client("Run the installed provider CLI's own updater")
            .permission(Permission::DaemonManage),
        move |_req, p: UpdateProviderCliParams| {
            let a = a.clone();
            async move {
                a.start_cli_update(p.provider, true)
                    .await
                    .map(|_| paseo_core::Done::ok())
            }
        },
    );
    let a = agents.clone();
    reg.capability(PROVIDER_CLI_INSPECT);
    reg.method(
        INSPECT_PROVIDER_CLI,
        MethodOpts::client(
            "The provider CLI's installed version from `<cli> --version`, cached 30s; `inspection` is null for a provider that reports no installation",
        ).permission(Permission::DaemonRead),
        move |_req, p: InspectProviderCliParams| {
            let a = a.clone();
            async move { ApiResult::Ok(a.inspect_provider_cli(&p.provider, p.refresh).await) }
        },
    );
    let a = agents.clone();
    reg.method(
        paseo_core::agent_api::PROVIDER_ACCOUNTS,
        MethodOpts::internal("How each provider account launches, without its secrets"),
        move |_req, _: Empty| {
            let a = a.clone();
            async move { ApiResult::Ok(a.providers.account_launches().await) }
        },
    );
    let a = agents.clone();
    reg.method(
        paseo_core::agent_api::PROVIDER_PLUGINS_RELOAD,
        MethodOpts::internal(
            "Read the plugin settings again: the providers launched from now on follow them",
        ),
        move |_req, _: Empty| {
            let a = a.clone();
            async move {
                a.reload_provider_plugins().await?;
                ApiResult::Ok(paseo_core::Done::ok())
            }
        },
    );
    let a = agents.clone();
    reg.method(
        paseo_core::agent_api::AGENT_ACCOUNT_CHANGED,
        MethodOpts::internal(
            "An account was revoked or narrowed: cancel the running turns it may no longer run",
        ),
        move |_req, p: AccountChangedParams| {
            let a = a.clone();
            async move {
                let cancelled = a.account_changed(&p.account_id).await?;
                ApiResult::Ok(serde_json::json!({ "cancelled": cancelled }))
            }
        },
    );
    let a = agents.clone();
    reg.method(
        "provider.list",
        MethodOpts::agent("Agent providers with availability and last-seen models and modes")
            .permission(Permission::DaemonRead)
            .mcp(),
        move |req, p: ProviderListParams| {
            let a = a.clone();
            async move {
                let probe = p.probe.unwrap_or(true).then_some(PROBE_WAIT);
                // An agent sees the models of its own workspace (TS `list_models`).
                let list = match caller_cwd(&req.ctx, &a, &req.caller).await {
                    Some(cwd) => a.workspace_catalog(cwd, probe).await,
                    None => a.provider_catalog(probe).await,
                };
                ApiResult::<Vec<ProviderInfo>>::Ok(list)
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.create",
        MethodOpts::agent("Create an agent in a workspace, optionally sending a first prompt")
            .permission(Permission::WorkspaceWrite)
            .mcp(),
        move |req, mut p: CreateParams| {
            let a = a.clone();
            async move {
                p.workspace_id =
                    Some(check_child_workspace(&req.ctx, &req.caller, p.workspace_id).await?);
                create_as(&req.ctx, &a, &req.caller, p).await
            }
        },
    );
    reg.capability(TOOL_POLICY);

    let a = agents.clone();
    reg.method(
        "agent.list",
        MethodOpts::agent("List agents, optionally by workspace and archived state")
            .permission(Permission::WorkspaceRead)
            .mcp(),
        move |req, p: ListParams| {
            let a = a.clone();
            async move {
                let mut all = a.list(p.workspace_id.clone(), p.archived).await?;
                if p.include_background != Some(true) {
                    without_background(&req.ctx, &mut all).await;
                }
                req.ctx
                    .retain_in_session(&mut all, |a| &a.workspace_id)
                    .await;
                query_agents(&req.ctx, all, &p).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.get",
        MethodOpts::agent("One agent: its status, provider, model, mode and title")
            .permission(Permission::WorkspaceRead)
            .mcp(),
        move |_req, p: IdParams| {
            let a = a.clone();
            async move { open(&a, &p.id).await }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.prompt",
        MethodOpts::agent("Send a prompt, queued while a turn runs. Does not change subscriptions. When subscribed, end your turn to receive the finish report. Otherwise use agent_subscription_add for future reports")
            .permission(Permission::WorkspaceWrite)
            .mcp(),
        move |req, p: PromptParams| {
            let a = a.clone();
            async move {
                if p.text.trim().is_empty() && p.images.is_empty() {
                    return Err(ApiError::bad_request("empty prompt"));
                }
                open(&a, &p.id).await?;
                prompt_as(&req.ctx, &a, &req.caller, &p.id, p.text, p.images, p.op).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.reaction.add",
        MethodOpts::client(
            "Store an emoji on a reply. If text is supplied, also send it as a prompt.",
        )
        .permission(Permission::WorkspaceWrite),
        move |req, p: ReactionParams| {
            let a = a.clone();
            async move {
                let emoji = p.emoji.trim();
                if emoji.is_empty() || emoji.len() > 32 || emoji.chars().any(char::is_control) {
                    return Err(ApiError::bad_request("not an emoji"));
                }
                if p.text.as_ref().is_some_and(|text| text.trim().is_empty()) {
                    return Err(ApiError::bad_request("empty prompt"));
                }
                if p.anchor.as_ref().is_some_and(|a| a.quote.trim().is_empty()) {
                    return Err(ApiError::bad_request("empty anchor"));
                }
                scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                let item = a
                    .react(&p.id, &p.item, emoji, p.anchor, req.caller.name())
                    .await?;
                let prompt = match p.text {
                    Some(text) => {
                        Some(prompt_as(&req.ctx, &a, &req.caller, &p.id, text, vec![], None).await?)
                    }
                    None => None,
                };
                Ok(ReactionResult { item, prompt })
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.cancel",
        MethodOpts::agent("Cancel the running turn and pause queued prompts. For an agent you did not start, only when the user asked: pass user_requested")
            .permission(Permission::WorkspaceWrite)
            .mcp(),
        move |req, p: StopParams| {
            let a = a.clone();
            async move {
                check_stop(&req.ctx, &a, &req.caller, &p).await?;
                a.cancel(&p.id, req.caller.name()).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.queue",
        MethodOpts::agent("An agent's queued prompts, next first")
            .permission(Permission::WorkspaceRead),
        move |req, p: IdParams| {
            let a = a.clone();
            async move {
                scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                a.queue(&p.id).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.queue.promote",
        MethodOpts::client(
            "Run queued prompts through the selected row in order. `behavior` `steer` (default) steers it into the running turn when the agent has the `steer` capability, else cancels the turn; `interrupt` cancels the turn and runs it next. The rest of the queue is kept",
        ).permission(Permission::WorkspaceWrite),
        move |req, p: PromoteParams| {
            let a = a.clone();
            async move {
                a.promote(&p.id, &p.prompt, req.caller.name(), p.behavior)
                    .await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.queue.draft",
        MethodOpts::client("Read a queued user prompt in full before withdrawing it for editing")
            .permission(Permission::WorkspaceRead),
        move |_req, p: QueuedParams| {
            let a = a.clone();
            async move {
                let draft = a.queue_draft(&p.id, &p.prompt).await?;
                ApiResult::Ok(QueueDraft {
                    text: draft.text,
                    images: draft.images,
                    switch: draft.switch,
                })
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.queue.remove",
        MethodOpts::client("Drop a queued prompt").permission(Permission::WorkspaceWrite),
        move |_req, p: QueuedParams| {
            let a = a.clone();
            async move {
                let queue = a.remove_queued(&p.id, &p.prompt).await?;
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
                let prompt = a
                    .queue_prompt(&p.id, p.text, &p.sender, p.op.as_deref())
                    .await?;
                ApiResult::<QueuePromptResult>::Ok(QueuePromptResult { prompt })
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.voice_mode.set",
        MethodOpts::internal(
            "Voice mode starts or stops talking to an agent on this host (the extras voice service)",
        ),
        move |_req, p: VoiceModeParams| {
            let a = a.clone();
            async move {
                a.set_voice_mode(&p.id, p.enabled, p.instructions).await?;
                ApiResult::Ok(paseo_core::Done::ok())
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.permission.decide",
        MethodOpts::client("Answer a pending permission by action or behavior")
            .permission(Permission::WorkspaceWrite),
        move |req, p: crate::runtime::PermissionDecisionParams| {
            let a = a.clone();
            async move {
                if paseo_core::grants::is_host_approval(&p.request_id) {
                    req.ctx
                        .check_permission(
                            &req.caller,
                            Some(Permission::TunnelManage),
                            "agent.permission.decide",
                        )
                        .await?;
                }
                a.decide(&p, req.caller.name()).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        paseo_core::agent_api::HOST_APPROVAL_ASK,
        MethodOpts::internal(
            "Ask a person, in the agent's chat, to approve a change to this host: waits for the answer. Answering needs tunnel.manage",
        ),
        move |_req, p: HostApprovalParams| {
            let a = a.clone();
            async move {
                let approved = a.ask_host_approval(&p).await?;
                ApiResult::Ok(serde_json::json!({ "approved": approved }))
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.permission.respond",
        MethodOpts::agent(
            "Answer a permission request with one of its options (agents: only with the user's grant)",
        ).permission(Permission::WorkspaceWrite)
        .mcp(),
        move |req, p: RespondParams| {
            let a = a.clone();
            async move {
                paseo_core::grants::check_answer(&req.ctx, &req.caller, &p.id, &p.request_id).await?;
                a.respond(
                    &p.id,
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
        MethodOpts::client("Switch the agent's model").permission(Permission::WorkspaceWrite),
        move |_req, p: ModelParams| {
            let a = a.clone();
            async move { a.configure(&p.id, Configuration::Model(p.model)).await }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.set_mode",
        MethodOpts::client("Switch the agent's mode").permission(Permission::WorkspaceWrite),
        move |_req, p: ModeParams| {
            let a = a.clone();
            async move { a.configure(&p.id, Configuration::Mode(p.mode)).await }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.set_option",
        MethodOpts::client(
            "Set a session config option such as the thinking level: `key` is its id or category",
        )
        .permission(Permission::WorkspaceWrite),
        move |_req, p: OptionParams| {
            let a = a.clone();
            async move {
                a.configure(
                    &p.id,
                    Configuration::Option {
                        key: p.key,
                        value: p.value,
                    },
                )
                .await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.config.apply",
        MethodOpts::client("Apply an agent's model, mode and session options together")
            .permission(Permission::WorkspaceWrite),
        move |_req, p: ApplyConfigParams| {
            let a = a.clone();
            async move {
                let config = ProviderSwitch {
                    provider: p.provider,
                    model: p.model,
                    mode: p.mode,
                    options: p.options,
                    when_settled: false,
                };
                a.configure(&p.id, Configuration::Apply(config)).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.provider.switch",
        MethodOpts::client(
            "Move an agent to another provider, keeping its timeline; the new provider's session starts with the conversation so far. Queued behind a running turn with its prompt",
        ).permission(Permission::WorkspaceWrite),
        move |req, p: SwitchParams| {
            let a = a.clone();
            async move {
                let text = p.prompt.unwrap_or_default();
                let prompt = (!text.trim().is_empty() || !p.images.is_empty()).then(|| Prompt {
                    text,
                    uploaded_images: Vec::new(),
                    images: p.images,
                    sender: req.caller.name().to_string(),
                    source: None,
                    switch: None,
                    origin: paseo_core::origin::current(),
                });
                let sw = ProviderSwitch {
                    provider: p.provider,
                    model: p.model.filter(|m| !m.trim().is_empty()),
                    mode: p.mode.filter(|m| !m.trim().is_empty()),
                    options: p.options,
                    when_settled: false,
                };
                a.switch_provider(&p.id, sw, prompt).await
            }
        },
    );
    reg.capability(PROVIDER_SWITCHING);

    let a = agents.clone();
    reg.method(
        "agent.options.list",
        MethodOpts::client("The session config options the agent's adapter offers")
            .permission(Permission::WorkspaceRead),
        move |_req, p: IdParams| {
            let a = a.clone();
            async move {
                let options = a.options(&p.id).await?;
                ApiResult::Ok(OptionsList { options })
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.commands.list",
        MethodOpts::client(
            "The slash commands (commands, skills, prompts) an agent's session offers, or a draft's: of an agent by `id`, else of `provider` in `cwd`",
        ).permission(Permission::DaemonRead),
        move |req, p: CommandsParams| {
            let a = a.clone();
            async move {
                let commands = match p.id {
                    Some(id) => {
                        let agent = scoped(&req.ctx, &a, &req.caller, &id).await?;
                        a.commands(&agent).await?
                    }
                    None => {
                        let provider = p.provider.ok_or_else(|| {
                            ApiError::bad_request("give `id`, or `provider` and `cwd`")
                        })?;
                        a.provider_commands(&provider, &p.cwd.unwrap_or_default()).await?
                    }
                };
                ApiResult::Ok(CommandsList { commands })
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.archive",
        MethodOpts::agent(
            "Archive an agent and its children in the same workspace: stops their processes and revokes their tokens. Archiving yourself happens after your turn ends. For another agent you did not start, only when the user asked: pass user_requested",
        ).permission(Permission::WorkspaceWrite)
        .mcp(),
        move |req, p: StopParams| {
            let a = a.clone();
            async move {
                let target = paseo_core::agent_ref(&req.ctx.host_id, &p.id);
                if req.caller.agent_ref() == Some(target) {
                    return a.archive_self(&p.id).await;
                }
                check_stop(&req.ctx, &a, &req.caller, &p).await?;
                crate::subscriptions::ARCHIVED_BY
                    .scope(req.caller.agent_ref(), a.archive(&p.id))
                    .await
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
        "agent.detach",
        MethodOpts::client("Detach an agent from its parent and clear its open-tab marks and parent-bound subscription")
            .permission(Permission::WorkspaceWrite),
        move |req, p: IdParams| {
            let a = a.clone();
            async move {
                scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                a.detach(&p.id).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.tab.set",
        MethodOpts::client(
            "Mark an agent open or closed in one client's tab; parent archive detaches a child open in any client's tab instead of archiving it",
        ).permission(Permission::WorkspaceWrite),
        move |req, p: TabParams| {
            let a = a.clone();
            async move {
                scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                a.set_open_tab(&p.id, &p.client, p.open).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.hidden.set",
        MethodOpts::client(
            "Keep an agent out of auto-opened tabs, or show it again (`Agent.hidden`). Lists and subagent lists still return it.",
        ).permission(Permission::WorkspaceWrite),
        move |req, p: HiddenParams| {
            let a = a.clone();
            async move {
                scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                a.set_hidden(&p.id, p.hidden).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.session.reload",
        MethodOpts::client("Restart an agent's provider session and keep its timeline and queue")
            .permission(Permission::WorkspaceWrite),
        move |req, p: IdParams| {
            let a = a.clone();
            async move {
                scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                check_descendant(&req.ctx, &req.caller, &p.id).await?;
                a.reload(&p.id, req.caller.name()).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.unarchive",
        MethodOpts::agent("Restore an archived agent").permission(Permission::WorkspaceWrite),
        move |req, p: IdParams| {
            let a = a.clone();
            async move {
                let agent = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                check_descendant(&req.ctx, &req.caller, &p.id).await?;
                if agent.archived {
                    check_unarchivable_workspace(&req.ctx, &agent.workspace_id).await?;
                }
                a.unarchive(&p.id).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.rename",
        MethodOpts::agent("Set an agent's title")
            .permission(Permission::WorkspaceWrite)
            .mcp(),
        move |req, p: RenameParams| {
            let a = a.clone();
            async move {
                scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                check_descendant(&req.ctx, &req.caller, &p.id).await?;
                a.rename(&p.id, &p.title).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.delete",
        MethodOpts::agent("Delete an archived agent and its timeline")
            .permission(Permission::WorkspaceWrite)
            .mcp(),
        move |req, p: IdParams| {
            let a = a.clone();
            async move {
                scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                check_descendant(&req.ctx, &req.caller, &p.id).await?;
                a.delete(&p.id).await?;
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
        .permission(Permission::WorkspaceRead)
        .mcp(),
        move |req, p: WaitParams| {
            let a = a.clone();
            async move {
                open(&a, &p.id).await?;
                let timeout = p
                    .timeout_ms
                    .map(Duration::from_millis)
                    .unwrap_or(DEFAULT_WAIT);
                let caller = match &req.caller {
                    Caller::Agent { host, agent_id, .. }
                        if req.ctx.is_local_host(Some(host)) && agent_id != &p.id =>
                    {
                        Some(agent_id.as_str())
                    }
                    _ => None,
                };
                a.wait_for_agent(&p.id, timeout, caller).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.timeline.get",
        MethodOpts::agent(
            "Timeline items of an agent, oldest first: the latest `limit`, or those after `after`",
        )
        .permission(Permission::WorkspaceRead)
        .mcp(),
        move |_req, p: TimelineParams| {
            let a = a.clone();
            async move {
                open(&a, &p.id).await?;
                let limit = p.limit.unwrap_or(DEFAULT_TIMELINE_LIMIT).clamp(1, MAX_PAGE);
                let page = match p.after {
                    Some(after) => Page::After(Some(after), Some(limit)),
                    None => Page::Before {
                        before: None,
                        limit,
                        probe: false,
                    },
                };
                let items = a.timeline(&p.id, page).await?.items;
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
        )
        .permission(Permission::WorkspaceRead),
        move |_req, p: PageParams| {
            let a = a.clone();
            async move {
                open(&a, &p.id).await?;
                let limit = p.limit.unwrap_or(DEFAULT_TIMELINE_LIMIT).clamp(1, MAX_PAGE);
                a.timeline(
                    &p.id,
                    Page::Before {
                        before: p.before,
                        limit,
                        probe: true,
                    },
                )
                .await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.permissions",
        MethodOpts::agent(
            "Permission requests waiting for an answer, oldest first: of one agent, or of all",
        )
        .permission(Permission::WorkspaceRead)
        .mcp(),
        move |req, p: OptIdParams| {
            let a = a.clone();
            async move {
                let pending: Vec<PendingPermission> = match &p.id {
                    Some(id) => {
                        open(&a, id).await?;
                        a.permissions(id).await?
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
        MethodOpts::client("Adopt a provider session started outside Paseo, with its history")
            .permission(Permission::WorkspaceWrite),
        move |req, p: ImportParams| {
            let a = a.clone();
            async move {
                // Keep the provider's session in the directory it originally ran in.
                let root = req.ctx.workspace(&p.workspace_id).await?.path;
                let cwd = import_cwd(&root, p.cwd.as_deref())?;
                a.verify_session(&cwd, &p.provider, &p.session_id).await?;
                let root_dir = std::fs::canonicalize(&root).map_err(internal)?;
                let subfolder = (cwd != root_dir).then(|| cwd.to_string_lossy().into_owned());
                a.import(NewAgent {
                    labels: Default::default(),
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
                    subscriber: None,
                    tool_policy: None,
                    create_op: None,
                    background: false,
                    hidden: false,
                    account: req.caller.grant_account().map(str::to_owned),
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
        ).permission(Permission::WorkspaceRead),
        move |req, p: SessionsParams| {
            let a = a.clone();
            async move {
                let cwd = match (p.cwd, p.workspace_id) {
                    (Some(cwd), _) => {
                        req.ctx
                            .check_host_read(&req.caller, &cwd, "agent.sessions.list")
                            .await?;
                        cwd
                    }
                    (None, Some(ws)) => req.ctx.workspace(&ws).await?.path,
                    (None, None) => {
                        return Err(ApiError::bad_request("give workspace_id or cwd"));
                    }
                };
                let limit = p.limit.unwrap_or(DEFAULT_SESSIONS).clamp(1, MAX_SESSIONS);
                a.provider_sessions(cwd, p.provider, limit).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.steer",
        MethodOpts::agent(
            "Send text into the running turn (agents with the `steer` capability); with no turn running it is sent as the next prompt",
        ).permission(Permission::WorkspaceWrite)
        .mcp(),
        move |req, p: SteerParams| {
            let a = a.clone();
            async move {
                if p.text.trim().is_empty() && p.images.is_empty() {
                    return Err(ApiError::bad_request("empty prompt"));
                }
                open(&a, &p.id).await?;
                check_not_self(&req.ctx, &req.caller, &p.id)?;
                let r: SteerResult = a
                    .steer(&p.id, Prompt {
                        text: p.text,
                        uploaded_images: Vec::new(),
                        images: p.images,
                        sender: req.caller.name().to_string(),
                        source: source(&req.ctx, &a, &req.caller).await,
                        switch: None,
                        origin: paseo_core::origin::current(),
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
        ).permission(Permission::WorkspaceRead),
        move |req, p: TaskListParams| {
            let a = a.clone();
            async move {
                scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                a.tasks(&p.id).await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.task.stop",
        MethodOpts::client(
            "Stop a background task, or all of them without `task_id` (agents with the `background_tasks` capability)",
        ).permission(Permission::WorkspaceWrite),
        move |req, p: TaskStopParams| {
            let a = a.clone();
            async move {
                scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                a.stop_task(&p.id, p.task_id.as_deref()).await?;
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
            "Subagents the agent's provider session launched (including nested provider sessions)",
        )
        .permission(Permission::WorkspaceRead),
        move |req, p: SubagentListParams| {
            let a = a.clone();
            async move {
                let agent = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                let (mut list, _) = a.subagent_roster(&agent, None).await?;
                if !p.include_archived {
                    list.subagents.retain(|child| child.archived_at.is_none());
                }
                Ok::<_, ApiError>(list)
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.subagent.timeline",
        MethodOpts::client("A page of one provider subagent's timeline, read from its transcript")
            .permission(Permission::WorkspaceRead),
        move |req, p: SubagentTimelineParams| {
            let a = a.clone();
            async move {
                let agent = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                let page = subagents::Page {
                    after: p.after,
                    before: p.before,
                    limit: p.limit,
                };
                a.subagent_timeline(&agent, &p.subagent, page).await
            }
        },
    );
    let a = agents.clone();
    reg.method(
        SUBAGENT_ARCHIVE,
        MethodOpts::client("Archive finished provider subagents, skipping running children")
            .permission(Permission::WorkspaceWrite),
        move |req, p: subagents::SubagentArchiveParams| {
            let a = a.clone();
            async move {
                let agent = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                let (_, result) = a.subagent_roster(&agent, Some(p)).await?;
                Ok::<_, ApiError>(result)
            }
        },
    );
    reg.capability(PROVIDER_SUBAGENT_ARCHIVE);
    reg.capability(PROVIDER_SUBAGENTS);

    let a = agents.clone();
    reg.topic::<Empty, _, _>(
        AGENTS_TOPIC,
        MethodOpts::client("Agents: snapshot then upsert deltas")
            .permission(Permission::WorkspaceRead),
        move |req| {
            let a = a.clone();
            async move { a.subscribe_agents(req.from).await }
        },
    );
    use crate::runtime::AgentDirectoryRow;
    reg.topic_events::<Vec<AgentDirectoryRow>, paseo_protocol::CollectionChange<AgentDirectoryRow>>(AGENTS_TOPIC);
    for (cap, _) in TOPIC_CAPABILITIES {
        reg.capability(cap);
    }

    let a = agents.clone();
    reg.topic::<IdParams, _, _>(
        QUEUE_TOPIC,
        MethodOpts::client(
            "An agent's queued prompts: snapshot = `agent.queue`, delta = the full new queue",
        )
        .permission(Permission::WorkspaceRead),
        move |req| {
            let a = a.clone();
            async move {
                let p: IdParams = serde_json::from_value(req.params)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                a.subscribe_queue(&p.id).await
            }
        },
    );
    reg.topic_events::<Vec<QueuedPrompt>, Vec<QueuedPrompt>>(QUEUE_TOPIC);

    let a = agents.clone();
    reg.topic::<IdParams, _, _>(
        TASKS_TOPIC,
        MethodOpts::client(
            "An agent's background tasks: snapshot = `agent.tasks`, delta = the full new list",
        )
        .permission(Permission::WorkspaceRead),
        move |req| {
            let a = a.clone();
            async move {
                let p: IdParams = serde_json::from_value(req.params)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                a.subscribe_tasks(&p.id).await
            }
        },
    );
    reg.topic_events::<Vec<BackgroundTask>, Vec<BackgroundTask>>(TASKS_TOPIC);

    let a = agents;
    reg.topic::<TimelineSubParams, _, _>(
        TIMELINE_TOPIC,
        MethodOpts::client(
            "An agent's timeline: snapshot then item upserts; watches the agent. With `since_rev`, the snapshot has only newer items",
        ).permission(Permission::WorkspaceRead),
        move |req| {
            let a = a.clone();
            async move {
                let p: TimelineSubParams = serde_json::from_value(req.params)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                let mut sub = a.subscribe_timeline(&p.id, req.from, p.since_rev).await?;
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
    use serde_json::json;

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

#[cfg(test)]
mod list_query_tests {
    use super::*;
    use serde_json::json;

    fn agent(id: &str, title: &str, status: &str, updated_at: i64, ws: &str) -> Agent {
        serde_json::from_value(json!({
            "id": id, "workspace_id": ws, "provider": "claude", "title": title,
            "status": status, "model": "opus", "archived": false,
            "created_at": 0, "updated_at": updated_at, "capabilities": [],
        }))
        .expect("an agent")
    }

    fn workspace(id: &str, path: &str, title: &str) -> Option<Workspace> {
        serde_json::from_value(json!({
            "id": id, "project_id": "prj_1", "kind": "added", "path": path, "title": title,
            "archived": false, "created_by_daemon": true, "created_at": 0,
        }))
        .map(Some)
        .expect("a workspace")
    }

    fn params(v: serde_json::Value) -> ListParams {
        serde_json::from_value(v).expect("params")
    }

    fn ids(list: &AgentList) -> Vec<&str> {
        let agents = match list {
            AgentList::All(a) => a,
            AgentList::Page(p) => &p.agents,
        };
        agents.iter().map(|a| a.id.as_str()).collect()
    }

    fn fixture() -> (
        Vec<Agent>,
        HashMap<String, Option<Workspace>>,
        HashMap<String, String>,
    ) {
        let agents = vec![
            agent("a1", "Fix auth bug", "idle", 10, "ws_1"),
            agent("a2", "Write docs", "running", 5, "ws_2"),
            agent("a3", "Oauth refresh", "blocked", 1, "ws_1"),
            agent("a4", "Release", "idle", 20, "ws_2"),
        ];
        let workspaces = HashMap::from([
            (
                "ws_1".to_string(),
                workspace("ws_1", "/repo/auth", "Auth work"),
            ),
            ("ws_2".to_string(), workspace("ws_2", "/repo/docs", "Docs")),
        ]);
        let projects = HashMap::from([("prj_1".to_string(), "paseo".to_string())]);
        (agents, workspaces, projects)
    }

    // TS `directory.test.ts`: without `limit` the list is every match, as before.
    #[test]
    fn without_limit_every_agent_comes_back_as_a_list() {
        let (agents, ws, pr) = fixture();
        let list = select_agents(agents, &ws, &pr, &params(json!({})));
        assert!(matches!(list, AgentList::All(_)));
        assert_eq!(ids(&list), ["a1", "a2", "a3", "a4"]);
    }

    // TS `queryAgents` with order "attention": waiting agents, then running, then recent.
    #[test]
    fn a_page_puts_waiting_and_running_agents_first_and_counts_the_rest() {
        let (agents, ws, pr) = fixture();
        let list = select_agents(agents, &ws, &pr, &params(json!({"limit": 3})));
        let AgentList::Page(page) = &list else {
            panic!("a page");
        };
        assert_eq!(ids(&list), ["a3", "a2", "a4"]);
        assert_eq!((page.total_count, page.has_more), (4, true));
    }

    // TS `agentQueryMatchClass`: word matches before inside-word ones, across title, workspace
    // and directory fields; agents matching no token are left out.
    #[test]
    fn a_query_ranks_word_matches_first_across_fields() {
        let (agents, ws, pr) = fixture();
        let list = select_agents(
            agents,
            &ws,
            &pr,
            &params(json!({"query": "auth", "limit": 20})),
        );
        // a1: "auth" in its title; a3: only inside "Oauth" in its title, but its workspace
        // "Auth work" matches as a word, so recency orders them.
        assert_eq!(ids(&list), ["a1", "a3"]);
        let (agents, ws, pr) = fixture();
        let list = select_agents(agents, &ws, &pr, &params(json!({"query": "uth bug"})));
        assert_eq!(ids(&list), ["a1"]);
        let (agents, ws, pr) = fixture();
        let list = select_agents(agents, &ws, &pr, &params(json!({"query": "claude/opus"})));
        assert_eq!(ids(&list).len(), 4);
    }

    #[test]
    fn discovery_matches_every_label_before_counting() {
        let (mut agents, ws, pr) = fixture();
        agents[0].labels.insert("role".into(), "lead".into());
        agents[1].labels.insert("role".into(), "lead".into());
        agents[1].labels.insert("team".into(), "docs".into());
        let result = select_agents(
            agents,
            &ws,
            &pr,
            &params(json!({"labels":{"role":"lead","team":"docs"},"limit":1})),
        );
        assert_eq!(ids(&result), ["a2"]);
        assert!(matches!(
            result,
            AgentList::Page(AgentPage {
                total_count: 1,
                has_more: false,
                ..
            })
        ));
    }

    #[test]
    fn cwd_and_status_filters_narrow_the_list() {
        let (agents, ws, pr) = fixture();
        let list = select_agents(agents, &ws, &pr, &params(json!({"cwd": "/repo/docs"})));
        assert_eq!(ids(&list), ["a2", "a4"]);
        let (agents, ws, pr) = fixture();
        let list = select_agents(
            agents,
            &ws,
            &pr,
            &params(json!({"statuses": ["idle"], "cwd": "/repo"})),
        );
        assert_eq!(ids(&list), ["a1", "a4"]);
    }
}
