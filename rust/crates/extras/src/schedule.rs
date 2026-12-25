//! Host-local recurring prompts. The database claims a slot before dispatch so
//! a restarted daemon cannot send the same slot twice.
use std::collections::BTreeMap;
use std::time::Duration;

mod cron;

use paseo_core::agent_api::{AgentApi, AgentView, NewAgent};
use paseo_core::db::Migrations;
use paseo_core::ids::{new_id, now_ms};
use paseo_core::origin::MessageOrigin;
use paseo_core::permissions::AGENT_PERMISSIONS;
use paseo_core::protocol::types::Workspace;
use paseo_core::{
    ApiError, ApiResult, Caller, Ctx, Empty, MethodOpts, Permission, PermissionSet, Registry,
    internal,
};
use rusqlite::{OptionalExtension, params};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::json;

pub static MIGRATIONS: Migrations = Migrations {
    owner: "extras",
    steps: &[
        |c| {
            c.execute_batch(
            "CREATE TABLE schedules (
                id TEXT PRIMARY KEY, name TEXT NOT NULL, target TEXT NOT NULL,
                heartbeat INTEGER NOT NULL,
                definition TEXT NOT NULL, next_at INTEGER, paused INTEGER NOT NULL DEFAULT 0,
                runs INTEGER NOT NULL DEFAULT 0, UNIQUE(name, target, heartbeat));
             CREATE INDEX schedules_due ON schedules(next_at) WHERE paused=0;
             CREATE TABLE schedule_runs (
                id TEXT PRIMARY KEY, schedule_id TEXT NOT NULL REFERENCES schedules(id) ON DELETE CASCADE,
                started_at INTEGER NOT NULL, status TEXT NOT NULL, detail TEXT);
             CREATE INDEX schedule_runs_history ON schedule_runs(schedule_id, started_at);",
        )?;
            Ok(())
        },
        |c| {
            // Its own table, so a rolled-back daemon still writes `schedule_runs` rows.
            c.execute_batch(
                "CREATE TABLE schedule_run_places (
                run_id TEXT PRIMARY KEY REFERENCES schedule_runs(id) ON DELETE CASCADE,
                workspace_id TEXT, agent_id TEXT);",
            )?;
            Ok(())
        },
        add_account,
    ],
};

/// `schedules.account_id`: the account that created the schedule, which its
/// runs act for (docs/rs-accounts.md, "Routed authority"). Null on schedules
/// from before it, which act for the owner (`COMPAT(schedule-account)`).
fn add_account(c: &rusqlite::Connection) -> anyhow::Result<()> {
    let has: bool = c
        .prepare("SELECT 1 FROM pragma_table_info('schedules') WHERE name = 'account_id'")?
        .exists([])?;
    if !has {
        c.execute_batch("ALTER TABLE schedules ADD COLUMN account_id TEXT;")?;
    }
    Ok(())
}

/// Where a workspace-target run's agent works, TS's `isolation`.
#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Isolation {
    /// In the target workspace, shared by every run (TS `local`).
    #[default]
    Local,
    /// In a new jj workspace per run, made by `workspace.create` from the
    /// target workspace's project on `trunk()` (TS `worktree`, accepted as an alias).
    #[serde(alias = "worktree")]
    Jj,
}

#[derive(Clone, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Target {
    Agent {
        agent_id: String,
    },
    Workspace {
        workspace_id: String,
        /// Required from clients. An agent may leave it out to use its own
        /// provider, like TS's agent-scoped `create_schedule`.
        #[serde(default)]
        provider: String,
        #[serde(default)]
        isolation: Isolation,
        /// Archive each run's agent, and a `jj` run's workspace, when the run
        /// ends. Absent means true; a repeated `schedule.create` that leaves it
        /// out keeps the stored value, as on TS.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        archive_on_finish: Option<bool>,
        /// Whether a run's workspace and agent are background. Absent means true: unattended
        /// work stays out of the sidebar and notifications.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        background: Option<bool>,
        /// The mode each run's agent starts in. Absent, the provider's unattended mode, since
        /// nobody answers a run's permission prompts; the provider's default if it has none. An
        /// agent that creates a schedule for its own provider without one stores its own mode.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
    },
}

/// The `target` column, which with the name keys `schedule.create`'s replace.
/// `archive_on_finish` is left out, as TS leaves it out of its key, and a
/// `local` target keys as it did before isolation existed.
fn target_key(t: &Target) -> serde_json::Result<String> {
    #[derive(Serialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum Key<'a> {
        Agent {
            agent_id: &'a str,
        },
        Workspace {
            workspace_id: &'a str,
            provider: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            isolation: Option<Isolation>,
        },
    }
    let key = match t {
        Target::Agent { agent_id } => Key::Agent { agent_id },
        Target::Workspace {
            workspace_id,
            provider,
            isolation,
            ..
        } => Key::Workspace {
            workspace_id,
            provider,
            isolation: (*isolation != Isolation::Local).then_some(*isolation),
        },
    };
    serde_json::to_string(&key)
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Cadence {
    Every {
        every_ms: i64,
    },
    Cron {
        expression: String,
        timezone: Option<String>,
    },
}

impl Cadence {
    fn next(&self, now: i64) -> Result<i64, String> {
        match self {
            Self::Every { every_ms } if (1_000..=366 * 86_400_000).contains(every_ms) => {
                Ok(now + every_ms)
            }
            Self::Every { .. } => Err("every_ms must be between one second and 366 days".into()),
            Self::Cron {
                expression,
                timezone,
            } => cron::next(expression, timezone.as_deref(), now),
        }
    }

    /// The first slot after `slot` that is later than `now`, stepping on from
    /// `slot` so the cadence keeps its phase (TS `advanceNextRunAtPast`).
    fn next_past(&self, slot: i64, now: i64) -> Result<i64, String> {
        let next = self.next(slot)?;
        match self {
            Self::Every { every_ms } if next <= now => {
                Ok(next + ((now - next) / every_ms + 1) * every_ms)
            }
            Self::Every { .. } => Ok(next),
            Self::Cron { .. } => {
                let mut next = next;
                while next <= now {
                    next = self.next(next)?;
                }
                Ok(next)
            }
        }
    }
}

#[derive(Deserialize, Serialize, JsonSchema)]
struct Definition {
    name: String,
    prompt: String,
    cadence: Cadence,
    target: Target,
    #[serde(default)]
    max_runs: Option<u32>,
    #[serde(default)]
    expires_at: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
struct Heartbeat {
    name: String,
    prompt: String,
    every_ms: i64,
}

#[derive(Deserialize, JsonSchema)]
struct Id {
    id: String,
}

/// Absent stays `None`; `null` clears the limit; a value sets it.
fn nullable<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Deserialize, JsonSchema)]
struct Update {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    cadence: Option<Cadence>,
    #[serde(default, deserialize_with = "nullable")]
    max_runs: Option<Option<u32>>,
    #[serde(default, deserialize_with = "nullable")]
    expires_at: Option<Option<i64>>,
    /// Workspace targets only.
    #[serde(default)]
    isolation: Option<Isolation>,
    /// Workspace targets only; applies to later runs.
    #[serde(default)]
    archive_on_finish: Option<bool>,
    /// Workspace targets only; applies to later runs. `null` clears it.
    #[serde(default, deserialize_with = "nullable")]
    mode: Option<Option<String>>,
}

