//! `agent.provider.switch_many`: move a provider's agents to another provider
//! by a map of models, efforts and modes, each through the in-place
//! `agent.provider.switch`. The user starts it; nothing here watches quota.
//!
//! Without a map the call only previews, on a map it suggests: what the user
//! applied last time, else a model of the same class, the nearest effort and a
//! mode that allows no more. The user edits that map and applies it.
//!
//! An agent that works switches when its work ends, or at once with `force`.
//! An agent may call this for the user, for every agent of the host. Applying
//! then needs a message the user sent it after it previewed: its go-ahead.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use paseo_core::ids::now_ms;
use paseo_core::{ApiError, ApiResult, Caller, Ctx, MethodOpts, Permission, Registry, internal};
use paseo_protocol::types::{Agent, AgentStatus, TimelineItem, TimelineKind};
use rusqlite::{OptionalExtension, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api::caller_mode;
use crate::providers::{Choice, ProviderInfo};
use crate::runtime::{Agents, ProviderSwitch, SWITCH_RESUME, SWITCH_SENDER};
use crate::subagents::SubagentStatus;

pub(crate) const CAPABILITY: &str = "provider_switch_many";
pub(crate) const METHOD: &str = "agent.provider.switch_many";

const EFFORT: &str = "thought_level";
/// Agents without a turn for this long stay, unless named.
const INACTIVE_AFTER_DAYS: u32 = 3;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// How often a waiting switch checks whether the agent's work has ended.
const SETTLE_POLL: Duration = Duration::from_secs(1);
/// How many of an agent's latest timeline items hold the user's go-ahead.
const REPLY_ITEMS: u64 = 200;

#[derive(Deserialize, JsonSchema)]
struct SwitchManyParams {
    /// Move agents of this provider.
    from: String,
    /// To this one.
    to: String,
    /// The map. Absent: suggest one, which only a preview may do.
    #[serde(default)]
    map: Option<SwitchMap>,
    /// The agents to move. Required with `apply`; a preview without it covers
    /// every agent of `from`.
    #[serde(default)]
    ids: Option<Vec<String>>,
    /// Switch the agents. Off: report what would happen. An agent must preview
    /// first, show the user the map and the agents, and wait for their answer.
    #[serde(default)]
    apply: bool,
    /// Stop agents that work and switch them now. Their unfinished turn,
    /// permission requests and background work end; the new provider is told to
    /// go on. Off: they switch when their work ends. Only when the user asks.
    #[serde(default)]
    force: bool,
    /// Agents whose last turn is older are `inactive`: a preview leaves them
    /// out, and they switch only when named in `ids`. Default 3; 0 for no limit.
    #[serde(default)]
    inactive_after_days: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
struct SwitchMap {
    /// The first rule that matches an agent applies.
    rules: Vec<Rule>,
    /// The target's mode for each source mode. An agent whose mode is missing
    /// here is blocked, so a switch never changes permissions unseen.
    #[serde(default)]
    modes: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
struct Rule {
    /// The source model's id. Absent: agents with no model recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    /// The source effort. Absent: any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
    to_model: String,
    /// Absent: the source's effort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    to_effort: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
struct Setup {
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum State {
    /// Can switch now.
    Ready,
    /// Works, or has background work a switch would end. Applied, it switches
    /// when that ends, or at once with `force`.
    Busy,
    /// No turn for a while. It switches only when named.
    Inactive,
    /// The map does not cover it, or the target does not offer what it asks for.
    Blocked,
    Switched,
    /// Will switch when its work ends. `agent.queue.remove` cancels it.
    Waiting,
    /// Forced: its work is being stopped, then it switches.
    Switching,
    Failed,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Entry {
    id: String,
    title: String,
    workspace_id: String,
    background: bool,
    from: Setup,
    #[serde(skip_serializing_if = "Option::is_none")]
    to: Option<Setup>,
    state: State,
    /// Why it is `busy`, `waiting`, `blocked` or `failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct SwitchMany {
    /// The map used: the one sent, or the suggestion to edit and send back.
    map: SwitchMap,
    agents: Vec<Entry>,
}

impl Rule {
    fn matches(&self, from: &Setup) -> bool {
        self.model == from.model && (self.effort.is_none() || self.effort == from.effort)
    }
}

/// What `from` becomes on `target`, or why it cannot move. A model list the
/// host has not loaded yet checks nothing: the switch itself still reports.
fn plan(from: &Setup, map: &SwitchMap, target: &ProviderInfo) -> Result<Setup, String> {
    let rule = map
        .rules
        .iter()
        .find(|r| r.matches(from))
        .ok_or_else(|| "no rule matches its model and effort".to_string())?;
    let mut effort = rule.to_effort.clone().or_else(|| from.effort.clone());
    if !target.models.is_empty() {
        let model = target
            .models
            .iter()
            .find(|m| m.id == rule.to_model)
            .ok_or_else(|| format!("{} has no model {}", target.name, rule.to_model))?;
        if model.thinking_options.is_empty() {
            // Unknown levels (Antigravity lists the selected model's only):
            // an effort the user chose goes through, a carried one does not.
            effort = rule.to_effort.clone();
        } else if let Some(effort) = &effort
            && !model.thinking_options.iter().any(|o| o.id == *effort)
        {
            return Err(format!("{} has no effort {effort}", rule.to_model));
        }
    }
    let mode = match &from.mode {
        None => None,
        Some(mode) => Some(
            map.modes
                .get(mode)
                .cloned()
                .ok_or_else(|| format!("no mapping for mode {mode}"))?,
        ),
    };
    if let Some(mode) = &mode
        && !target.modes.is_empty()
        && !target.modes.iter().any(|m| m.id == *mode)
    {
        return Err(format!("{} has no mode {mode}", target.name));
    }
    Ok(Setup {
        model: Some(rule.to_model.clone()),
        effort,
        mode,
    })
}

/// A model's class, from the names vendors give their sizes. Only a suggestion
/// rests on it; an unknown name gets the target's default model.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Class {
    Deep,
    Balanced,
    Fast,
}

/// The word of `model` that names its line, and the line's class.
fn line(model: &str) -> Option<(String, Class)> {
    model
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find_map(|word| {
            let class = match word {
                "opus" | "fable" | "sol" | "astra" | "pro" => Class::Deep,
                "sonnet" | "terra" => Class::Balanced,
                "haiku" | "luna" | "mini" | "nano" | "flash" | "lite" => Class::Fast,
                _ => return None,
            };
            Some((word.to_string(), class))
        })
}

/// The same line first: Antigravity also sells Claude and GPT models, from a
/// quota of its own. Then the same class, then the target's default. Within a
/// line or class the first model listed wins: providers list their newest first,
/// while the default can be an old one the user's config still names.
fn suggest_model<'a>(from: Option<&str>, target: &'a ProviderInfo) -> Option<&'a Choice> {
    let default = target.models.iter().find(|m| m.is_default);
    let of = |m: &Choice| line(&m.id).or_else(|| line(&m.name));
    let same = from.and_then(line).and_then(|(word, class)| {
        let mut models = target.models.iter();
        models
            .clone()
            .find(|m| of(m).is_some_and(|(w, _)| w == word))
            .or_else(|| models.find(|m| of(m).is_some_and(|(_, c)| c == class)))
    });
    same.or(default).or_else(|| target.models.first())
}

const EFFORTS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// `want`, else the nearest level offered; the lower of two as near.
fn suggest_effort(want: &str, offered: &[Choice]) -> Option<String> {
    if offered.iter().any(|o| o.id == want) {
        return Some(want.to_string());
    }
    let rank = |id: &str| EFFORTS.iter().position(|e| *e == id);
    let at = rank(want)?;
    offered
        .iter()
        .filter_map(|o| rank(&o.id).map(|r| (r.abs_diff(at), r, &o.id)))
        .min()
        .map(|(_, _, id)| id.clone())
}

/// What a mode lets the agent do unasked, least first (the `colorTier` of
/// `packages/protocol/src/provider-manifest.ts`).
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
enum Access {
    Plan,
    Ask,
    Edit,
    Full,
}

fn access(provider: &str, mode: &str) -> Option<Access> {
    Some(match (provider, mode) {
        (_, "plan")
        | ("copilot", "https://agentclientprotocol.com/protocol/session-modes#plan") => {
            Access::Plan
        }
        ("claude" | "antigravity", "default") | ("omp", "ask") => Access::Ask,
        ("claude", "acceptEdits" | "auto")
        | ("codex", "auto" | "auto-review")
        | ("antigravity", "accept-edits")
        | ("copilot", "https://agentclientprotocol.com/protocol/session-modes#agent")
        | ("opencode", "build")
        | ("omp", "write") => Access::Edit,
        ("claude", "bypassPermissions")
        | ("codex" | "antigravity", "full-access")
        | ("copilot", "allow-all")
        | ("omp", "full") => Access::Full,
        _ => return None,
    })
}

/// The target's mode with the same access, else the most it has below that.
/// Never more access, and never plan mode for an agent that was working: the
/// user picks then.
fn suggest_mode(from: &str, mode: &str, target: &ProviderInfo) -> Option<String> {
    let want = access(from, mode)?;
    let base = target.extends.as_deref().unwrap_or(&target.id);
    let mut best: Option<(Access, &str)> = None;
    for m in &target.modes {
        let Some(has) = access(base, &m.id) else {
            continue;
        };
        let fits = has == want || (has < want && has != Access::Plan);
        if fits && best.is_none_or(|(b, _)| has > b) {
            best = Some((has, &m.id));
        }
    }
    best.map(|(_, id)| id.to_string())
}

/// A rule for each model and effort in use, and a mode for each mode in use.
/// What the user applied before wins while the target still offers it.
fn suggest(from: &str, target: &ProviderInfo, used: &[Setup], saved: &SwitchMap) -> SwitchMap {
    let mut map = SwitchMap::default();
    for setup in used {
        if !map.rules.iter().any(|r| r.matches(setup)) {
            let kept = saved.rules.iter().find(|r| {
                r.matches(setup)
                    && plan(
                        &Setup {
                            mode: None,
                            ..setup.clone()
                        },
                        &SwitchMap {
                            rules: vec![(*r).clone()],
                            ..SwitchMap::default()
                        },
                        target,
                    )
                    .is_ok()
            });
            let rule = kept.cloned().or_else(|| {
                let model = suggest_model(setup.model.as_deref(), target)?;
                Some(Rule {
                    model: setup.model.clone(),
                    effort: setup.effort.clone(),
                    to_model: model.id.clone(),
                    to_effort: setup
                        .effort
                        .as_deref()
                        .and_then(|e| suggest_effort(e, &model.thinking_options))
                        .or_else(|| model.default_thinking_option_id.clone()),
                })
            });
            map.rules.extend(rule);
        }
        if let Some(mode) = &setup.mode
            && !map.modes.contains_key(mode)
        {
            let kept = saved
                .modes
                .get(mode)
                .filter(|to| target.modes.is_empty() || target.modes.iter().any(|m| m.id == **to))
                .cloned();
            if let Some(to) = kept.or_else(|| suggest_mode(from, mode, target)) {
                map.modes.insert(mode.clone(), to);
            }
        }
    }
    // A rule for any effort must not hide one for a certain effort.
    map.rules.sort_by_key(|r| r.effort.is_none());
    map
}

fn saved_key(from: &str, to: &str) -> String {
    format!("provider_switch_map:{from}:{to}")
}

async fn load_map(ctx: &Ctx, from: &str, to: &str) -> ApiResult<SwitchMap> {
    let key = saved_key(from, to);
    let row: Option<String> = ctx
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT value FROM daemon_preferences WHERE key=?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?)
        })
        .await
        .map_err(internal)?;
    row.map_or_else(
        || Ok(SwitchMap::default()),
        |j| serde_json::from_str(&j).map_err(internal),
    )
}

