pub mod cutover;
#[cfg(test)]
mod cutover_fixture;
pub mod streamed;

use std::collections::BTreeMap;

use paseo_core::db::Migrations;
use paseo_core::{ApiResult, Ctx, internal};
use paseo_protocol::types::{Agent, TimelineItem, TimelineKind, ToolPolicy};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

pub static MIGRATIONS: Migrations = Migrations {
    owner: "agents",
    steps: &[
        baseline,
        durable_prompt_queue,
        agent_instructions,
        agent_commands,
        timeline_retirements,
        agent_last_turn,
        rewind_undo,
        resume_metadata,
        crate::profiles::init_preferences,
        agent_accounts,
        crate::subscriptions::init_schema,
        agent_tool_policy,
        subagent_archives,
        crate::subscriptions::init_delivery_schema,
        agent_list_index,
    ],
};

pub fn init_schema(ctx: &Ctx) -> anyhow::Result<()> {
    ctx.db.migrate(&[&MIGRATIONS])?;
    ctx.db.with(|c| {
        let tx = c.transaction()?;
        streamed::prepare(&tx)?;
        crate::search::index_finished_replies(&tx)?;
        tx.commit()?;
        Ok(())
    })
}

fn baseline(c: &Connection) -> anyhow::Result<()> {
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
    c.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS agents_create_op ON agents(create_op);
         CREATE INDEX IF NOT EXISTS timeline_items_rev ON timeline_items(agent_id, rev);",
    )?;
    crate::search::init_schema(c)?;
    crate::profiles::init_schema(c)?;
    crate::external_sessions::init_schema(c)?;
    crate::seed::init_schema(c)?;
    paseo_provider::procs::init_schema(c)?;
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS npx_bins (spec TEXT PRIMARY KEY, json TEXT NOT NULL);",
    )?;
    crate::providers::init_schema(c)?;
    Ok(())
}

fn durable_prompt_queue(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch("ALTER TABLE agents ADD COLUMN prompt_queue TEXT NOT NULL DEFAULT '[]';")?;
    Ok(())
}

fn agent_instructions(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch("ALTER TABLE agents ADD COLUMN system_prompt TEXT;")?;
    Ok(())
}

fn agent_commands(c: &Connection) -> anyhow::Result<()> {
    crate::commands::init_schema(c)
}

fn rewind_undo(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "ALTER TABLE timeline_retirements ADD COLUMN prior_session_id TEXT;
         ALTER TABLE timeline_retirements ADD COLUMN native INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE timeline_retirements ADD COLUMN marker_id TEXT;
         ALTER TABLE timeline_retirements ADD COLUMN marker_rev INTEGER;
         ALTER TABLE timeline_retirements ADD COLUMN child_ids TEXT NOT NULL DEFAULT '[]';
         ALTER TABLE timeline_retirements ADD COLUMN undone_at INTEGER;",
    )?;
    Ok(())
}

fn timeline_retirements(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "ALTER TABLE timeline_items ADD COLUMN retired_by INTEGER;
         CREATE TABLE IF NOT EXISTS timeline_retirements (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            agent_id TEXT NOT NULL,
            -- Rows with a rev above this left the conversation.
            after_rev INTEGER NOT NULL,
            -- JSON array of the retired item ids, oldest first.
            item_ids TEXT NOT NULL,
            created_at INTEGER NOT NULL);",
    )?;
    Ok(())
}

fn resume_metadata(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch("ALTER TABLE agents ADD COLUMN resume_metadata TEXT;")?;
    Ok(())
}

fn subagent_archives(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch("ALTER TABLE agents ADD COLUMN subagent_archives TEXT NOT NULL DEFAULT '{}';")?;
    Ok(())
}

fn agent_list_index(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE INDEX agents_list ON agents(created_at, workspace_id, archived, json);",
    )?;
    Ok(())
}