#[derive(Deserialize, JsonSchema)]
struct Pause {
    id: String,
    paused: bool,
}

#[derive(Serialize, JsonSchema)]
struct Schedule {
    id: String,
    definition: Definition,
    heartbeat: bool,
    next_at: Option<i64>,
    paused: bool,
    runs: u32,
}

#[derive(Serialize, JsonSchema)]
struct Inspected {
    schedule: Schedule,
    /// Recent runs, newest first, as `schedule.logs` returns them.
    runs: Vec<Run>,
}

/// `schedule.list`, wrapped like TS's `list_schedules` so MCP returns structured content.
#[derive(Serialize, JsonSchema)]
struct Schedules {
    schedules: Vec<Schedule>,
}

/// `schedule.logs`, wrapped like TS's `schedule_logs`.
#[derive(Serialize, JsonSchema)]
struct Runs {
    runs: Vec<Run>,
}

#[derive(Serialize, JsonSchema)]
struct Run {
    id: String,
    started_at: i64,
    /// `running`, `succeeded` (the timeline shows the run's turn ended; a
    /// workspace-target run whose turn was cancelled is `failed`),
    /// `sent` (handed off, outcome unknown: the prompt is still queued, or
    /// `agent.wait` gave up while the turn ran), `failed` or `interrupted`
    /// (a daemon restart cut the run short: it was still running at startup,
    /// or its turn ended `interrupted`; the detail starts "Daemon restarted
    /// before the scheduled run completed"). Older builds recorded every
    /// agent-target delivery as `sent`.
    status: String,
    /// A failed run's error. A workspace-target run also notes an agent or
    /// workspace it kept although `archive_on_finish` asked to archive it; a
    /// succeeded agent-target run gives the queued prompt.
    detail: Option<String>,
    /// The workspace a workspace-target run's agent works in: the target
    /// workspace, or the run's own jj workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_id: Option<String>,
}

const HEARTBEATS: &str = "heartbeats";

#[derive(Serialize, JsonSchema)]
struct HeartbeatCount {
    id: String,
    count: u32,
}