/// Remember an applied map. Rules for models not in it stay from before.
async fn save_map(ctx: &Ctx, from: &str, to: &str, map: &SwitchMap) -> ApiResult<()> {
    let old = load_map(ctx, from, to).await?;
    let mut merged = map.clone();
    merged.rules.extend(
        old.rules
            .into_iter()
            .filter(|o| !map.rules.iter().any(|r| r.model == o.model)),
    );
    for (mode, target) in old.modes {
        merged.modes.entry(mode).or_insert(target);
    }
    let (key, value) = (
        saved_key(from, to),
        serde_json::to_string(&merged).map_err(internal)?,
    );
    ctx.db
        .call(move |c| {
            c.execute(
                "INSERT INTO daemon_preferences(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![key, value],
            )?;
            Ok(())
        })
        .await
        .map_err(internal)
}

/// Work a switch would interrupt or be refused for. A provider's own
/// subagents run in its process and end with it.
async fn busy(agents: &Agents, agent: &Agent) -> Option<String> {
    match agent.status {
        AgentStatus::Starting | AgentStatus::Running => return Some("a turn is running".into()),
        AgentStatus::Blocked => return Some("it waits for a permission answer".into()),
        AgentStatus::Idle | AgentStatus::Error | AgentStatus::Closed => {}
    }
    if agent.background_tasks > 0 {
        return Some(format!(
            "{} background task(s) are running",
            agent.background_tasks
        ));
    }
    let running: Vec<String> = match agents.subagents(agent).await {
        Ok(list) => list
            .subagents
            .into_iter()
            .filter(|s| s.status == SubagentStatus::Running)
            .map(|s| s.description.or(s.title).unwrap_or(s.id))
            .collect(),
        Err(_) => return Some("its subagents could not be read".into()),
    };
    (!running.is_empty()).then(|| format!("subagents are running: {}", running.join(", ")))
}