/// `agents.account_id`: the account of whoever started the agent, which
/// bounds its token's grants (docs/rs-accounts.md, "Agents"). Null on agents
/// from before it, which act for the owner (`COMPAT(agent-token-account)`).
fn agent_accounts(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch("ALTER TABLE agents ADD COLUMN account_id TEXT;")?;
    Ok(())
}

fn agent_tool_policy(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch("ALTER TABLE agents ADD COLUMN tool_policy TEXT;")?;
    Ok(())
}

pub async fn agent_tool_policy_of(ctx: &Ctx, id: &str) -> ApiResult<Option<ToolPolicy>> {
    let id = id.to_string();
    let json: Option<Option<String>> = ctx
        .db
        .call(move |c| {
            Ok(
                c.query_row("SELECT tool_policy FROM agents WHERE id=?1", [id], |r| {
                    r.get(0)
                })
                .optional()?,
            )
        })
        .await
        .map_err(internal)?;
    json.flatten()
        .map(|j| serde_json::from_str(&j).map_err(internal))
        .transpose()
}

pub async fn agent_account(ctx: &Ctx, id: &str) -> ApiResult<Option<String>> {
    let id = id.to_string();
    let account: Option<Option<String>> = ctx
        .db
        .call(move |c| {
            Ok(
                c.query_row("SELECT account_id FROM agents WHERE id=?1", [id], |r| {
                    r.get(0)
                })
                .optional()?,
            )
        })
        .await
        .map_err(internal)?;
    Ok(account.flatten())
}

pub async fn agents_of_account(
    ctx: &Ctx,
    account_id: &str,
) -> ApiResult<std::collections::HashSet<String>> {
    let id = account_id.to_string();
    ctx.db
        .call(move |c| {
            Ok(c.prepare("SELECT id FROM agents WHERE account_id=?1")?
                .query_map([id], |r| r.get::<_, String>(0))?
                .collect::<Result<_, _>>()?)
        })
        .await
        .map_err(internal)
}

fn agent_last_turn(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "UPDATE agents SET json = json_set(json, '$.last_turn_at', (
            SELECT MAX(t.created_at) FROM timeline_items t
            WHERE t.agent_id = agents.id AND t.kind IN ('user_message', 'turn_end')
              AND t.retired_by IS NULL))
         WHERE json_extract(json, '$.last_turn_at') IS NULL
           AND EXISTS (SELECT 1 FROM timeline_items t
                       WHERE t.agent_id = agents.id AND t.kind IN ('user_message', 'turn_end')
                         AND t.retired_by IS NULL);",
    )?;
    Ok(())
}

pub(crate) fn set_queue(c: &Connection, id: &str, queue: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        c.execute(
            "UPDATE agents SET prompt_queue=?2 WHERE id=?1",
            params![id, queue]
        )? == 1,
        "agent no longer exists"
    );
    Ok(())
}

pub(crate) async fn user_message_shown(ctx: &Ctx, agent_id: &str, prompt: &str) -> ApiResult<bool> {
    let (agent_id, prompt) = (agent_id.to_string(), prompt.to_string());
    ctx.db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM timeline_items WHERE agent_id=?1
                   AND kind='user_message' AND retired_by IS NULL
                   AND json_extract(data, '$.prompt')=?2)",
                [agent_id, prompt],
                |r| r.get(0),
            )?)
        })
        .await
        .map_err(internal)
}