fn heartbeat_counts(db: &rusqlite::Connection) -> anyhow::Result<BTreeMap<String, u32>> {
    let mut stmt = db.prepare(
        "SELECT json_extract(target, '$.agent_id'), COUNT(*) FROM schedules
         WHERE paused=0 AND next_at IS NOT NULL AND json_extract(target, '$.kind')='agent'
         GROUP BY 1",
    )?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

// Publish in the schedule transaction so a reconnect can resume across a pause,
// a final slot or restart recovery without observing an out-of-order count.
fn publish_heartbeats(
    tx: &mut paseo_core::changes::ChangeTx<'_>,
    mut before: BTreeMap<String, u32>,
) -> anyhow::Result<()> {
    for (id, count) in heartbeat_counts(tx)? {
        if before.remove(&id) != Some(count) {
            tx.upsert(HEARTBEATS, &HeartbeatCount { id, count })?;
        }
    }
    for id in before.keys() {
        tx.remove(HEARTBEATS, id)?;
    }
    Ok(())
}

pub fn register(reg: &mut Registry) {
    reg.capability("heartbeat_counts");
    // `mode` on a workspace target; without it a run is unattended.
    reg.capability("schedule_mode");
    reg.topic::<Empty, _, _>(
        HEARTBEATS,
        MethodOpts::client("Active heartbeat counts by agent")
            .permission(Permission::WorkspaceRead),
        |req| async move {
            let db = req.ctx.db.clone();
            let snap = Box::pin(async move {
                let counts = db.call(|c| heartbeat_counts(c)).await.map_err(internal)?;
                let items = counts
                    .into_iter()
                    .map(|(id, count)| HeartbeatCount { id, count })
                    .collect::<Vec<_>>();
                serde_json::to_value(items).map_err(internal)
            });
            req.ctx
                .changes
                .subscribe(HEARTBEATS, Some(""), req.from, snap)
                .await
        },
    );
    reg.topic_events::<Vec<HeartbeatCount>, paseo_core::protocol::CollectionChange<HeartbeatCount>>(HEARTBEATS);
    reg.method(
        "schedule.create",
        MethodOpts::agent("Create or replace a recurring prompt").permission(Permission::AutomationManage).mcp(),
        |req, mut d: Definition| async move {
            if let Caller::Agent { agent_id, host, .. } = &req.caller {
                match &mut d.target {
                    Target::Workspace {
                        workspace_id,
                        provider,
                        mode,
                        ..
                    } => {
                        req.ctx.check_workspace(&req.caller, workspace_id).await?;
                        // As TS `buildCallerAgentScheduleConfig`. TS sets no limit on the mode:
                        // it leaves that to the agent's harness.
                        *mode = named(mode.take());
                        if provider.trim().is_empty() || mode.is_none() {
                            let me = calling_agent(&req.ctx, agent_id, host).await?;
                            if provider.trim().is_empty() {
                                provider.clone_from(&me.provider);
                            }
                            if mode.is_none() && *provider == me.provider {
                                *mode = named(me.mode);
                            }
                        }
                    }
                    Target::Agent { .. } => {
                        return Err(ApiError::forbidden(
                            "agents create schedules that start a new agent in a workspace; use heartbeat.create to prompt yourself",
                        ));
                    }
                }
            }
            create(&req.ctx, &req.caller, d, false).await
        },
    );
    reg.method(
        "schedule.list",
        MethodOpts::agent("List recurring prompts and heartbeats; an agent sees only schedules that start a new agent in a workspace").permission(Permission::AutomationManage).mcp(),
        |req, _: Empty| async move {
            let mut schedules = list(&req.ctx).await?;
            if let Caller::Agent { .. } = req.caller {
                schedules.retain(|s| agent_visible(s).is_some());
            }
            Ok(Schedules { schedules })
        },
    );
    reg.method(
        "schedule.inspect",
        MethodOpts::agent("Read one schedule and its recent runs")
            .permission(Permission::AutomationManage)
            .mcp(),
        |req, p: Id| async move {
            let schedule = get(&req.ctx, p.id.clone()).await?;
            if let Caller::Agent { .. } = req.caller {
                agent_visible(&schedule).ok_or_else(not_found)?;
            }
            let runs = logs(&req.ctx, p.id).await?;
            Ok(Inspected { schedule, runs })
        },
    );
    reg.method(
        "schedule.logs",
        MethodOpts::agent("Read recent runs for a schedule")
            .permission(Permission::AutomationManage)
            .mcp(),
        |req, p: Id| async move {
            if let Caller::Agent { .. } = req.caller {
                let schedule = get(&req.ctx, p.id.clone()).await?;
                agent_visible(&schedule).ok_or_else(not_found)?;
            }
            Ok(Runs {
                runs: logs(&req.ctx, p.id).await?,
            })
        },
    );
    reg.method(
        "schedule.pause",
        MethodOpts::agent("Pause or resume a recurring prompt")
            .permission(Permission::AutomationManage)
            .mcp(),
        |req, p: Pause| async move {
            agent_may_change(&req.ctx, &req.caller, &p.id).await?;
            pause(&req.ctx, p.id, p.paused).await
        },
    );
    reg.method(
        "schedule.update",
        MethodOpts::agent("Change a recurring prompt's name, prompt, cadence or limits")
            .permission(Permission::AutomationManage)
            .mcp(),
        |req, p: Update| async move {
            agent_may_change(&req.ctx, &req.caller, &p.id).await?;
            may_act_for(&req.ctx, &req.caller, &p.id).await?;
            update(&req.ctx, p).await
        },
    );
    reg.method(
        "schedule.run_once",
        MethodOpts::agent("Run a recurring prompt now, outside its cadence")
            .permission(Permission::AutomationManage)
            .mcp(),
        |req, p: Id| async move {
            agent_may_change(&req.ctx, &req.caller, &p.id).await?;
            may_act_for(&req.ctx, &req.caller, &p.id).await?;
            run_once(&req.ctx, p.id).await
        },
    );
    reg.method(
        "schedule.delete",
        MethodOpts::agent("Remove a recurring prompt")
            .permission(Permission::AutomationManage)
            .mcp(),
        |req, p: Id| async move {
            agent_may_change(&req.ctx, &req.caller, &p.id).await?;
            delete(&req.ctx, p.id, None).await
        },
    );
    reg.method(
        "heartbeat.create",
        MethodOpts::agent("Send a periodic check-in prompt to the calling agent")
            .permission(Permission::AutomationManage)
            .mcp(),
        |req, p: Heartbeat| async move {
            let agent_id = own_agent(&req.ctx, &req.caller)?;
            create(
                &req.ctx,
                &req.caller,
                Definition {
                    name: p.name,
                    prompt: p.prompt,
                    cadence: Cadence::Every {
                        every_ms: p.every_ms,
                    },
                    target: Target::Agent { agent_id },
                    max_runs: None,
                    expires_at: None,
                },
                true,
            )
            .await
        },
    );
    reg.method(
        "heartbeat.delete",
        MethodOpts::agent("Stop a heartbeat belonging to the calling agent")
            .permission(Permission::AutomationManage)
            .mcp(),
        |req, p: Id| async move {
            let agent_id = own_agent(&req.ctx, &req.caller)?;
            delete(&req.ctx, p.id, Some(agent_id)).await
        },
    );
}

fn own_agent(ctx: &Ctx, caller: &Caller) -> ApiResult<String> {
    match caller {
        Caller::Agent { agent_id, host, .. } if host == &ctx.host_id => Ok(agent_id.clone()),
        _ => Err(ApiError::forbidden("a local agent must own the heartbeat")),
    }
}

/// The workspace of a schedule an agent may see, as on TS, where agent tools
/// reach only `new-agent` schedules: heartbeats and schedules that prompt an
/// existing agent stay hidden.
fn agent_visible(s: &Schedule) -> Option<&str> {
    match &s.definition.target {
        Target::Workspace { workspace_id, .. } if !s.heartbeat => Some(workspace_id),
        _ => None,
    }
}

fn not_found() -> ApiError {
    ApiError::not_found("schedule not found")
}

/// An agent may change a schedule it can see whose workspace is in its scope
/// ([`Ctx::check_workspace`]); reading is open to any agent, like `agent.get`.
async fn agent_may_change(ctx: &Ctx, caller: &Caller, id: &str) -> ApiResult<()> {
    if !matches!(caller, Caller::Agent { .. }) {
        return Ok(());
    }
    let schedule = get(ctx, id.to_owned()).await?;
    let workspace_id = agent_visible(&schedule).ok_or_else(not_found)?;
    ctx.check_workspace(caller, workspace_id).await
}

/// The calling agent, on whichever host it lives.
async fn calling_agent(ctx: &Ctx, agent_id: &str, host: &str) -> ApiResult<AgentView> {
    let agent = if ctx.is_local_host(Some(host)) {
        agent_id.to_owned()
    } else {
        format!("{host}/{agent_id}")
    };
    ctx.agent_get(&Caller::Internal, &agent).await
}

/// The account a schedule's runs act for: the one that created it.
fn acting_account(stored: Option<String>) -> String {
    // COMPAT(schedule-account): added in the schedule creator change, remove
    // after 2027-06-01. Schedules stored before it record no creator; every
    // account was `owner` then.
    stored.unwrap_or_else(|| paseo_core::auth::OWNER_ACCOUNT.into())
}

/// What a run of a schedule acting for `account` may do: the account's
/// grants on this host within the agent preset, as the agent the run starts
/// holds them. A revoked account holds nothing.
async fn run_grants(ctx: &Ctx, account: &str) -> ApiResult<PermissionSet> {
    let held = ctx
        .auth
        .account_permissions(account)
        .await
        .map_err(internal)?;
    Ok(held
        .unwrap_or(PermissionSet::EMPTY)
        .intersection(AGENT_PERMISSIONS))
}

/// A schedule keeps the account that created it, so a change or a manual
/// run by another account would act with the creator's grants. Refuse a
/// caller that does not hold what the schedule's runs hold. TS schedules
/// record no creator, so it has no such rule.
async fn may_act_as(ctx: &Ctx, caller: &Caller, account: &str) -> ApiResult<()> {
    let needed = run_grants(ctx, account).await?;
    if ctx.authority(caller).await?.contains_all(needed) {
        return Ok(());
    }
    Err(ApiError::forbidden(format!(
        "{} may not change or run a schedule that acts for account {account}, which holds more than it",
        caller.name()
    )))
}

/// [`may_act_as`] for the stored schedule `id`; a missing one is left to the
/// handler's `not_found`.
async fn may_act_for(ctx: &Ctx, caller: &Caller, id: &str) -> ApiResult<()> {
    let id = id.to_owned();
    let row: Option<Option<String>> = ctx
        .db
        .call(move |c| {
            Ok(
                c.query_row("SELECT account_id FROM schedules WHERE id=?1", [id], |r| {
                    r.get(0)
                })
                .optional()?,
            )
        })
        .await
        .map_err(internal)?;
    match row {
        Some(account) => may_act_as(ctx, caller, &acting_account(account)).await,
        None => Ok(()),
    }
}

/// A blank mode is none, as on TS.
fn named(mode: Option<String>) -> Option<String> {
    let mode = mode?.trim().to_owned();
    (!mode.is_empty()).then_some(mode)
}

fn require_found(changed: usize) -> ApiResult<Empty> {
    if changed == 0 {
        return Err(ApiError::not_found("schedule not found"));
    }
    Ok(Empty {})
}

/// A new schedule records `caller`'s account ([`Caller::grant_account`]); a
/// replace keeps the stored one, and needs [`may_act_as`] for it.
async fn create(
    ctx: &Ctx,
    caller: &Caller,
    mut d: Definition,
    heartbeat: bool,
) -> ApiResult<Schedule> {
    if let Target::Workspace { mode, .. } = &mut d.target {
        *mode = named(mode.take());
    }
    let now = now_ms();
    if d.name.trim().is_empty() || d.prompt.trim().is_empty() {
        return Err(ApiError::bad_request("name and prompt are required"));
    }
    let next_at = d.cadence.next(now).map_err(ApiError::bad_request)?;
    if d.max_runs == Some(0) || d.expires_at.is_some_and(|t| t <= next_at) {
        return Err(ApiError::bad_request(
            "the schedule must have at least one future run",
        ));
    }
    match &d.target {
        Target::Agent { agent_id } => {
            if ctx.agent_get(&Caller::Internal, agent_id).await?.archived {
                return Err(ApiError::conflict("agent is archived"));
            }
        }
        Target::Workspace {
            workspace_id,
            provider,
            ..
        } => {
            if provider.trim().is_empty() {
                return Err(ApiError::bad_request("provider is required"));
            }
            if ctx.workspace(workspace_id).await?.archived {
                return Err(ApiError::conflict("workspace is archived"));
            }
        }
    }
    let target = target_key(&d.target).map_err(internal)?;
    let replaced: Option<Option<String>> = {
        let (name, target) = (d.name.clone(), target.clone());
        ctx.db
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT account_id FROM schedules WHERE name=?1 AND target=?2 AND heartbeat=?3",
                    params![name, target, heartbeat],
                    |r| r.get(0),
                )
                .optional()?)
            })
            .await
            .map_err(internal)?
    };
    if let Some(account) = &replaced {
        may_act_as(ctx, caller, &acting_account(account.clone())).await?;
    }
    let account = caller.grant_account().map(str::to_owned);
    let (id, runs, d) = ctx
        .changes
        .write(move |tx| {
            let mut d = d;
            let before = heartbeat_counts(tx)?;
            let stored: Option<(String, Option<String>)> = tx
                .query_row(
                    "SELECT definition, account_id FROM schedules WHERE name=?1 AND target=?2 AND heartbeat=?3",
                    params![d.name, target, heartbeat],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            // The schedule checked above is the one replaced: one that
            // appeared or changed hands since was not checked.
            if stored.as_ref().map(|(_, account)| account) != replaced.as_ref() {
                return Ok(Err(ApiError::conflict("the schedule changed; try again")));
            }
            let stored = stored.map(|(definition, _)| definition);
            // A replace that leaves out archive_on_finish keeps the stored choice.
            if let (
                Some(stored),
                Target::Workspace {
                    archive_on_finish: archive @ None,
                    ..
                },
            ) = (stored, &mut d.target)
                && let Target::Workspace {
                    archive_on_finish: kept,
                    ..
                } = serde_json::from_str::<Definition>(&stored)?.target
            {
                *archive = kept;
            }
            let json = serde_json::to_string(&d)?;
            let (id, runs) = tx.query_row(
                "INSERT INTO schedules(id, name, target, heartbeat, definition, next_at, account_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(name, target, heartbeat) DO UPDATE SET definition=excluded.definition, next_at=excluded.next_at, paused=0
                 RETURNING id, runs",
                params![new_id("sch"), d.name, target, heartbeat, json, next_at, account],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            publish_heartbeats(tx, before)?;
            Ok(Ok((id, runs, d)))
        })
        .await
        .map_err(internal)??;
    Ok(Schedule {
        id,
        definition: d,
        heartbeat,
        next_at: Some(next_at),
        paused: false,
        runs,
    })
}

/// Pausing or resuming a completed schedule is a conflict, as on TS.
async fn pause(ctx: &Ctx, id: String, paused: bool) -> ApiResult<Empty> {
    let changed = ctx
        .changes
        .write(move |tx| {
            let before = heartbeat_counts(tx)?;
            let row: Option<(String, Option<i64>)> = tx
                .query_row(
                    "SELECT definition, next_at FROM schedules WHERE id=?1",
                    [&id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((definition, next_at)) = row else {
                return Ok(Ok(0));
            };
            // The claim path clears next_at once a schedule completes, so NULL means completed.
            if next_at.is_none() {
                return Ok(Err(ApiError::conflict("schedule is already completed")));
            }
            let next_at = if paused {
                next_at
            } else {
                let d: Definition = serde_json::from_str(&definition)?;
                d.cadence.next(now_ms()).ok()
            };
            let changed = tx.execute(
                "UPDATE schedules SET paused=?2, next_at=?3 WHERE id=?1",
                params![id, paused, next_at],
            )?;
            publish_heartbeats(tx, before)?;
            Ok(Ok(changed))
        })
        .await
        .map_err(internal)??;
    require_found(changed)
}

async fn delete(ctx: &Ctx, id: String, owner: Option<String>) -> ApiResult<Empty> {
    let changed = ctx
        .changes
        .write(move |tx| {
            let before = heartbeat_counts(tx)?;
            let removed = tx.execute(
                "DELETE FROM schedules WHERE id=?1 AND (?2 IS NULL OR
            (heartbeat=1 AND json_extract(target, '$.agent_id')=?2))",
                params![id, owner],
            )?;
            publish_heartbeats(tx, before)?;
            Ok(removed)
        })
        .await
        .map_err(internal)?;
    require_found(changed)
}

async fn list(ctx: &Ctx) -> ApiResult<Vec<Schedule>> {
    ctx.db.call(|c| {
        let mut stmt = c.prepare("SELECT id, definition, heartbeat, next_at, paused, runs FROM schedules ORDER BY name, id")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?;
        rows.map(|row| {
            let (id, definition, heartbeat, next_at, paused, runs) = row?;
            Ok(Schedule { id, definition: serde_json::from_str(&definition)?, heartbeat, next_at, paused, runs })
        }).collect()
    }).await.map_err(internal)
}

async fn logs(ctx: &Ctx, id: String) -> ApiResult<Vec<Run>> {
    ctx.db
        .call(move |c| {
            let mut stmt = c.prepare(
                "SELECT r.id, r.started_at, r.status, r.detail, p.workspace_id, p.agent_id
             FROM schedule_runs r LEFT JOIN schedule_run_places p ON p.run_id=r.id
             WHERE r.schedule_id=?1 ORDER BY r.started_at DESC, r.id DESC LIMIT 50",
            )?;
            Ok(stmt
                .query_map([id], |r| {
                    Ok(Run {
                        id: r.get(0)?,
                        started_at: r.get(1)?,
                        status: r.get(2)?,
                        detail: r.get(3)?,
                        workspace_id: r.get(4)?,
                        agent_id: r.get(5)?,
                    })
                })?
                .collect::<Result<_, _>>()?)
        })
        .await
        .map_err(internal)
}

/// Records where a run works as soon as each part exists, so an interrupted
/// run still shows its workspace and agent.
async fn record_place(ctx: &Ctx, run_id: &str, workspace_id: &str, agent_id: Option<&str>) {
    let (run_id, workspace_id, agent_id) = (
        run_id.to_owned(),
        workspace_id.to_owned(),
        agent_id.map(str::to_owned),
    );
    if let Err(e) = ctx
        .db
        .call(move |c| {
            c.execute(
                "INSERT INTO schedule_run_places(run_id, workspace_id, agent_id) VALUES (?1, ?2, ?3)
                 ON CONFLICT(run_id) DO UPDATE SET workspace_id=excluded.workspace_id, agent_id=excluded.agent_id",
                params![run_id, workspace_id, agent_id],
            )?;
            Ok(())
        })
        .await
    {
        tracing::warn!("could not record a scheduled run's workspace: {e}");
    }
}

pub async fn start(ctx: &Ctx) -> anyhow::Result<()> {
    let interrupted = ctx
        .changes
        .write(|tx| {
            let before = heartbeat_counts(tx)?;
            let interrupted: Vec<(String, String, Option<String>, Option<String>)> = tx
                .prepare(
                    "SELECT r.id, s.definition, p.workspace_id, p.agent_id FROM schedule_runs r
             JOIN schedules s ON s.id=r.schedule_id
             LEFT JOIN schedule_run_places p ON p.run_id=r.id WHERE r.status='running'",
                )?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<Result<_, _>>()?;
            let slots: Vec<(String, i64)> = tx
                .prepare(
                    "SELECT schedule_id, started_at FROM schedule_runs WHERE status='running'",
                )?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?;
            tx.execute(
                "UPDATE schedule_runs SET status='interrupted', detail=?1 WHERE status='running'",
                [INTERRUPTED],
            )?;
            let now = now_ms();
            for (schedule_id, started_at) in slots {
                recover_final_slot(tx, &schedule_id, started_at, now)?;
            }
            // As TS, a schedule skips the runs missed while the daemon was off. Unlike TS, a
            // heartbeat stays due: `claim` runs it once, then sets its next time from now.
            let missed: Vec<(String, String)> = tx
                .prepare(
                    "SELECT id, definition FROM schedules
                     WHERE next_at<=?1 AND paused=0 AND heartbeat=0",
                )?
                .query_map([now], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?;
            for (id, json) in missed {
                let d: Definition = serde_json::from_str(&json)?;
                let next = d
                    .cadence
                    .next(now)
                    .ok()
                    .filter(|at| d.expires_at.is_none_or(|end| *at < end));
                tx.execute(
                    "UPDATE schedules SET next_at=?2 WHERE id=?1",
                    params![id, next],
                )?;
            }
            publish_heartbeats(tx, before)?;
            Ok(interrupted)
        })
        .await?;
    // As TS recovers a run the restart cut short: its jj workspace goes by the
    // rules of a finished run. The agent may outlive the daemon (it runs in the
    // holder); a busy one keeps both.
    for (run_id, definition, workspace, agent) in interrupted {
        let Ok(Definition { target, .. }) = serde_json::from_str(&definition) else {
            continue;
        };
        let (
            Some(workspace),
            Target::Workspace {
                workspace_id,
                archive_on_finish,
                ..
            },
        ) = (workspace, target)
        else {
            continue;
        };
        if workspace == workspace_id {
            continue;
        }
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let place = Place {
                workspace: &workspace,
                isolated: true,
                agent: agent.as_deref(),
            };
            let Some(note) = finish(&ctx, &place, archive_on_finish.unwrap_or(true)).await else {
                return;
            };
            let detail = format!("{INTERRUPTED}. {note}");
            if let Err(e) = ctx
                .db
                .call(move |c| {
                    c.execute(
                        "UPDATE schedule_runs SET detail=?2 WHERE id=?1",
                        params![run_id, detail],
                    )?;
                    Ok(())
                })
                .await
            {
                tracing::warn!("could not record an interrupted run's cleanup: {e}");
            }
        });
    }
    let ctx = ctx.clone();
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(Duration::from_secs(1));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return,
                _ = ticks.tick() => {
                    match claim(&ctx).await {
                        Ok(Some(run)) => { tokio::spawn(deliver(ctx.clone(), run)); }
                        Ok(None) => {}
                        Err(e) => tracing::warn!("could not claim scheduled prompt: {e}"),
                    }
                }
            }
        }
    });
    Ok(())
}