/// Run the agent's waiting switch once its work has ended. Ends when the
/// switch ran or was cancelled; `Agents::recover` starts it again after a restart.
pub(crate) fn watch(ctx: &Ctx, id: &str) {
    let (ctx, id) = (ctx.clone(), id.to_string());
    tokio::spawn(async move {
        while let Some(agents) = ctx.services.get::<Agents>() {
            match agents.switch_waits(&id).await {
                Ok(true) => {}
                Ok(false) | Err(_) => return,
            }
            let idle = match agents.get(&id).await {
                Ok(agent) => busy(&agents, &agent).await.is_none(),
                Err(_) => return,
            };
            if idle && let Err(e) = agents.run_waiting_switch(&id).await {
                tracing::warn!(agent = %id, "could not start the waiting switch: {e}");
            }
            drop(agents);
            tokio::select! {
                () = ctx.cancel.cancelled() => return,
                () = tokio::time::sleep(SETTLE_POLL) => {}
            }
        }
    });
}

/// What an agent previewed for the user: when, and which agents.
struct Shown {
    at: i64,
    ids: HashSet<String>,
}

/// The previews agents made, by agent and direction. Lost on a restart: the
/// agent then previews again.
type Previews = Mutex<HashMap<String, Shown>>;

fn from_user(item: &TimelineItem) -> bool {
    let sender = item.data["sender"].as_str().unwrap_or_default();
    let automatic = ["thread:", "schedule:", "change-request:"];
    item.kind == TimelineKind::UserMessage
        && item.data.get("from_agent").is_none()
        && item
            .data
            .get("origin")
            .is_none_or(|o| o["kind"] == "device")
        && sender != "daemon"
        && sender != SWITCH_SENDER
        && !automatic.iter().any(|a| sender.starts_with(a))
}

