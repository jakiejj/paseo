//! SQLite tables `agents` and `timeline_items` (D3).

use std::collections::BTreeMap;

use paseo_core::{ApiResult, Ctx, internal};
use paseo_protocol::types::{Agent, AgentStatus, TimelineItem, TimelineKind};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

pub fn init_schema(ctx: &Ctx) -> anyhow::Result<()> {
    ctx.db.with(|c| {
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS agents (
                id TEXT PRIMARY KEY,
                workspace_id TEXT NOT NULL,
                archived INTEGER NOT NULL,
                status TEXT NOT NULL,
                -- Still named after its first prompt (no explicit title given).
                auto_title INTEGER NOT NULL DEFAULT 0,
                json TEXT NOT NULL,
                -- Session config options asked for (`agent.set_option`), JSON object.
                options TEXT NOT NULL DEFAULT '{}',
                -- The adapter's last `configOptions`, so they outlive a restart.
                config_options TEXT NOT NULL DEFAULT 'null',
                -- `agent.create`'s `op`: a retry returns this row.
                create_op TEXT,
                created_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS timeline_items (
                id TEXT PRIMARY KEY,
                agent_id TEXT NOT NULL,
                idx INTEGER NOT NULL,
                kind TEXT NOT NULL,
                data TEXT NOT NULL,
                done INTEGER NOT NULL,
                created_at INTEGER NOT NULL,
                rev INTEGER NOT NULL DEFAULT 0);
             CREATE INDEX IF NOT EXISTS timeline_items_agent ON timeline_items(agent_id, idx);
             -- `agent.prompt`'s `op`: a retry returns `result` instead of sending again.
             CREATE TABLE IF NOT EXISTS prompt_ops (
                agent_id TEXT NOT NULL,
                op TEXT NOT NULL,
                result TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                PRIMARY KEY (agent_id, op));",
        )?;
        // Databases from builds before `options`.
        let has_options: bool = c.query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('agents') WHERE name='options'",
            [],
            |r| r.get(0),
        )?;
        if !has_options {
            c.execute_batch("ALTER TABLE agents ADD COLUMN options TEXT NOT NULL DEFAULT '{}'")?;
        }
        // Databases from builds before `config_options`.
        let has_config: bool = c.query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('agents') WHERE name='config_options'",
            [],
            |r| r.get(0),
        )?;
        if !has_config {
            c.execute_batch(
                "ALTER TABLE agents ADD COLUMN config_options TEXT NOT NULL DEFAULT 'null'",
            )?;
        }
        // Databases from builds before `create_op`.
        let has_op: bool = c.query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('agents') WHERE name='create_op'",
            [],
            |r| r.get(0),
        )?;
        if !has_op {
            c.execute_batch("ALTER TABLE agents ADD COLUMN create_op TEXT")?;
        }
        c.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS agents_create_op ON agents(create_op)")?;
        // Databases from builds before `rev`.
        let has_rev: bool = c.query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('timeline_items') WHERE name='rev'",
            [],
            |r| r.get(0),
        )?;
        if !has_rev {
            c.execute_batch(
                "ALTER TABLE timeline_items ADD COLUMN rev INTEGER NOT NULL DEFAULT 0",
            )?;
        }
        c.execute_batch(
            "CREATE INDEX IF NOT EXISTS timeline_items_rev ON timeline_items(agent_id, rev)",
        )?;
        Ok(())
    })
}

fn enum_str<T: serde::Serialize>(v: T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

/// Upsert an agent row (inside a [`paseo_core::ChangeTx`] or a plain connection).
pub fn save_agent(c: &Connection, a: &Agent, auto_title: bool) -> anyhow::Result<()> {
    let json = serde_json::to_string(a)?;
    c.execute(
        "INSERT INTO agents (id, workspace_id, archived, status, auto_title, json, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7)
         ON CONFLICT(id) DO UPDATE SET workspace_id=excluded.workspace_id, archived=excluded.archived,
           status=excluded.status, auto_title=excluded.auto_title, json=excluded.json",
        params![a.id, a.workspace_id, a.archived, enum_str(a.status), auto_title, json, a.created_at],
    )?;
    Ok(())
}

/// Record `agent.create`'s idempotency key on a new agent's row.
pub fn set_create_op(c: &Connection, id: &str, op: &str) -> anyhow::Result<()> {
    c.execute(
        "UPDATE agents SET create_op=?2 WHERE id=?1",
        params![id, op],
    )?;
    Ok(())
}

/// The agent an earlier `agent.create` with this `op` made.
pub async fn agent_by_op(ctx: &Ctx, op: &str) -> ApiResult<Option<Agent>> {
    let op = op.to_string();
    let row: Option<String> = ctx
        .db
        .call(move |c| {
            Ok(
                c.query_row("SELECT json FROM agents WHERE create_op=?1", [op], |r| {
                    r.get(0)
                })
                .optional()?,
            )
        })
        .await
        .map_err(internal)?;
    row.map(|j| serde_json::from_str(&j).map_err(internal))
        .transpose()
}

/// How long a prompt `op` is remembered: long enough for any reconnect retry.
const PROMPT_OP_TTL_MS: i64 = 7 * 24 * 3600 * 1000;

/// The result an earlier `agent.prompt` with this `op` returned.
pub async fn prompt_op(ctx: &Ctx, agent_id: &str, op: &str) -> ApiResult<Option<Value>> {
    let (agent_id, op) = (agent_id.to_string(), op.to_string());
    let row: Option<String> = ctx
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT result FROM prompt_ops WHERE agent_id=?1 AND op=?2",
                [agent_id, op],
                |r| r.get(0),
            )
            .optional()?)
        })
        .await
        .map_err(internal)?;
    row.map(|j| serde_json::from_str(&j).map_err(internal))
        .transpose()
}