/// A final slot leaves `next_at` NULL when it is claimed. If the limit was
/// raised or cleared before that run ended (or before the restart that cut it
/// short), the schedule gets the slot after it, as TS's `nextRunAfterSlot`.
/// The claim set `next_at` from the claim time, so stepping on from the run's
/// start is the slot that claim would have kept.
fn recover_final_slot(
    tx: &rusqlite::Connection,
    schedule_id: &str,
    started_at: i64,
    now: i64,
) -> anyhow::Result<()> {
    let row: Option<(String, Option<i64>, bool, u32)> = tx
        .query_row(
            "SELECT definition, next_at, paused, runs FROM schedules WHERE id=?1",
            [schedule_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((definition, None, false, runs)) = row else {
        return Ok(());
    };
    let d: Definition = serde_json::from_str(&definition)?;
    if d.max_runs.is_some_and(|max| runs >= max) || d.expires_at.is_some_and(|end| end <= now) {
        return Ok(());
    }
    let Ok(next) = d.cadence.next_past(started_at, now) else {
        return Ok(());
    };
    if d.expires_at.is_some_and(|end| next >= end) {
        return Ok(());
    }
    tx.execute(
        "UPDATE schedules SET next_at=?2 WHERE id=?1",
        params![schedule_id, next],
    )?;
    Ok(())
}

struct Claim {
    schedule_id: String,
    run_id: String,
    definition: Definition,
    heartbeat: bool,
    /// The account the run acts for ([`acting_account`]).
    account: String,
}

async fn claim(ctx: &Ctx) -> anyhow::Result<Option<Claim>> {
    ctx.changes.write(|tx| {
        let now = now_ms();
        if !tx.query_row("SELECT EXISTS(SELECT 1 FROM schedules WHERE next_at<=?1)", [now], |r| r.get::<_, bool>(0))? {
            return Ok(None);
        }
        let before = heartbeat_counts(tx)?;
        tx.execute(
            "UPDATE schedules SET next_at=NULL WHERE next_at<=?1 AND
             (json_extract(definition, '$.expires_at') <= ?1 OR runs >= json_extract(definition, '$.max_runs'))",
            [now],
        )?;
        let due = tx.query_row(
            "SELECT id, definition, heartbeat, account_id FROM schedules s WHERE paused=0 AND next_at<=?1 AND
             NOT EXISTS (SELECT 1 FROM schedule_runs r WHERE r.schedule_id=s.id AND status='running')
             ORDER BY next_at, id LIMIT 1",
            [now],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?, r.get::<_, Option<String>>(3)?)),
        ).optional()?;
        let Some((schedule_id, definition, heartbeat, account)) = due else {
            publish_heartbeats(tx, before)?;
            return Ok(None);
        };
        let definition: Definition = serde_json::from_str(&definition)?;
        let run_id = new_id("run");
        tx.execute("INSERT INTO schedule_runs(id, schedule_id, started_at, status) VALUES (?1,?2,?3,'running')", params![run_id, schedule_id, now])?;
        tx.execute(
            "UPDATE schedules SET next_at=CASE WHEN runs + 1 >= ?3 OR ?2 >= ?4 THEN NULL ELSE ?2 END,
             runs=runs+1 WHERE id=?1",
            params![schedule_id, definition.cadence.next(now).ok(), definition.max_runs, definition.expires_at],
        )?;
        prune_runs(tx, &schedule_id)?;
        publish_heartbeats(tx, before)?;
        Ok(Some(Claim { schedule_id, run_id, definition, heartbeat, account: acting_account(account) }))
    }).await
}