pub(crate) async fn save_queue(
    ctx: &Ctx,
    id: &str,
    queue: String,
    op: Option<(&str, &super::runtime::PromptReceipt)>,
) -> ApiResult<()> {
    let id = id.to_string();
    let op = op
        .map(|(key, result)| {
            Ok::<_, serde_json::Error>((key.to_string(), serde_json::to_string(result)?))
        })
        .transpose()
        .map_err(internal)?;
    ctx.db
        .call(move |c| {
            let tx = c.transaction()?;
            set_queue(&tx, &id, &queue)?;
            if let Some((key, result)) = op {
                write_prompt_op(&tx, &id, &key, &result)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
        .map_err(internal)
}

fn enum_str<T: serde::Serialize>(v: T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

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

pub fn set_create_op(c: &Connection, id: &str, op: &str) -> anyhow::Result<()> {
    c.execute(
        "UPDATE agents SET create_op=?2 WHERE id=?1",
        params![id, op],
    )?;
    Ok(())
}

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

const PROMPT_OP_TTL_MS: i64 = 7 * 24 * 3600 * 1000;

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

pub(crate) fn write_prompt_op(
    c: &Connection,
    agent_id: &str,
    op: &str,
    result: &str,
) -> anyhow::Result<()> {
    let now = paseo_core::ids::now_ms();
    c.execute(
        "DELETE FROM prompt_ops WHERE created_at < ?1",
        [now - PROMPT_OP_TTL_MS],
    )?;
    c.execute(
        "INSERT OR REPLACE INTO prompt_ops (agent_id, op, result, created_at) VALUES (?1,?2,?3,?4)",
        params![agent_id, op, result, now],
    )?;
    Ok(())
}

pub type Options = BTreeMap<String, String>;

pub struct Loaded {
    pub agent: Agent,
    pub auto_title: bool,
    pub options: Options,
    pub config_options: Value,
    pub prompt_queue: String,
    pub system_prompt: Option<String>,
    pub tool_policy: Option<ToolPolicy>,
}

pub async fn load_agent(ctx: &Ctx, id: &str) -> ApiResult<Option<Loaded>> {
    let id = id.to_string();
    type Row = (
        String,
        bool,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> = ctx
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT json, auto_title, options, config_options, prompt_queue, system_prompt, tool_policy FROM agents WHERE id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )
            .optional()?)
        })
        .await
        .map_err(internal)?;
    row.map(
        |(j, auto_title, o, co, prompt_queue, system_prompt, tool_policy)| {
            Ok(Loaded {
                tool_policy: tool_policy
                    .map(|j| serde_json::from_str(&j))
                    .transpose()
                    .map_err(internal)?,
                agent: serde_json::from_str(&j).map_err(internal)?,
                auto_title,
                options: serde_json::from_str(&o).unwrap_or_default(),
                config_options: serde_json::from_str(&co).unwrap_or_default(),
                prompt_queue,
                system_prompt,
            })
        },
    )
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

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ResumeMetadata {
    pub provider: String,
    pub session_id: String,
    pub metadata: Value,
}

pub async fn save_resume_metadata(ctx: &Ctx, id: &str, meta: &ResumeMetadata) -> ApiResult<()> {
    let (id, json) = (
        id.to_string(),
        serde_json::to_string(meta).map_err(internal)?,
    );
    ctx.db
        .call(move |c| {
            c.execute(
                "UPDATE agents SET resume_metadata=?2 WHERE id=?1",
                params![id, json],
            )?;
            Ok(())
        })
        .await
        .map_err(internal)
}

pub(crate) async fn previous_sessions(ctx: &Ctx, id: &str) -> ApiResult<Vec<(String, String)>> {
    let id = id.to_owned();
    ctx.db
        .call(move |c| {
            let mut query = c.prepare(
                "SELECT json_extract(data, '$.provider_switch.from_provider'),
                    json_extract(data, '$.provider_switch.from_session_id')
             FROM timeline_items WHERE agent_id=?1 AND kind='system'
               AND json_type(data, '$.provider_switch.from_session_id')='text'
               AND json_type(data, '$.provider_switch.from_provider')='text'
             ORDER BY idx",
            )?;
            let rows = query.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .map_err(internal)
}

pub async fn resume_metadata_for(
    ctx: &Ctx,
    id: &str,
    provider: &str,
    session_id: &str,
) -> ApiResult<Option<Value>> {
    let id = id.to_string();
    let json: Option<Option<String>> = ctx
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT resume_metadata FROM agents WHERE id=?1",
                [id],
                |r| r.get(0),
            )
            .optional()?)
        })
        .await
        .map_err(internal)?;
    Ok(json
        .flatten()
        .and_then(|j| serde_json::from_str::<ResumeMetadata>(&j).ok())
        .filter(|m| m.provider == provider && m.session_id == session_id)
        .map(|m| m.metadata))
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

pub async fn directory(ctx: &Ctx) -> ApiResult<Vec<(Agent, Value)>> {
    ctx.db
        .call(|c| {
            let mut s = c.prepare("SELECT json,config_options FROM agents ORDER BY created_at")?;
            let rows = s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            rows.map(|row| {
                let (agent, config) = row?;
                Ok((
                    serde_json::from_str(&agent)?,
                    serde_json::from_str(&config)?,
                ))
            })
            .collect()
        })
        .await
        .map_err(internal)
}

const LIST_AGENTS: &str = "SELECT json FROM agents WHERE (?1 IS NULL OR workspace_id=?1) AND (?2 IS NULL OR archived=?2) ORDER BY created_at";

pub async fn list_agents(
    ctx: &Ctx,
    workspace_id: Option<String>,
    archived: Option<bool>,
) -> ApiResult<Vec<Agent>> {
    let rows: Vec<String> = ctx
        .db
        .call(move |c| {
            let mut s = c.prepare(LIST_AGENTS)?;
            let rows = s.query_map(params![workspace_id, archived], |r| r.get(0))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .map_err(internal)?;
    rows.iter()
        .map(|j| serde_json::from_str(j).map_err(internal))
        .collect()
}

pub async fn recovery_candidates(ctx: &Ctx) -> ApiResult<Vec<(Agent, bool)>> {
    let rows: Vec<(String, bool)> = ctx
        .db
        .call(|c| {
            let mut stmt = c.prepare(
                "SELECT json, status IN ('starting', 'running', 'blocked') AS interrupted
             FROM agents WHERE archived=0 AND (interrupted OR prompt_queue <> '[]')
             ORDER BY created_at",
            )?;
            Ok(stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?)
        })
        .await
        .map_err(internal)?;
    rows.into_iter()
        .map(|(json, interrupted)| {
            Ok((serde_json::from_str(&json).map_err(internal)?, interrupted))
        })
        .collect()
}

pub async fn open_permission_agents(ctx: &Ctx) -> ApiResult<Vec<String>> {
    let kind = enum_str(TimelineKind::Permission);
    ctx.db
        .call(move |c| {
            let mut stmt =
                c.prepare("SELECT DISTINCT agent_id FROM timeline_items WHERE kind=?1 AND done=0")?;
            Ok(stmt
                .query_map([kind], |r| r.get(0))?
                .collect::<Result<_, _>>()?)
        })
        .await
        .map_err(internal)
}

pub fn delete_agent(c: &Connection, id: &str) -> anyhow::Result<()> {
    streamed::delete_agent(c, id)?;
    c.execute("DELETE FROM timeline_items WHERE agent_id=?1", [id])?;
    c.execute("DELETE FROM timeline_retirements WHERE agent_id=?1", [id])?;
    c.execute("DELETE FROM prompt_ops WHERE agent_id=?1", [id])?;
    c.execute("DELETE FROM external_sessions WHERE agent_id=?1", [id])?;
    c.execute("DELETE FROM agent_seeds WHERE agent_id=?1", [id])?;
    crate::commands::delete(c, id)?;
    c.execute("DELETE FROM agents WHERE id=?1", [id])?;
    Ok(())
}

pub fn save_items(c: &Connection, rows: &[TimelineItem]) -> anyhow::Result<()> {
    let mut save = c.prepare_cached(
        "INSERT INTO timeline_items (id, agent_id, idx, kind, data, done, created_at, rev) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
         ON CONFLICT(id) DO UPDATE SET data=excluded.data, done=excluded.done, rev=excluded.rev",
    )?;
    for i in rows {
        save.execute(params![
            i.id,
            i.agent_id,
            i.index as i64,
            enum_str(i.kind),
            i.data.to_string(),
            i.done,
            i.created_at,
            i.rev.unwrap_or(0) as i64
        ])?;
        streamed::forget(c, &i.id)?;
    }
    Ok(())
}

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

fn join_open_text(c: &Connection, rows: &mut [RawRow]) -> anyhow::Result<()> {
    for (id, _, _, _, data, done, _, _) in rows {
        let rest = if *done {
            String::new()
        } else {
            streamed::read(c, id)?
        };
        if !rest.is_empty() {
            let mut full = serde_json::from_str(data)?;
            streamed::join(&mut full, &rest);
            *data = full.to_string();
        }
    }
    Ok(())
}

#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct TimelinePage {
    /// Oldest first.
    pub items: Vec<TimelineItem>,
    /// Older items exist: ask again with `before` = the first item's index.
    pub has_more: bool,
}

#[derive(Debug, Clone, Copy)]
pub enum Page {
    After(Option<u64>, Option<u64>),
    Before {
        before: Option<u64>,
        limit: u64,
        probe: bool,
    },
    SinceRev(u64),
}

const COLS: &str =
    "SELECT id, agent_id, idx, kind, data, done, created_at, rev FROM timeline_items";

fn sql_int(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

pub async fn items(ctx: &Ctx, agent_id: &str, page: Page) -> ApiResult<Vec<TimelineItem>> {
    Ok(read_page(ctx, agent_id, page).await?.items)
}

pub async fn read_page(ctx: &Ctx, agent_id: &str, page: Page) -> ApiResult<TimelinePage> {
    let agent_id = agent_id.to_string();
    let (rows, has_more) = ctx
        .db
        .call(move |c| {
            let mut has_more = false;
            let mut rows = match page {
                Page::After(after, limit) => {
                    let after = after.map_or(-1, sql_int);
                    let limit = limit.map_or(-1, sql_int);
                    let mut s = c.prepare_cached(&format!(
                        "{COLS} WHERE retired_by IS NULL AND agent_id=?1 AND idx>?2 ORDER BY idx LIMIT ?3"
                    ))?;
                    let rows = s.query_map(params![agent_id, after, limit], row_item)?;
                    rows.collect::<Result<Vec<_>, _>>()?
                }
                Page::Before { before, limit, probe } => {
                    let before = before.map_or(i64::MAX, sql_int);
                    let mut s = c.prepare_cached(&format!(
                        "{COLS} WHERE retired_by IS NULL AND agent_id=?1 AND idx<?2 ORDER BY idx DESC LIMIT ?3"
                    ))?;
                    let n = limit.saturating_add(u64::from(probe));
                    let mut rows = s.query(params![agent_id, before, sql_int(n)])?;
                    let mut v = Vec::new();
                    while let Some(row) = rows.next()? {
                        if v.len() as u64 == limit {
                            has_more = true;
                            break;
                        }
                        v.push(row_item(row)?);
                    }
                    v.reverse();
                    v
                }
                Page::SinceRev(rev) => {
                    let mut s =
                        c.prepare_cached(&format!("{COLS} WHERE retired_by IS NULL AND agent_id=?1 AND rev>?2 ORDER BY idx"))?;
                    let rows = s.query_map(params![agent_id, sql_int(rev)], row_item)?;
                    rows.collect::<Result<Vec<_>, _>>()?
                }
            };
            join_open_text(c, &mut rows)?;
            Ok((rows, has_more))
        })
        .await
        .map_err(internal)?;
    let items = rows
        .into_iter()
        .map(decode_item)
        .collect::<ApiResult<Vec<_>>>()?;
    Ok(TimelinePage { items, has_more })
}

fn decode_item(
    (id, agent_id, idx, kind, data, done, created_at, rev): RawRow,
) -> ApiResult<TimelineItem> {
    Ok(TimelineItem {
        id,
        agent_id,
        index: idx as u64,
        kind: serde_json::from_value::<TimelineKind>(Value::String(kind)).map_err(internal)?,
        data: serde_json::from_str(&data).map_err(internal)?,
        done,
        created_at,
        rev: Some(rev as u64),
    })
}

async fn items_where(
    ctx: &Ctx,
    agent_id: &str,
    filter: &'static str,
) -> ApiResult<Vec<TimelineItem>> {
    let agent_id = agent_id.to_string();
    ctx.db
        .call(move |c| {
            let mut s = c.prepare_cached(&format!(
                "{COLS} WHERE retired_by IS NULL AND agent_id=?1 AND {filter}"
            ))?;
            let rows = s.query_map(params![agent_id], row_item)?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .map_err(internal)?
        .into_iter()
        .map(decode_item)
        .collect()
}

pub async fn first_user_message(ctx: &Ctx, agent_id: &str) -> ApiResult<Option<TimelineItem>> {
    let found = items_where(ctx, agent_id, "kind='user_message' ORDER BY idx LIMIT 1").await?;
    Ok(found.into_iter().next())
}

pub async fn item(ctx: &Ctx, agent_id: &str, item_id: &str) -> ApiResult<Option<TimelineItem>> {
    let (agent_id, item_id) = (agent_id.to_string(), item_id.to_string());
    let row = ctx
        .db
        .call(move |c| {
            let mut s = c.prepare(&format!(
                "{COLS} WHERE retired_by IS NULL AND agent_id=?1 AND id=?2"
            ))?;
            let rows = s.query_map(params![agent_id, item_id], row_item)?;
            let mut rows = rows.collect::<Result<Vec<_>, _>>()?;
            join_open_text(c, &mut rows)?;
            Ok(rows.pop())
        })
        .await
        .map_err(internal)?;
    row.map(decode_item).transpose()
}

#[derive(Debug, Clone, Default)]
pub struct Retired {
    pub id: i64,
    pub items: Vec<String>,
    pub first_created_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct RewindRecord {
    pub id: i64,
    pub items: Vec<String>,
    pub prior_session: Option<String>,
    pub marker_id: String,
    pub marker_rev: u64,
    pub children: Vec<String>,
}

pub async fn note_rewind(
    ctx: &Ctx,
    retirement: i64,
    prior_session: Option<String>,
    native: bool,
    marker_id: &str,
    marker_rev: u64,
) -> ApiResult<()> {
    let marker_id = marker_id.to_string();
    ctx.db
        .call(move |c| {
            c.execute(
                "UPDATE timeline_retirements SET prior_session_id=?2, native=?3, marker_id=?4, marker_rev=?5 WHERE id=?1",
                params![retirement, prior_session, native, marker_id, sql_int(marker_rev)],
            )?;
            Ok(())
        })
        .await
        .map_err(internal)
}

pub async fn note_children(ctx: &Ctx, retirement: i64, children: &[String]) -> ApiResult<()> {
    let json = serde_json::to_string(children).map_err(internal)?;
    ctx.db
        .call(move |c| {
            c.execute(
                "UPDATE timeline_retirements SET child_ids=?2 WHERE id=?1",
                params![retirement, json],
            )?;
            Ok(())
        })
        .await
        .map_err(internal)
}

pub async fn latest_rewind(ctx: &Ctx, agent_id: &str) -> ApiResult<Option<RewindRecord>> {
    let agent_id = agent_id.to_string();
    let row = ctx
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT id, item_ids, prior_session_id, marker_id, marker_rev, child_ids, undone_at
                 FROM timeline_retirements WHERE agent_id=?1 AND marker_id IS NOT NULL
                 ORDER BY id DESC LIMIT 1",
                [agent_id],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<i64>>(6)?,
                    ))
                },
            )
            .optional()?)
        })
        .await
        .map_err(internal)?;
    let Some((id, items, prior_session, marker_id, marker_rev, children, undone)) = row else {
        return Ok(None);
    };
    if undone.is_some() {
        return Ok(None);
    }
    Ok(Some(RewindRecord {
        id,
        items: serde_json::from_str(&items).map_err(internal)?,
        prior_session,
        marker_id,
        marker_rev: marker_rev as u64,
        children: serde_json::from_str(&children).map_err(internal)?,
    }))
}