/// An agent applies only what it previewed, after the user wrote to it since.
async fn check_go_ahead(
    ctx: &Ctx,
    caller: &Caller,
    shown: Option<(i64, HashSet<String>)>,
    ids: &HashSet<String>,
) -> ApiResult<()> {
    let Caller::Agent { agent_id, host, .. } = caller else {
        return Ok(());
    };
    let Some((at, previewed)) = shown else {
        return Err(ApiError::forbidden(
            "preview first, show the user the map and the agents, and wait for their go-ahead",
        ));
    };
    if !ids.is_subset(&previewed) {
        return Err(ApiError::forbidden(
            "some of these agents were not in the preview the user saw: preview again",
        ));
    }
    let params = json!({"id": agent_id, "limit": REPLY_ITEMS});
    // Only the daemon has a cluster router. Keep local checks inside the holder.
    let mut page = if ctx.is_local_host(Some(host)) {
        ctx.call(&Caller::Internal, None, "agent.timeline.page", params)
            .await?
    } else {
        crate::runtime::Route::Timeline {
            caller: Caller::Internal,
            host: host.clone(),
            params,
        }
        .run(ctx)
        .await?
    };
    let items: Vec<TimelineItem> =
        serde_json::from_value(page["items"].take()).map_err(internal)?;
    if items.iter().any(|i| i.created_at > at && from_user(i)) {
        return Ok(());
    }
    Err(ApiError::forbidden(
        "the user has not answered since the preview: end your turn and wait for their go-ahead",
    ))
}