fn prune_runs(tx: &rusqlite::Connection, schedule_id: &str) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM schedule_runs WHERE schedule_id=?1 AND id NOT IN (
            SELECT id FROM schedule_runs WHERE schedule_id=?1 ORDER BY started_at DESC, id DESC LIMIT 50)",
        [schedule_id],
    )?;
    Ok(())
}

/// Runs a schedule now and waits for the dispatch to finish, like the TS daemon.
/// A manual run is recorded and counts toward `max_runs`, but it does not move
/// `next_at` or change `paused`; a paused schedule can be run this way.
async fn run_once(ctx: &Ctx, id: String) -> ApiResult<Schedule> {
    let claimed = ctx
        .db
        .call({
            let id = id.clone();
            move |c| {
                let tx = c.transaction()?;
                let row: Option<(String, Option<i64>, bool, Option<String>)> = tx
                    .query_row(
                        "SELECT definition, next_at, heartbeat, account_id FROM schedules WHERE id=?1",
                        [&id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()?;
                let Some((definition, next_at, heartbeat, account)) = row else {
                    return Ok(Err(ApiError::not_found("schedule not found")));
                };
                // The claim path clears next_at once a schedule completes, so NULL means completed.
                if next_at.is_none() {
                    return Ok(Err(ApiError::conflict("schedule is already completed")));
                }
                let running: bool = tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM schedule_runs WHERE schedule_id=?1 AND status='running')",
                    [&id],
                    |r| r.get(0),
                )?;
                if running {
                    return Ok(Err(ApiError::conflict("schedule is already running")));
                }
                let definition: Definition = serde_json::from_str(&definition)?;
                let run_id = new_id("run");
                tx.execute(
                    "INSERT INTO schedule_runs(id, schedule_id, started_at, status) VALUES (?1,?2,?3,'running')",
                    params![run_id, id, now_ms()],
                )?;
                tx.execute("UPDATE schedules SET runs=runs+1 WHERE id=?1", [&id])?;
                prune_runs(&tx, &id)?;
                tx.commit()?;
                Ok(Ok(Claim { schedule_id: id, run_id, definition, heartbeat, account: acting_account(account) }))
            }
        })
        .await
        .map_err(internal)??;
    deliver(ctx.clone(), claimed).await;
    get(ctx, id).await
}