pub async fn active_after(ctx: &Ctx, agent_id: &str, rev: u64) -> ApiResult<bool> {
    let (id, rev) = (agent_id.to_string(), sql_int(rev));
    ctx.db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM timeline_items WHERE retired_by IS NULL AND agent_id=?1 AND rev>?2)",
                params![id, rev],
                |r| r.get(0),
            )?)
        })
        .await
        .map_err(internal)
}

pub async fn undo_retirement(ctx: &Ctx, agent_id: &str, rw: &RewindRecord) -> ApiResult<()> {
    let (agent_id, rid, marker) = (agent_id.to_string(), rw.id, rw.marker_id.clone());
    let now = paseo_core::ids::now_ms();
    ctx.changes
        .write(move |tx| {
            tx.execute(
                "UPDATE timeline_items SET retired_by=NULL WHERE retired_by=?1 AND id<>?2",
                params![rid, marker],
            )?;
            tx.execute(
                "UPDATE timeline_items SET retired_by=?1 WHERE id=?2 AND retired_by IS NULL",
                params![rid, marker],
            )?;
            tx.execute(
                "UPDATE timeline_retirements SET undone_at=?2 WHERE id=?1",
                params![rid, now],
            )?;
            tx.emit(
                crate::runtime::TIMELINE_TOPIC,
                &agent_id,
                paseo_protocol::CollectionDelta::remove(marker.as_str()),
            )?;
            Ok(())
        })
        .await
        .map_err(internal)
}

