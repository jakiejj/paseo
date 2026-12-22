//! `forge_pr_state`: the last pull request state seen per workspace, so the
//! change-request watch can tell an open-to-merged transition across restarts.

use paseo_core::db::Migrations;
use paseo_core::ids::now_ms;
use paseo_core::{ApiResult, Ctx, internal};
use rusqlite::{Connection, OptionalExtension, params};

use crate::model::PrState;

/// This crate's tables (W2): `forge_pr_state` and
/// `forge_change_request_watches`. Append steps; never edit a released
/// one.
pub static MIGRATIONS: Migrations = Migrations {
    owner: "forge",
    steps: &[
        // 1: the v3.0 baseline.
        baseline,
        // 2: change-request watches (`watches`).
        change_request_watches,
    ],
};

pub fn init_schema(ctx: &Ctx) -> anyhow::Result<()> {
    ctx.db.migrate(&[&MIGRATIONS])
}

fn baseline(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS forge_pr_state (
            workspace_id TEXT PRIMARY KEY,
            number INTEGER NOT NULL,
            state TEXT NOT NULL,
            head_sha TEXT,
            checked_at INTEGER NOT NULL);",
    )?;
    Ok(())
}

fn change_request_watches(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS forge_change_request_watches (
            position INTEGER PRIMARY KEY,
            url TEXT NOT NULL,
            record TEXT NOT NULL);",
    )?;
    Ok(())
}

/// Record the state seen now; returns the state recorded before for the same
/// PR number (a different PR on the branch starts over).
pub async fn swap(
    ctx: &Ctx,
    workspace_id: &str,
    number: u64,
    state: PrState,
    head_sha: Option<&str>,
) -> ApiResult<Option<PrState>> {
    let (ws, head) = (workspace_id.to_string(), head_sha.map(str::to_string));
    let number = number as i64;
    ctx.db
        .call(move |c| {
            let tx = c.transaction()?;
            let prev: Option<(i64, String)> = tx
                .query_row(
                    "SELECT number, state FROM forge_pr_state WHERE workspace_id=?1",
                    [&ws],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            tx.execute(
                "INSERT INTO forge_pr_state (workspace_id, number, state, head_sha, checked_at)
                 VALUES (?1,?2,?3,?4,?5)
                 ON CONFLICT(workspace_id) DO UPDATE SET number=?2, state=?3, head_sha=?4, checked_at=?5",
                params![ws, number, state.as_str(), head, now_ms()],
            )?;
            tx.commit()?;
            Ok(prev
                .filter(|(n, _)| *n == number)
                .and_then(|(_, s)| PrState::parse(&s)))
        })
        .await
        .map_err(internal)
}

pub async fn forget(ctx: &Ctx, workspace_id: &str) -> ApiResult<()> {
    let ws = workspace_id.to_string();
    ctx.db
        .call(move |c| {
            c.execute("DELETE FROM forge_pr_state WHERE workspace_id=?1", [&ws])?;
            Ok(())
        })
        .await
        .map_err(internal)
}