/// Changes the definition in place. Runs, the target and the pause state are kept; a new
/// cadence moves `next_at` for an active or paused schedule.
async fn update(ctx: &Ctx, p: Update) -> ApiResult<Schedule> {
    let now = now_ms();
    if p.name.as_deref().is_some_and(|n| n.trim().is_empty())
        || p.prompt.as_deref().is_some_and(|s| s.trim().is_empty())
    {
        return Err(ApiError::bad_request("name and prompt are required"));
    }
    let id = p.id.clone();
    let read_id = id.clone();
    ctx.db
        .call(move |c| {
            let tx = c.transaction()?;
            let row: Option<(String, Option<i64>, bool)> = tx
                .query_row(
                    "SELECT definition, next_at, heartbeat FROM schedules WHERE id=?1",
                    [&id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((definition, next_at, heartbeat)) = row else {
                return Ok(Err(ApiError::not_found("schedule not found")));
            };
            if heartbeat {
                return Ok(Err(ApiError::not_found("schedule not found")));
            }
            let mut d: Definition = serde_json::from_str(&definition)?;
            if let Some(name) = p.name {
                d.name = name;
            }
            if let Some(prompt) = p.prompt {
                d.prompt = prompt;
            }
            let cadence_changed = p.cadence.is_some();
            if let Some(cadence) = p.cadence {
                d.cadence = cadence;
            }
            if let Some(max_runs) = p.max_runs {
                d.max_runs = max_runs;
            }
            if let Some(expires_at) = p.expires_at {
                d.expires_at = expires_at;
            }
            if p.isolation.is_some() || p.archive_on_finish.is_some() || p.mode.is_some() {
                let Target::Workspace {
                    isolation,
                    archive_on_finish,
                    mode,
                    ..
                } = &mut d.target
                else {
                    return Ok(Err(ApiError::bad_request(
                        "isolation, archive_on_finish and mode apply to workspace targets",
                    )));
                };
                if let Some(value) = p.mode {
                    *mode = named(value);
                }
                if let Some(value) = p.isolation {
                    *isolation = value;
                }
                if p.archive_on_finish.is_some() {
                    *archive_on_finish = p.archive_on_finish;
                }
            }
            if d.max_runs == Some(0) || d.expires_at.is_some_and(|t| t <= now) {
                return Ok(Err(ApiError::bad_request(
                    "the schedule must have at least one future run",
                )));
            }
            let next_at = match (cadence_changed, next_at) {
                (true, Some(_)) => match d.cadence.next(now) {
                    Ok(at) => Some(at),
                    Err(e) => return Ok(Err(ApiError::bad_request(e))),
                },
                (_, next_at) => next_at,
            };
            let json = serde_json::to_string(&d)?;
            let target = target_key(&d.target)?;
            match tx.execute(
                "UPDATE schedules SET name=?2, definition=?3, next_at=?4, target=?5 WHERE id=?1",
                params![id, d.name, json, next_at, target],
            ) {
                Ok(_) => {}
                Err(e)
                    if e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) =>
                {
                    return Ok(Err(ApiError::conflict(
                        "a schedule with this name already exists",
                    )));
                }
                Err(e) => return Err(e.into()),
            }
            tx.commit()?;
            Ok(Ok(()))
        })
        .await
        .map_err(internal)??;
    get(ctx, read_id).await
}

async fn get(ctx: &Ctx, id: String) -> ApiResult<Schedule> {
    ctx.db
        .call(move |c| {
            let row = c
                .query_row(
                    "SELECT id, definition, heartbeat, next_at, paused, runs FROM schedules WHERE id=?1",
                    [&id],
                    |r| Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                )
                .optional()?;
            let Some((id, definition, heartbeat, next_at, paused, runs)) = row else {
                return Ok(Err(ApiError::not_found("schedule not found")));
            };
            Ok(Ok(Schedule { id, definition: serde_json::from_str(&definition)?, heartbeat, next_at, paused, runs }))
        })
        .await
        .map_err(internal)?
}

async fn deliver(ctx: Ctx, run: Claim) {
    let result = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => return,
        result = dispatch(&ctx, &run) => result,
    };
    let (status, detail, ended) = match result {
        Ok((status, detail)) => (status.label(), detail, false),
        Err(error) => {
            let ended = matches!(error.code.as_str(), "not_found" | "conflict");
            let status = if error.code == "agent_interrupted" {
                "interrupted"
            } else {
                "failed"
            };
            (status, Some(error.message), ended)
        }
    };
    if let Err(error) = ctx
        .changes
        .write(move |tx| {
            let before = heartbeat_counts(tx)?;
            // Only a running row: one the startup sweep already marked
            // `interrupted` keeps that single final status.
            tx.execute(
                "UPDATE schedule_runs SET status=?2, detail=?3 WHERE id=?1 AND status='running'",
                params![run.run_id, status, detail],
            )?;
            if ended {
                tx.execute(
                    "UPDATE schedules SET next_at=NULL WHERE id=?1",
                    [run.schedule_id],
                )?;
            } else if let Some(started_at) = tx
                .query_row(
                    "SELECT started_at FROM schedule_runs WHERE id=?1",
                    [&run.run_id],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
            {
                recover_final_slot(tx, &run.schedule_id, started_at, now_ms())?;
            }
            publish_heartbeats(tx, before)?;
            Ok(())
        })
        .await
    {
        tracing::warn!("could not persist scheduled run outcome: {error}");
    }
}

/// Run one claimed firing. Its prompt records the schedule (heartbeats too)
/// and the account it acts for as its origin, unless that is a service
/// account, which is never a prompt author.
async fn dispatch(ctx: &Ctx, run: &Claim) -> ApiResult<(Done, Option<String>)> {
    let author = match ctx.auth.prompt_author(&run.account).await {
        Ok(author) => author,
        Err(e) => {
            tracing::warn!(account = %run.account, "cannot read the account's kind: {e:#}");
            Some(run.account.clone())
        }
    };
    let origin = MessageOrigin {
        account_id: author,
        ..MessageOrigin::source("schedule", &run.schedule_id)
    };
    paseo_core::origin::scope(Some(origin), dispatch_run(ctx, run)).await
}

/// The caller a run starts agents and workspaces as: the schedule's account,
/// held within the agent preset, so the agent it starts records that account
/// and its token never holds more. Named as the run's prompts are sent.
fn run_caller(run: &Claim) -> Caller {
    let kind = if run.heartbeat {
        "heartbeat"
    } else {
        "schedule"
    };
    Caller::Client {
        name: format!("{kind}:{}", run.definition.name),
        account_id: run.account.clone(),
        grants: Some(AGENT_PERMISSIONS),
    }
}

async fn dispatch_run(ctx: &Ctx, run: &Claim) -> ApiResult<(Done, Option<String>)> {
    let caller = run_caller(run);
    // Starting or prompting an agent is a write; a revoked account fails here too.
    ctx.check_permission(&caller, Some(Permission::WorkspaceWrite), "a scheduled run")
        .await?;
    match &run.definition.target {
        Target::Agent { agent_id } => {
            // A firing while the agent has a turn in flight is skipped, not queued: it is recorded
            // as failed, as the TypeScript daemon records it. A turn waiting on a permission or a
            // question counts as in flight.
            if ctx.agent_get(&Caller::Internal, agent_id).await?.busy() {
                return Err(ApiError::new(
                    "busy",
                    format!("Agent {agent_id} already has an active run"),
                ));
            }
            // The agent keeps the account it was started for; the check
            // above stands for the prompt's own `agent.prompt` permission.
            let prompt = ctx
                .agent_queue_prompt(
                    &Caller::Internal,
                    agent_id,
                    &run.definition.prompt,
                    caller.name(),
                )
                .await?;
            // As TS, the run lasts the agent's turn and fails as a workspace run does. Each
            // delivery is its own task, so the wait holds up only this schedule, never the
            // agent (the prompt went through its normal queue) or other schedules.
            let view = ctx.agent_wait(&Caller::Internal, agent_id).await?;
            let done = outcome(ctx, &view, Some(&prompt)).await?;
            Ok((done, Some(prompt)))
        }
        Target::Workspace {
            workspace_id,
            provider,
            isolation,
            archive_on_finish,
            background,
            mode,
        } => {
            let archive = archive_on_finish.unwrap_or(true);
            let background = background.unwrap_or(true);
            let isolated = *isolation == Isolation::Jj;
            let workspace = if isolated {
                let project_id = ctx.workspace(workspace_id).await?.project_id;
                let made = ctx
                    .call(
                        &caller,
                        None,
                        "workspace.create",
                        json!({
                            "project_id": project_id,
                            "title": run.definition.name,
                            "op": run.run_id,
                            "background": background,
                        }),
                    )
                    .await?;
                serde_json::from_value::<Workspace>(made)
                    .map_err(internal)?
                    .id
            } else {
                workspace_id.clone()
            };
            record_place(ctx, &run.run_id, &workspace, None).await;
            let new = NewAgent {
                workspace_id: workspace.clone(),
                provider: provider.clone(),
                prompt: Some(run.definition.prompt.clone()),
                title: Some(run.definition.name.clone()),
                op: Some(run.run_id.clone()),
                background: Some(background),
                mode: mode.clone(),
                unattended: true,
            };
            let created = ctx.agent_create(&caller, &new).await;
            let agent = created.as_ref().ok().map(|a| a.id.clone());
            if let Some(agent) = &agent {
                record_place(ctx, &run.run_id, &workspace, Some(agent)).await;
            }
            let waited = match created {
                Ok(a) => match ctx.agent_wait(&Caller::Internal, &a.id).await {
                    Ok(view) => outcome(ctx, &view, None).await,
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            };
            let place = Place {
                workspace: &workspace,
                isolated,
                agent: agent.as_deref(),
            };
            let note = finish(ctx, &place, archive).await;
            match (waited, note) {
                (Ok(done), note) => Ok((done, note)),
                (Err(mut e), Some(note)) => {
                    e.message = format!("{}. {note}", e.message);
                    Err(e)
                }
                (Err(e), None) => Err(e),
            }
        }
    }
}

/// The detail of a run a daemon restart cut short, in TS's words.
const INTERRUPTED: &str = "Daemon restarted before the scheduled run completed";

/// How a run that did not fail ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Done {
    /// The run's turn ended cleanly: the timeline has its `turn_end`.
    Succeeded,
    /// Handed off, outcome unknown: the prompt is still queued (a paused
    /// queue), or `agent.wait` gave up while the turn was still running.
    Sent,
}

impl Done {
    fn label(self) -> &'static str {
        match self {
            Done::Succeeded => "succeeded",
            Done::Sent => "sent",
        }
    }
}

