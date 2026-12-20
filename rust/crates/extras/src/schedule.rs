//! Host-local recurring prompts. The database claims a slot before dispatch so
//! a restarted daemon cannot send the same slot twice.
use std::time::Duration;

mod cron;

use paseo_core::agent_api::{AgentApi, NewAgent};
use paseo_core::db::Migrations;
use paseo_core::ids::{new_id, now_ms};
use paseo_core::{ApiError, ApiResult, Caller, Ctx, Empty, MethodOpts, Registry, internal};
use rusqlite::{OptionalExtension, params};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

pub static MIGRATIONS: Migrations = Migrations {
    owner: "extras",
    steps: &[|c| {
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
    }],
};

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
    },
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
    status: String,
    detail: Option<String>,
}

pub fn register(reg: &mut Registry) {
    reg.method(
        "schedule.create",
        MethodOpts::agent("Create or replace a recurring prompt").mcp(),
        |req, mut d: Definition| async move {
            if let Caller::Agent { agent_id, host, .. } = &req.caller {
                match &mut d.target {
                    Target::Workspace {
                        workspace_id,
                        provider,
                    } => {
                        req.ctx.check_workspace(&req.caller, workspace_id).await?;
                        if provider.trim().is_empty() {
                            let agent = if req.ctx.is_local_host(Some(host)) {
                                agent_id.clone()
                            } else {
                                format!("{host}/{agent_id}")
                            };
                            *provider = req.ctx.agent_get(&Caller::Internal, &agent).await?.provider;
                        }
                    }
                    Target::Agent { .. } => {
                        return Err(ApiError::forbidden(
                            "agents create schedules that start a new agent in a workspace; use heartbeat.create to prompt yourself",
                        ));
                    }
                }
            }
            create(&req.ctx, d, false).await
        },
    );
    reg.method(
        "schedule.list",
        MethodOpts::agent("List recurring prompts and heartbeats; an agent sees only schedules that start a new agent in a workspace").mcp(),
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
        MethodOpts::agent("Read one schedule and its recent runs").mcp(),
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
        MethodOpts::agent("Read recent runs for a schedule").mcp(),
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
        MethodOpts::agent("Pause or resume a recurring prompt").mcp(),
        |req, p: Pause| async move {
            agent_may_change(&req.ctx, &req.caller, &p.id).await?;
            pause(&req.ctx, p.id, p.paused).await
        },
    );
    reg.method(
        "schedule.update",
        MethodOpts::agent("Change a recurring prompt's name, prompt, cadence or limits").mcp(),
        |req, p: Update| async move {
            agent_may_change(&req.ctx, &req.caller, &p.id).await?;
            update(&req.ctx, p).await
        },
    );
    reg.method(
        "schedule.run_once",
        MethodOpts::agent("Run a recurring prompt now, outside its cadence").mcp(),
        |req, p: Id| async move {
            agent_may_change(&req.ctx, &req.caller, &p.id).await?;
            run_once(&req.ctx, p.id).await
        },
    );
    reg.method(
        "schedule.delete",
        MethodOpts::agent("Remove a recurring prompt").mcp(),
        |req, p: Id| async move {
            agent_may_change(&req.ctx, &req.caller, &p.id).await?;
            delete(&req.ctx, p.id, None).await
        },
    );
    reg.method(
        "heartbeat.create",
        MethodOpts::agent("Send a periodic check-in prompt to the calling agent").mcp(),
        |req, p: Heartbeat| async move {
            let agent_id = own_agent(&req.ctx, &req.caller)?;
            create(
                &req.ctx,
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
        MethodOpts::agent("Stop a heartbeat belonging to the calling agent").mcp(),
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

fn require_found(changed: usize) -> ApiResult<Empty> {
    if changed == 0 {
        return Err(ApiError::not_found("schedule not found"));
    }
    Ok(Empty {})
}

async fn create(ctx: &Ctx, d: Definition, heartbeat: bool) -> ApiResult<Schedule> {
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
        } => {
            if provider.trim().is_empty() {
                return Err(ApiError::bad_request("provider is required"));
            }
            if ctx.workspace(workspace_id).await?.archived {
                return Err(ApiError::conflict("workspace is archived"));
            }
        }
    }
    let target = serde_json::to_string(&d.target).map_err(internal)?;
    let json = serde_json::to_string(&d).map_err(internal)?;
    let name = d.name.clone();
    let (id, runs) =
        ctx.db
            .call(move |c| {
                Ok(c.query_row(
            "INSERT INTO schedules(id, name, target, heartbeat, definition, next_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(name, target, heartbeat) DO UPDATE SET definition=excluded.definition, next_at=excluded.next_at, paused=0
             RETURNING id, runs",
            params![new_id("sch"), name, target, heartbeat, json, next_at],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
            })
            .await
            .map_err(internal)?;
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
        .db
        .call(move |c| {
            let tx = c.transaction()?;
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
            tx.commit()?;
            Ok(Ok(changed))
        })
        .await
        .map_err(internal)??;
    require_found(changed)
}

async fn delete(ctx: &Ctx, id: String, owner: Option<String>) -> ApiResult<Empty> {
    let changed = ctx
        .db
        .call(move |c| {
            Ok(c.execute(
                "DELETE FROM schedules WHERE id=?1 AND (?2 IS NULL OR
            (heartbeat=1 AND json_extract(target, '$.agent_id')=?2))",
                params![id, owner],
            )?)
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
    ctx.db.call(move |c| {
        let mut stmt = c.prepare("SELECT id, started_at, status, detail FROM schedule_runs WHERE schedule_id=?1 ORDER BY started_at DESC, id DESC LIMIT 50")?;
        Ok(stmt.query_map([id], |r| Ok(Run { id: r.get(0)?, started_at: r.get(1)?, status: r.get(2)?, detail: r.get(3)? }))?
            .collect::<Result<_, _>>()?)
    }).await.map_err(internal)
}

pub async fn start(ctx: &Ctx) -> anyhow::Result<()> {
    ctx.db.call(|c| {
        let tx = c.transaction()?;
        tx.execute("UPDATE schedule_runs SET status='interrupted', detail='Daemon restarted before the run completed' WHERE status='running'", [])?;
        let now = now_ms();
        let missed: Vec<(String, String)> = tx.prepare(
            "SELECT id, definition FROM schedules WHERE next_at<=?1 AND paused=0",
        )?.query_map([now], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
        for (id, json) in missed {
            let d: Definition = serde_json::from_str(&json)?;
            let next = d.cadence.next(now).ok().filter(|at| d.expires_at.is_none_or(|end| *at < end));
            tx.execute("UPDATE schedules SET next_at=?2 WHERE id=?1", params![id, next])?;
        }
        tx.commit()?;
        Ok(())
    }).await?;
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

struct Claim {
    schedule_id: String,
    run_id: String,
    definition: Definition,
    heartbeat: bool,
}

async fn claim(ctx: &Ctx) -> anyhow::Result<Option<Claim>> {
    ctx.db.call(|c| {
        let tx = c.transaction()?;
        let now = now_ms();
        tx.execute(
            "UPDATE schedules SET next_at=NULL WHERE next_at<=?1 AND
             (json_extract(definition, '$.expires_at') <= ?1 OR runs >= json_extract(definition, '$.max_runs'))",
            [now],
        )?;
        let due = tx.query_row(
            "SELECT id, definition, heartbeat FROM schedules s WHERE paused=0 AND next_at<=?1 AND
             NOT EXISTS (SELECT 1 FROM schedule_runs r WHERE r.schedule_id=s.id AND status='running')
             ORDER BY next_at, id LIMIT 1",
            [now],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?)),
        ).optional()?;
        let Some((schedule_id, definition, heartbeat)) = due else {
            tx.commit()?;
            return Ok(None);
        };
        let definition: Definition = serde_json::from_str(&definition)?;
        let run_id = new_id("run");
        tx.execute("INSERT INTO schedule_runs VALUES (?1,?2,?3,'running',NULL)", params![run_id, schedule_id, now])?;
        tx.execute(
            "UPDATE schedules SET next_at=CASE WHEN runs + 1 >= ?3 OR ?2 >= ?4 THEN NULL ELSE ?2 END,
             runs=runs+1 WHERE id=?1",
            params![schedule_id, definition.cadence.next(now).ok(), definition.max_runs, definition.expires_at],
        )?;
        prune_runs(&tx, &schedule_id)?;
        tx.commit()?;
        Ok(Some(Claim { schedule_id, run_id, definition, heartbeat }))
    }).await
}

fn prune_runs(tx: &rusqlite::Transaction, schedule_id: &str) -> rusqlite::Result<()> {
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
                    "INSERT INTO schedule_runs VALUES (?1,?2,?3,'running',NULL)",
                    params![run_id, id, now_ms()],
                )?;
                tx.execute("UPDATE schedules SET runs=runs+1 WHERE id=?1", [&id])?;
                prune_runs(&tx, &id)?;
                tx.commit()?;
                Ok(Ok(Claim { schedule_id: id, run_id, definition, heartbeat }))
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
            match tx.execute(
                "UPDATE schedules SET name=?2, definition=?3, next_at=?4 WHERE id=?1",
                params![id, d.name, json, next_at],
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
        Ok(detail) => ("sent", detail, false),
        Err(error) => {
            let ended = matches!(error.code.as_str(), "not_found" | "conflict");
            ("failed", error.message, ended)
        }
    };
    if let Err(error) = ctx
        .db
        .call(move |c| {
            let tx = c.transaction()?;
            tx.execute(
                "UPDATE schedule_runs SET status=?2, detail=?3 WHERE id=?1",
                params![run.run_id, status, detail],
            )?;
            if ended {
                tx.execute(
                    "UPDATE schedules SET next_at=NULL WHERE id=?1",
                    [run.schedule_id],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    {
        tracing::warn!("could not persist scheduled run outcome: {error}");
    }
}

/// Run one claimed firing. Its prompt records the schedule as its origin (heartbeats too).
async fn dispatch(ctx: &Ctx, run: &Claim) -> ApiResult<String> {
    let origin = paseo_core::origin::MessageOrigin::source("schedule", &run.schedule_id);
    paseo_core::origin::scope(Some(origin), dispatch_run(ctx, run)).await
}

async fn dispatch_run(ctx: &Ctx, run: &Claim) -> ApiResult<String> {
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
            let kind = if run.heartbeat {
                "heartbeat"
            } else {
                "schedule"
            };
            let sender = format!("{kind}:{}", run.definition.name);
            ctx.agent_queue_prompt(&Caller::Internal, agent_id, &run.definition.prompt, &sender)
                .await
        }
        Target::Workspace {
            workspace_id,
            provider,
        } => {
            let new = NewAgent {
                workspace_id: workspace_id.clone(),
                provider: provider.clone(),
                prompt: Some(run.definition.prompt.clone()),
                title: Some(run.definition.name.clone()),
                op: Some(run.run_id.clone()),
            };
            let id = ctx.agent_create(&Caller::Internal, &new).await?.id;
            if ctx.agent_wait(&Caller::Internal, &id).await?.status == "idle" {
                ctx.agent_archive(&Caller::Internal, &id).await?;
            }
            Ok(id)
        }
    }
}