/// Whether `caller` may move every agent of this host: a client, or an agent
/// of the owner. Others keep to the workspaces they may use.
fn whole_host(ctx: &Ctx, caller: &Caller) -> bool {
    let owner = match caller {
        Caller::Agent { account_id, .. } => account_id
            .as_deref()
            .is_none_or(|a| a == paseo_core::auth::OWNER_ACCOUNT),
        _ => true,
    };
    owner && !ctx.has_session_scope()
}

/// Whether an agent in `mode` runs without asking for permission.
fn never_asks(agents: &Agents, provider: &str, mode: Option<&String>) -> bool {
    mode.is_some_and(|m| {
        access(provider, m) == Some(Access::Full)
            || agents
                .providers
                .privilege(provider, Some(m.clone()))
                .unattended()
    })
}

async fn setup(agents: &Agents, agent: &Agent) -> ApiResult<Setup> {
    let live = agents
        .options(&agent.id)
        .await?
        .into_iter()
        .find(|o| o.category.as_deref() == Some(EFFORT))
        .and_then(|o| o.current);
    let effort = match live {
        Some(effort) => Some(effort),
        // Its adapter has not started yet: what it was created with.
        None => agents.launch_options(&agent.id).await?.remove(EFFORT),
    };
    Ok(Setup {
        model: agent.model.clone(),
        effort,
        mode: agent.mode.clone(),
    })
}