/// How a run went once `agent.wait` returned `view`. As on TS, for either
/// target: an agent stopped on a permission or a question, or ended in error,
/// failed the run (the error is TS's: the agent's last reply, else a generic
/// line); neither ends the schedule. Otherwise the run succeeded only when
/// the timeline shows its turn ended. `prompt` names the run's prompt (its
/// `user_message` carries the id); without it (a workspace run's new agent)
/// the run's turn is the agent's first. A workspace run whose turn ended
/// `cancelled` failed, as TS fails a new-agent run whose `runAgent` was
/// canceled; TS records an agent-target run with a canceled turn as
/// succeeded, and so does this. A turn that ended `interrupted` (the agent
/// runtime restarted during it) makes either kind of run `interrupted`, with
/// the error TS gives a run its restart cut short (TS calls such runs
/// `failed`; RS keeps them apart).
async fn outcome(ctx: &Ctx, view: &AgentView, prompt: Option<&str>) -> ApiResult<Done> {
    let id = &view.id;
    match view.status.as_str() {
        "blocked" => {
            return Err(ApiError::new(
                "agent_blocked",
                format!("Scheduled agent {id} is waiting for permission"),
            ));
        }
        "error" => {
            return Err(ApiError::new(
                "agent_error",
                last_reply(ctx, id)
                    .await
                    .unwrap_or_else(|| format!("Scheduled agent {id} failed")),
            ));
        }
        _ => {}
    }
    Ok(match turn_end(ctx, id, prompt).await.as_deref() {
        Some("interrupted") => {
            return Err(ApiError::new("agent_interrupted", INTERRUPTED));
        }
        Some("cancelled") if prompt.is_none() => {
            return Err(ApiError::new(
                "agent_cancelled",
                format!("Scheduled agent {id} was canceled"),
            ));
        }
        Some(_) => Done::Succeeded,
        None => Done::Sent,
    })
}