pub async fn kept_at_or_before(ctx: &Ctx, agent_id: &str, rev: u64) -> ApiResult<bool> {
    let (id, rev) = (agent_id.to_string(), sql_int(rev));
    ctx.db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM timeline_items WHERE retired_by IS NULL AND agent_id=?1 AND rev<=?2)",
                params![id, rev],
                |r| r.get(0),
            )?)
        })
        .await
        .map_err(internal)
}

pub async fn retire_after(ctx: &Ctx, agent_id: &str, after_rev: u64) -> ApiResult<Retired> {
    let (id, after) = (agent_id.to_string(), sql_int(after_rev));
    if !kept_at_or_before(ctx, agent_id, after_rev).await? {
        return Err(paseo_core::ApiError::bad_request(format!(
            "agent {agent_id} has no timeline items at or before rev {after_rev}"
        )));
    }
    let now = paseo_core::ids::now_ms();
    ctx.changes
        .write(move |tx| {
            let rows: Vec<(String, i64)> = {
                let mut s = tx.prepare(
                    "SELECT id, created_at FROM timeline_items WHERE retired_by IS NULL AND agent_id=?1 AND rev>?2 ORDER BY idx",
                )?;
                s.query_map(params![id, after], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<_, _>>()?
            };
            let ids: Vec<String> = rows.iter().map(|(item, _)| item.clone()).collect();
            tx.execute(
                "INSERT INTO timeline_retirements (agent_id, after_rev, item_ids, created_at) VALUES (?1,?2,?3,?4)",
                params![id, after, serde_json::to_string(&ids)?, now],
            )?;
            let retirement = tx.last_insert_rowid();
            tx.execute(
                "UPDATE timeline_items SET retired_by=?1 WHERE retired_by IS NULL AND agent_id=?2 AND rev>?3",
                params![retirement, id, after],
            )?;
            for item in &ids {
                tx.emit(
                    crate::runtime::TIMELINE_TOPIC,
                    &id,
                    paseo_protocol::CollectionDelta::remove(item.as_str()),
                )?;
            }
            Ok(Retired {
                id: retirement,
                first_created_at: rows.first().map(|(_, at)| *at),
                items: ids,
            })
        })
        .await
        .map_err(internal)
}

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

pub async fn open_items_closed(ctx: &Ctx, agent_id: &str) -> ApiResult<Vec<TimelineItem>> {
    Ok(items_where(ctx, agent_id, "done=0 ORDER BY idx")
        .await?
        .into_iter()
        .map(|mut item| {
            if item.kind == TimelineKind::Permission && item.data["answer"].is_null() {
                item.data["answer"] = serde_json::json!("cancelled");
            }
            item.done = true;
            item
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_agents_reads_only_the_index() -> anyhow::Result<()> {
        let c = Connection::open_in_memory()?;
        c.execute_batch(
            "CREATE TABLE agents (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL,
                archived INTEGER NOT NULL, json TEXT NOT NULL, config_options TEXT NOT NULL,
                created_at INTEGER NOT NULL);
             INSERT INTO agents VALUES ('late', 'w1', 0, 'late', 'big', 3);
             INSERT INTO agents VALUES ('first', 'w1', 1, 'first', 'big', 1);
             INSERT INTO agents VALUES ('other', 'w2', 0, 'other', 'big', 2);",
        )?;
        agent_list_index(&c)?;
        let plan: Vec<String> = c
            .prepare(&format!("EXPLAIN QUERY PLAN {LIST_AGENTS}"))?
            .query_map(params![None::<String>, None::<bool>], |r| r.get("detail"))?
            .collect::<Result<_, _>>()?;
        assert_eq!(plan, ["SCAN agents USING COVERING INDEX agents_list"]);
        let list =
            |workspace: Option<&str>, archived: Option<bool>| -> anyhow::Result<Vec<String>> {
                Ok(c.prepare(LIST_AGENTS)?
                    .query_map(params![workspace, archived], |r| r.get(0))?
                    .collect::<Result<_, _>>()?)
            };
        assert_eq!(list(None, None)?, ["first", "other", "late"]);
        assert_eq!(list(Some("w1"), None)?, ["first", "late"]);
        assert_eq!(list(None, Some(false))?, ["other", "late"]);
        Ok(())
    }

    #[test]
    fn backfill_takes_the_newest_turn_row_and_leaves_turnless_agents_null() -> anyhow::Result<()> {
        let c = Connection::open_in_memory()?;
        c.execute_batch(
            "CREATE TABLE agents (id TEXT PRIMARY KEY, json TEXT NOT NULL);
             CREATE TABLE timeline_items (agent_id TEXT NOT NULL, kind TEXT NOT NULL, created_at INTEGER NOT NULL, retired_by INTEGER);
             INSERT INTO agents VALUES ('ran', '{\"id\":\"ran\",\"updated_at\":900}');
             INSERT INTO agents VALUES ('idle', '{\"id\":\"idle\",\"updated_at\":900}');
             INSERT INTO agents VALUES ('stamped', '{\"id\":\"stamped\",\"last_turn_at\":5}');
             INSERT INTO timeline_items VALUES ('ran', 'user_message', 100, NULL);
             INSERT INTO timeline_items VALUES ('ran', 'turn_end', 250, NULL);
             INSERT INTO timeline_items VALUES ('ran', 'assistant_message', 400, NULL);
             INSERT INTO timeline_items VALUES ('ran', 'turn_end', 700, 3);
             INSERT INTO timeline_items VALUES ('stamped', 'turn_end', 999, NULL);",
        )?;
        agent_last_turn(&c)?;
        let stamp = |id: &str| -> anyhow::Result<Option<i64>> {
            let json: String =
                c.query_row("SELECT json FROM agents WHERE id=?1", [id], |r| r.get(0))?;
            let v: Value = serde_json::from_str(&json)?;
            Ok(v.get("last_turn_at").and_then(Value::as_i64))
        };
        assert_eq!(stamp("ran")?, Some(250));
        assert_eq!(stamp("idle")?, None);
        assert_eq!(stamp("stamped")?, Some(5));
        Ok(())
    }
}