/// Record `agent.prompt`'s `op` and its result; drops ones past the TTL.
pub async fn save_prompt_op(ctx: &Ctx, agent_id: &str, op: &str, result: &Value) -> ApiResult<()> {
    let (agent_id, op, result) = (agent_id.to_string(), op.to_string(), result.to_string());
    let now = paseo_core::ids::now_ms();
    ctx.db
        .call(move |c| {
            c.execute(
                "DELETE FROM prompt_ops WHERE created_at < ?1",
                [now - PROMPT_OP_TTL_MS],
            )?;
            c.execute(
                "INSERT OR REPLACE INTO prompt_ops (agent_id, op, result, created_at) VALUES (?1,?2,?3,?4)",
                params![agent_id, op, result, now],
            )?;
            Ok(())
        })
        .await
        .map_err(internal)
}

/// Session config options by option id or category: `thought_level` → `high`.
pub type Options = BTreeMap<String, String>;

pub struct Loaded {
    pub agent: Agent,
    pub auto_title: bool,
    pub options: Options,
    /// The adapter's last `configOptions` (`null` before any session).
    pub config_options: Value,
}

pub async fn load_agent(ctx: &Ctx, id: &str) -> ApiResult<Option<Loaded>> {
    let id = id.to_string();
    let row: Option<(String, bool, String, String)> = ctx
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT json, auto_title, options, config_options FROM agents WHERE id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?)
        })
        .await
        .map_err(internal)?;
    row.map(|(j, auto_title, o, co)| {
        Ok(Loaded {
            agent: serde_json::from_str(&j).map_err(internal)?,
            auto_title,
            options: serde_json::from_str(&o).unwrap_or_default(),
            config_options: serde_json::from_str(&co).unwrap_or_default(),
        })
    })
    .transpose()
}

pub async fn save_config_options(ctx: &Ctx, id: &str, opts: &Value) -> ApiResult<()> {
    let (id, json) = (id.to_string(), opts.to_string());
    ctx.db
        .call(move |c| {
            c.execute(
                "UPDATE agents SET config_options=?2 WHERE id=?1",
                params![id, json],
            )?;
            Ok(())
        })
        .await
        .map_err(internal)
}

pub async fn save_options(ctx: &Ctx, id: &str, options: &Options) -> ApiResult<()> {
    let (id, json) = (
        id.to_string(),
        serde_json::to_string(options).map_err(internal)?,
    );
    ctx.db
        .call(move |c| {
            c.execute(
                "UPDATE agents SET options=?2 WHERE id=?1",
                params![id, json],
            )?;
            Ok(())
        })
        .await
        .map_err(internal)
}