/// Reads `agent`'s timeline from the newest item back (pages of 1000, at
/// most 50) to the run's `user_message` (with `data.prompt` = `prompt`, or
/// the agent's first), and returns the `reason` of the first `turn_end` after
/// it: `None` while that turn has not ended or the prompt is still queued.
async fn turn_end(ctx: &Ctx, agent: &str, prompt: Option<&str>) -> Option<String> {
    let (host, id) = match agent.split_once('/') {
        Some((host, id)) => (Some(host), id),
        None => (None, agent),
    };
    let mut before: Option<u64> = None;
    let mut end: Option<String> = None;
    for _ in 0..50 {
        let mut params = json!({ "id": id, "limit": 1000 });
        if let Some(before) = before {
            params["before"] = json!(before);
        }
        let page = ctx
            .call(&Caller::Internal, host, "agent.timeline.page", params)
            .await
            .ok()?;
        let items = page["items"].as_array()?;
        for item in items.iter().rev() {
            match item["kind"].as_str() {
                Some("turn_end") => {
                    end = Some(
                        item["data"]["reason"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                    );
                }
                Some("user_message") if prompt.is_some_and(|p| item["data"]["prompt"] == p) => {
                    return end;
                }
                _ => {}
            }
        }
        let first = items.first().and_then(|item| item["index"].as_u64());
        if page["has_more"] != true || first.is_none() {
            // Without a prompt id the run's turn is the agent's first.
            return if prompt.is_none() && items.iter().any(|i| i["kind"] == "user_message") {
                end
            } else {
                None
            };
        }
        before = first;
    }
    None
}

/// The text of the agent's latest assistant message, if it has one.
async fn last_reply(ctx: &Ctx, agent: &str) -> Option<String> {
    let rows: Vec<serde_json::Value> = ctx
        .call_internal("agent.timeline.get", json!({ "id": agent, "limit": 200 }))
        .await
        .ok()?;
    rows.iter()
        .rev()
        .find(|row| row["kind"] == "assistant_message")
        .and_then(|row| row["data"]["text"].as_str())
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
}

/// Where a workspace-target run worked.
struct Place<'a> {
    workspace: &'a str,
    /// The run's own jj workspace, not the shared target.
    isolated: bool,
    agent: Option<&'a str>,
}

/// Archives what a finished run leaves, by TS's rules: with
/// `archive_on_finish` the agent and an isolated run's workspace go, whatever
/// the outcome; an isolated workspace whose agent never started goes anyway.
/// The shared target workspace is never archived. An agent still busy
/// (waiting on a permission or a question) keeps both, as TS's running-agent
/// archive check does. `workspace.archive` keeps its own safety checks; what
/// it or the agent archive refuses is returned for the run log.
async fn finish(ctx: &Ctx, place: &Place<'_>, archive_on_finish: bool) -> Option<String> {
    if !archive_on_finish && place.agent.is_some() {
        return None;
    }
    if let Some(agent) = place.agent {
        match ctx.agent_get(&Caller::Internal, agent).await {
            Ok(view) if view.busy() => {
                let kept = if place.isolated {
                    format!("Kept agent {agent} and workspace {}", place.workspace)
                } else {
                    format!("Kept agent {agent}")
                };
                return Some(format!("{kept}: the agent is still {}", view.status));
            }
            Ok(_) => {}
            Err(e) => return Some(format!("Kept agent {agent}: {}", e.message)),
        }
    }
    if place.isolated {
        // Archiving the workspace archives its agents too.
        return ctx
            .call_internal::<serde_json::Value>(
                "workspace.archive",
                json!({ "id": place.workspace }),
            )
            .await
            .err()
            .map(|e| format!("Workspace {} stayed active: {}", place.workspace, e.message));
    }
    let agent = place.agent?;
    ctx.agent_archive(&Caller::Internal, agent)
        .await
        .err()
        .map(|e| format!("Kept agent {agent}: {}", e.message))
}
