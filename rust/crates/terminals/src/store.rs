//! The `terminals` table (V6): what the daemon knows about a terminal that
//! its pty-holder does not (title, workspace, script, size), so a restarted
//! daemon can put the holder's terminals back as they were.

use paseo_core::Ctx;
use paseo_core::db::Migrations;
use paseo_core::protocol::types::Terminal;
use rusqlite::{Connection, params};

/// This crate's tables (W2): `terminals`. Append steps; never edit a released
/// one.
pub static MIGRATIONS: Migrations = Migrations {
    owner: "terminals",
    steps: &[
        // 1: the v3.0 baseline.
        baseline,
        // 2: the agent hooks' token (`PASEO_ACTIVITY_TOKEN`), so a restarted
        // daemon still accepts a held terminal's reports.
        activity_token,
        // 3: the account that opened the terminal, so revoking it stops the
        // terminal after a restart too.
        account,
    ],
};

pub fn init_schema(ctx: &Ctx) -> anyhow::Result<()> {
    ctx.db.migrate(&[&MIGRATIONS])
}

fn baseline(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS terminals (
            id TEXT PRIMARY KEY,
            workspace_id TEXT NOT NULL,
            -- Version of the pty-holder that owns the process.
            holder TEXT NOT NULL,
            -- The `Terminal` as last published, JSON.
            json TEXT NOT NULL,
            -- The title to fall back to while the title follows the
            -- program's; NULL once renamed (or named at create).
            auto_title TEXT,
            created_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS terminals_workspace ON terminals(workspace_id);",
    )?;
    Ok(())
}

fn activity_token(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch("ALTER TABLE terminals ADD COLUMN activity_token TEXT;")?;
    Ok(())
}

fn account(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch("ALTER TABLE terminals ADD COLUMN account_id TEXT;")?;
    Ok(())
}

pub struct Row {
    pub info: Terminal,
    pub holder: String,
    pub auto_title: Option<String>,
    /// NULL for a row saved before step 2.
    pub activity_token: Option<String>,
    /// The account that opened it ([`crate::manager::Spec::account`]).
    pub account: Option<String>,
}

fn save_with(
    c: &Connection,
    info: &Terminal,
    holder: &str,
    auto_title: Option<&str>,
    activity_token: &str,
    account: Option<&str>,
) -> rusqlite::Result<()> {
    let json = serde_json::to_string(info).unwrap_or_default();
    c.execute(
        "INSERT INTO terminals (id, workspace_id, holder, json, auto_title, created_at, activity_token, account_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(id) DO UPDATE SET json = excluded.json, auto_title = excluded.auto_title",
        params![
            info.id,
            info.workspace_id,
            holder,
            json,
            auto_title,
            info.created_at,
            activity_token,
            account
        ],
    )?;
    Ok(())
}

/// Insert or update a terminal's row.
pub async fn save(
    ctx: &Ctx,
    info: Terminal,
    holder: String,
    auto_title: Option<String>,
    activity_token: String,
    account: Option<String>,
) -> anyhow::Result<()> {
    ctx.db
        .call(move |c| {
            Ok(save_with(
                c,
                &info,
                &holder,
                auto_title.as_deref(),
                &activity_token,
                account.as_deref(),
            )?)
        })
        .await
}

pub async fn delete(ctx: &Ctx, id: String) -> anyhow::Result<()> {
    ctx.db
        .call(move |c| {
            c.execute("DELETE FROM terminals WHERE id = ?1", params![id])?;
            Ok(())
        })
        .await
}

/// Every row, oldest first. A row that no longer parses is dropped.
pub async fn load(ctx: &Ctx) -> anyhow::Result<Vec<Row>> {
    ctx.db
        .call(|c| {
            let mut st = c.prepare(
                "SELECT id, holder, json, auto_title, activity_token, account_id FROM terminals
                 ORDER BY created_at, id",
            )?;
            let rows = st
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut out = vec![];
            for (id, holder, json, auto_title, activity_token, account) in rows {
                match serde_json::from_str::<Terminal>(&json) {
                    Ok(info) => out.push(Row {
                        info,
                        holder,
                        auto_title,
                        activity_token,
                        account,
                    }),
                    Err(e) => {
                        tracing::warn!("terminal row {id}: {e}; dropping it");
                        c.execute("DELETE FROM terminals WHERE id = ?1", params![id])?;
                    }
                }
            }
            Ok(out)
        })
        .await
}