pub async fn list_agents(
    ctx: &Ctx,
    workspace_id: Option<String>,
    archived: Option<bool>,
) -> ApiResult<Vec<Agent>> {
    let rows: Vec<String> = ctx
        .db
        .call(move |c| {
            let mut s = c.prepare(
                "SELECT json FROM agents WHERE (?1 IS NULL OR workspace_id=?1) AND (?2 IS NULL OR archived=?2) ORDER BY created_at",
            )?;
            let rows = s.query_map(params![workspace_id, archived], |r| r.get(0))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .map_err(internal)?;
    rows.iter()
        .map(|j| serde_json::from_str(j).map_err(internal))
        .collect()
}

/// Agents left mid-turn by a previous daemon run.
pub async fn interrupted_agents(ctx: &Ctx) -> ApiResult<Vec<Agent>> {
    let all = list_agents(ctx, None, Some(false)).await?;
    Ok(all
        .into_iter()
        .filter(|a| {
            matches!(
                a.status,
                AgentStatus::Running | AgentStatus::Starting | AgentStatus::Blocked
            )
        })
        .collect())
}

pub fn delete_agent(c: &Connection, id: &str) -> anyhow::Result<()> {
    c.execute("DELETE FROM timeline_items WHERE agent_id=?1", [id])?;
    c.execute("DELETE FROM prompt_ops WHERE agent_id=?1", [id])?;
    c.execute("DELETE FROM agents WHERE id=?1", [id])?;
    Ok(())
}

/// Saves items with the `rev` they carry (0 without one).
pub fn save_items(c: &Connection, rows: &[TimelineItem]) -> anyhow::Result<()> {
    for i in rows {
        c.execute(
            "INSERT INTO timeline_items (id, agent_id, idx, kind, data, done, created_at, rev) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(id) DO UPDATE SET data=excluded.data, done=excluded.done, rev=excluded.rev",
            params![i.id, i.agent_id, i.index as i64, enum_str(i.kind), i.data.to_string(), i.done, i.created_at, i.rev.unwrap_or(0) as i64],
        )?;
    }
    Ok(())
}

/// Live (unarchived) agents whose `parent` is `parent_ref` (`<host>/<agent id>`).
pub async fn children(ctx: &Ctx, parent_ref: &str) -> ApiResult<Vec<Agent>> {
    let parent_ref = parent_ref.to_string();
    let rows: Vec<String> = ctx
        .db
        .call(move |c| {
            let mut s = c.prepare(
                "SELECT json FROM agents WHERE archived=0 AND json_extract(json, '$.parent')=?1 ORDER BY created_at",
            )?;
            let rows = s.query_map([parent_ref], |r| r.get(0))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .map_err(internal)?;
    rows.iter()
        .map(|j| serde_json::from_str(j).map_err(internal))
        .collect()
}

/// `(id, workspace_id, parent)` of every agent, for the scope rule.
pub async fn lineage(ctx: &Ctx) -> ApiResult<Vec<(String, String, Option<String>)>> {
    ctx.db
        .call(|c| {
            let mut s =
                c.prepare("SELECT id, workspace_id, json_extract(json, '$.parent') FROM agents")?;
            let rows = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .map_err(internal)
}

type RawRow = (String, String, i64, String, String, bool, i64, i64);

fn row_item(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
    ))
}

/// Which items [`items`] returns, oldest first in every case.
#[derive(Debug, Clone, Copy)]
pub enum Page {
    /// Items with `index > after` (all with `None`), up to `limit`.
    After(Option<u64>, Option<u64>),
    /// The last `n` items with `index < before` (the last `n` with `None`).
    Before(Option<u64>, u64),
    /// Items whose `rev` is larger.
    SinceRev(u64),
}

const COLS: &str =
    "SELECT id, agent_id, idx, kind, data, done, created_at, rev FROM timeline_items";

/// A page bound as SQLite's signed integer: past `i64::MAX` is past every row.
fn sql_int(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// Items with their `rev` set.
pub async fn items(ctx: &Ctx, agent_id: &str, page: Page) -> ApiResult<Vec<TimelineItem>> {
    let agent_id = agent_id.to_string();
    let rows = ctx
        .db
        .call(move |c| {
            let rows = match page {
                Page::After(after, limit) => {
                    let after = after.map_or(-1, sql_int);
                    let limit = limit.map_or(-1, sql_int);
                    let mut s = c.prepare(&format!(
                        "{COLS} WHERE agent_id=?1 AND idx>?2 ORDER BY idx LIMIT ?3"
                    ))?;
                    let rows = s.query_map(params![agent_id, after, limit], row_item)?;
                    rows.collect::<Result<Vec<_>, _>>()?
                }
                Page::Before(before, n) => {
                    let before = before.map_or(i64::MAX, sql_int);
                    let mut s = c.prepare(&format!(
                        "{COLS} WHERE agent_id=?1 AND idx<?2 ORDER BY idx DESC LIMIT ?3"
                    ))?;
                    let rows = s.query_map(params![agent_id, before, sql_int(n)], row_item)?;
                    let mut v = rows.collect::<Result<Vec<_>, _>>()?;
                    v.reverse();
                    v
                }
                Page::SinceRev(rev) => {
                    let mut s =
                        c.prepare(&format!("{COLS} WHERE agent_id=?1 AND rev>?2 ORDER BY idx"))?;
                    let rows = s.query_map(params![agent_id, sql_int(rev)], row_item)?;
                    rows.collect::<Result<Vec<_>, _>>()?
                }
            };
            Ok(rows)
        })
        .await
        .map_err(internal)?;
    rows.into_iter()
        .map(|(id, agent_id, idx, kind, data, done, created_at, rev)| {
            Ok(TimelineItem {
                id,
                agent_id,
                index: idx as u64,
                kind: serde_json::from_value::<TimelineKind>(Value::String(kind))
                    .map_err(internal)?,
                data: serde_json::from_str(&data).map_err(internal)?,
                done,
                created_at,
                rev: Some(rev as u64),
            })
        })
        .collect()
}

/// `(next index, last rev)` of an agent's timeline.
pub async fn positions(ctx: &Ctx, agent_id: &str) -> ApiResult<(u64, u64)> {
    let agent_id = agent_id.to_string();
    let (n, rev): (i64, i64) = ctx
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT COALESCE(MAX(idx) + 1, 0), COALESCE(MAX(rev), 0) FROM timeline_items WHERE agent_id=?1",
                [agent_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .await
        .map_err(internal)?;
    Ok((n as u64, rev as u64))
}

/// Items still marked streaming (after a crash), closed as they are. The
/// caller writes them.
pub async fn open_items_closed(ctx: &Ctx, agent_id: &str) -> ApiResult<Vec<TimelineItem>> {
    Ok(items(ctx, agent_id, Page::After(None, None))
        .await?
        .into_iter()
        .filter(|i| !i.done)
        .map(|i| TimelineItem { done: true, ..i })
        .collect())
}