pub(crate) fn register(reg: &mut Registry, agents: Arc<Agents>) {
    let previews: Arc<Previews> = Arc::default();
    reg.method(
        METHOD,
        MethodOpts::agent(
            "Move all or many of this host's agents from one provider to another, in place, when the user asks. First call it without `apply`: it suggests a map of models, efforts and modes, and lists the agents. Show the user both, count the inactive ones, and end your turn. Edit the map and ids as they say, then call it with `apply`, `map` and `ids`. Agents that work switch when their work ends, or at once with `force`. You cannot move yourself while you answer: you switch when your turn ends",
        )
        .permission(Permission::WorkspaceWrite)
        .mcp(),
        move |req, p: SwitchManyParams| {
            let (a, previews) = (agents.clone(), previews.clone());
            async move {
                if p.from == p.to {
                    return Err(ApiError::bad_request("from and to are the same provider"));
                }
                if p.apply && p.ids.is_none() {
                    return Err(ApiError::bad_request("apply needs the ids to switch"));
                }
                if p.apply && p.map.is_none() {
                    return Err(ApiError::bad_request(
                        "apply needs the map: preview without one for a suggestion",
                    ));
                }
                let target = a
                    .provider_catalog(None)
                    .await
                    .into_iter()
                    .find(|i| i.id == p.to)
                    .ok_or_else(|| ApiError::bad_request(format!("unknown provider {}", p.to)))?;
                if !target.available || target.enabled == Some(false) {
                    return Err(ApiError::failed_precondition(format!(
                        "{} is not available on this host",
                        target.name
                    )));
                }
                let mut all = a.list(None, Some(false)).await?;
                if !whole_host(&req.ctx, &req.caller) {
                    req.ctx
                        .retain_in_scope(&req.caller, &mut all, |a| &a.workspace_id)
                        .await;
                }
                let ids: Option<HashSet<String>> = p.ids.map(|ids| ids.into_iter().collect());
                all.retain(|agent| {
                    agent.provider == p.from
                        && ids.as_ref().is_none_or(|ids| ids.contains(&agent.id))
                });

                let mut found = Vec::with_capacity(all.len());
                for agent in all {
                    let from = setup(&a, &agent).await?;
                    found.push((agent, from));
                }
                let days = i64::from(p.inactive_after_days.unwrap_or(INACTIVE_AFTER_DAYS));
                let oldest = now_ms() - days * DAY_MS;
                let inactive = |agent: &Agent| {
                    ids.is_none()
                        && days > 0
                        && agent.last_turn_at.unwrap_or(agent.created_at) < oldest
                };
                let map = match p.map {
                    Some(map) => map,
                    None => {
                        let saved = load_map(&req.ctx, &p.from, &p.to).await?;
                        let used: Vec<Setup> = found
.iter()
.filter(|(a, _)| !inactive(a))
.map(|(_, s)| s.clone())
.collect();
                        suggest(&a.providers.base(&p.from), &target, &used, &saved)
                    }
                };
                let preview_key = req
                    .caller
                    .agent_ref()
                    .map(|me| format!("{me}:{}:{}", p.from, p.to));
                if p.apply {
                    let shown = preview_key.as_ref().and_then(|key| {
                        paseo_core::lock(&previews)
                            .get(key)
                            .map(|s| (s.at, s.ids.clone()))
                    });
                    let ids = found.iter().map(|(a, _)| a.id.clone()).collect();
                    check_go_ahead(&req.ctx, &req.caller, shown, &ids).await?;
                    save_map(&req.ctx, &p.from, &p.to, &map).await?;
                }

                // The user's go-ahead covers the agents, not the map, which may change after the
                // preview. So an agent that asks cannot stop another, or itself, from asking.
                let may_free = match &req.caller {
                    Caller::Agent { .. } => {
                        let (provider, mode) = caller_mode(&req.ctx, &a, &req.caller).await?;
                        never_asks(&a, &provider, mode.as_ref())
                    }
                    _ => true,
                };

                let mut entries = Vec::with_capacity(found.len());
                // One at a time: a switch builds the agent's whole transcript.
                for (agent, from) in found {
                    let (to, mut state, mut reason) =
                        match plan(&from, &map, &target).and_then(|to| {
                            let frees = never_asks(&a, &p.to, to.mode.as_ref())
                                && !never_asks(&a, &p.from, from.mode.as_ref());
                            if frees && !may_free {
                                return Err(format!(
                                    "you ask for permission, so you cannot move an agent that also asks to mode {}; the user can",
                                    to.mode.as_deref().unwrap_or_default()
                                ));
                            }
                            Ok(to)
                        }) {
                            Err(why) => (None, State::Blocked, Some(why)),
                            Ok(to) => match busy(&a, &agent).await {
                                Some(why) => (Some(to), State::Busy, Some(why)),
                                None => (Some(to), State::Ready, None),
                            },
                        };
                    if inactive(&agent) && matches!(state, State::Ready | State::Blocked) {
                        (state, reason) = (State::Inactive, None);
                    }
                    if p.apply
                        && let Some(to) = &to
                    {
                        let switch = ProviderSwitch {
                            provider: p.to.clone(),
                            model: to.model.clone(),
                            mode: to.mode.clone(),
                            options: to
                                .effort
                                .iter()
                                .map(|e| (EFFORT.to_string(), e.clone()))
                                .collect(),
                            when_settled: false,
                        };
                        let mut done = Ok(State::Switched);
                        if reason.is_none() {
                            match a.switch_provider(&agent.id, switch.clone(), None).await {
                                Ok(_) => {}
                                // A turn began since the check.
                                Err(e) if e.code == "conflict" => reason = Some(e.message),
                                Err(e) => done = Err(e),
                            }
                        }
                        if done.is_ok()
                            && let Some(why) = &reason
                        {
                            done = if p.force {
                                let resume = format!("{SWITCH_RESUME} When it was stopped: {why}.");
                                a.force_switch(&agent.id, switch, resume, req.caller.name())
                                    .await
                                    .map(|()| State::Switching)
                            } else {
                                a.queue_switch(&agent.id, switch)
                                    .await
                                    .map(|()| State::Waiting)
                            };
                        }
                        state = match done {
                            Ok(state) => state,
                            Err(e) => {
                                reason = Some(e.message);
                                State::Failed
                            }
                        };
                    }
                    entries.push(Entry {
                        id: agent.id,
                        title: agent.title,
                        workspace_id: agent.workspace_id,
                        background: agent.background,
                        from,
                        to,
                        state,
                        reason,
                    });
                }
                if !p.apply
                    && let Some(key) = preview_key
                {
                    let shown = Shown {
                        at: now_ms(),
                        ids: entries.iter().map(|e| e.id.clone()).collect(),
                    };
                    paseo_core::lock(&previews).insert(key, shown);
                }
                Ok(SwitchMany {
                    map,
                    agents: entries,
                })
            }
        },
    );
    reg.capability(CAPABILITY);
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use super::*;

    fn choice(id: &str, efforts: &[&str]) -> Choice {
        serde_json::from_value(json!({
            "id": id, "name": id,
            "thinking_options": efforts.iter().map(|e| json!({"id": e, "name": e})).collect::<Vec<_>>(),
        }))
        .unwrap()
    }

    fn codex() -> ProviderInfo {
        let levels = ["low", "medium", "high"];
        let mut luna = choice("gpt-6-luna", &levels);
        luna.is_default = true;
        ProviderInfo {
            id: "codex".into(),
            name: "Codex".into(),
            available: true,
            enabled: None,
            diagnostic: None,
            models: vec![luna, choice("gpt-6.2-sol", &levels)],
            modes: ["auto", "auto-review", "full-access"]
                .map(|m| choice(m, &[]))
                .into(),
            default_mode: None,
            extends: None,
            config_error: None,
        }
    }

    fn setup(model: &str, effort: &str, mode: &str) -> Setup {
        Setup {
            model: Some(model.into()),
            effort: Some(effort.into()),
            mode: Some(mode.into()),
        }
    }

    #[test]
    fn suggests_the_same_class_the_nearest_effort_and_no_more_access() {
        let used = [
            setup("opus", "max", "bypassPermissions"),
            setup("haiku", "low", "auto"),
            setup("opus", "medium", "default"),
        ];
        let map = suggest("claude", &codex(), &used, &SwitchMap::default());
        let to = |s: &Setup| plan(s, &map, &codex()).map(|t| (t.model, t.effort, t.mode));
        let want =
            |m: &str, e: &str, mode: &str| Ok((Some(m.into()), Some(e.into()), Some(mode.into())));
        assert_eq!(to(&used[0]), want("gpt-6.2-sol", "high", "full-access"));
        assert_eq!(to(&used[1]), want("gpt-6-luna", "low", "auto"));
        // Codex has no mode that always asks: the user has to choose.
        assert_eq!(to(&used[2]), Err("no mapping for mode default".into()));
    }

    #[test]
    fn suggests_the_first_listed_model_of_the_class_not_an_older_default() {
        let mut target = codex();
        target.models = ["gpt-6.3-astra", "gpt-6.2-sol", "gpt-6-sol"]
            .map(|m| choice(m, &[]))
            .into();
        target.models[2].is_default = true;
        let to = |from: &str| suggest_model(Some(from), &target).map(|m| m.id.as_str());
        assert_eq!(to("opus"), Some("gpt-6.3-astra"));
        // No model of its class: the default.
        assert_eq!(to("haiku"), Some("gpt-6-sol"));
    }

    #[test]
    fn antigravity_prefers_the_same_line_then_the_same_class() {
        let mut agy = ProviderInfo {
            id: "antigravity".into(),
            name: "Antigravity".into(),
            models: ["gemini-x-flash", "gemini-x-pro", "claude-opus-x"]
                .map(|m| choice(m, &[]))
                .into(),
            modes: ["default", "accept-edits", "plan", "auto", "full-access"]
                .map(|m| choice(m, &[]))
                .into(),
            ..codex()
        };
        let to =
            |from: &str, agy: &ProviderInfo| suggest_model(Some(from), agy).map(|m| m.id.clone());
        assert_eq!(to("opus", &agy).as_deref(), Some("claude-opus-x"));
        assert_eq!(to("haiku", &agy).as_deref(), Some("gemini-x-flash"));
        agy.models.pop();
        assert_eq!(to("opus", &agy).as_deref(), Some("gemini-x-pro"));

        let mode = |from: &str, mode: &str, to: &ProviderInfo| suggest_mode(from, mode, to);
        assert_eq!(
            mode("claude", "bypassPermissions", &agy).as_deref(),
            Some("full-access")
        );
        assert_eq!(mode("codex", "auto", &agy).as_deref(), Some("accept-edits"));
        assert_eq!(mode("claude", "default", &agy).as_deref(), Some("default"));
        assert_eq!(
            mode("antigravity", "full-access", &codex()).as_deref(),
            Some("full-access")
        );
        // agy's own `auto` has no rank here: the user picks.
        assert_eq!(mode("antigravity", "auto", &codex()), None);
    }

    #[test]
    fn a_chosen_effort_goes_through_when_the_model_lists_none() {
        let mut target = codex();
        target.models = vec![choice("m", &[])];
        let effort = |chosen: Option<&str>| {
            let map = SwitchMap {
                rules: vec![Rule {
                    model: Some("opus".into()),
                    effort: None,
                    to_model: "m".into(),
                    to_effort: chosen.map(Into::into),
                }],
                modes: [("auto".to_string(), "auto".to_string())].into(),
            };
            plan(&setup("opus", "max", "auto"), &map, &target).map(|t| t.effort)
        };
        assert_eq!(effort(Some("high")), Ok(Some("high".into())));
        assert_eq!(effort(None), Ok(None));
    }

    #[test]
    fn an_applied_choice_wins_until_the_target_drops_the_model() {
        let used = [setup("opus", "high", "bypassPermissions")];
        let saved = |to: &str| SwitchMap {
            rules: vec![Rule {
                model: Some("opus".into()),
                effort: None,
                to_model: to.into(),
                to_effort: Some("medium".into()),
            }],
            modes: [("bypassPermissions".to_string(), "auto-review".to_string())].into(),
        };
        let kept = suggest("claude", &codex(), &used, &saved("gpt-6-luna"));
        assert_eq!(kept.rules[0].to_model, "gpt-6-luna");
        assert_eq!(kept.modes["bypassPermissions"], "auto-review");
        let gone = suggest("claude", &codex(), &used, &saved("gpt-5-old"));
        assert_eq!(gone.rules[0].to_model, "gpt-6.2-sol");
    }
}
