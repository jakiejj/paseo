//! Attention (D5): one table for "something wants you". Feeds the app badge,
//! notifications and the CLI. Topic `attention` is a collection keyed by id.

use paseo_protocol::types::{Attention, AttentionKind, AttentionReason};
use rusqlite::params;
use rusqlite::types::Type;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ids::{new_id, now_ms};
use crate::registry::{Empty, MethodOpts, Registry};
use crate::{ApiResult, Ctx, internal};

pub const TOPIC: &str = "attention";

pub(crate) fn init_schema(ctx: &Ctx) -> anyhow::Result<()> {
    ctx.db.with(|c| {
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS attention (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                target TEXT NOT NULL,
                workspace_id TEXT NOT NULL,
                title TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                UNIQUE(kind, target));",
        )?;
        // Added after the first release of the table.
        let has_reason = c
            .prepare("SELECT 1 FROM pragma_table_info('attention') WHERE name='reason'")?
            .exists([])?;
        if !has_reason {
            c.execute_batch("ALTER TABLE attention ADD COLUMN reason TEXT;")?;
        }
        Ok(())
    })
}

fn kind_str(k: AttentionKind) -> String {
    serde_json::to_value(k)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

fn reason_str(r: Option<AttentionReason>) -> Option<String> {
    r.and_then(|r| serde_json::to_value(r).ok())
        .and_then(|v| v.as_str().map(String::from))
}

/// Raise (or refresh) an attention item. One per `(kind, target)`.
pub async fn raise(
    ctx: &Ctx,
    kind: AttentionKind,
    target: &str,
    workspace_id: &str,
    title: &str,
) -> ApiResult<Attention> {
    raise_with_reason(ctx, kind, target, workspace_id, title, None).await
}

/// [`raise`] with a reason (`terminal_waiting`: finished or needs input).
pub async fn raise_with_reason(
    ctx: &Ctx,
    kind: AttentionKind,
    target: &str,
    workspace_id: &str,
    title: &str,
    reason: Option<AttentionReason>,
) -> ApiResult<Attention> {
    let a = Attention {
        id: new_id("att"),
        kind,
        target: target.into(),
        workspace_id: workspace_id.into(),
        title: title.into(),
        created_at: now_ms(),
        reason,
    };
    let row = a.clone();
    let (a, item): (Attention, Value) = ctx
        .changes
        .write(move |tx| {
            tx.execute(
                "INSERT INTO attention (id, kind, target, workspace_id, title, created_at, reason) VALUES (?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(kind, target) DO UPDATE SET title=excluded.title, created_at=excluded.created_at, reason=excluded.reason",
                params![row.id, kind_str(row.kind), row.target, row.workspace_id, row.title, row.created_at, reason_str(row.reason)],
            )?;
            let id: String = tx.query_row(
                "SELECT id FROM attention WHERE kind=?1 AND target=?2",
                params![kind_str(row.kind), row.target],
                |r| r.get(0),
            )?;
            let a = Attention { id, ..row };
            tx.upsert(TOPIC, &a)?;
            let item = serde_json::to_value(&a)?;
            Ok((a, item))
        })
        .await
        .map_err(internal)?;
    ctx.events.emit("attention.raised", item);
    Ok(a)
}

/// Clear attention items by id, or every item for a target (optionally one kind).
pub async fn clear(
    ctx: &Ctx,
    id: Option<String>,
    target: Option<String>,
    kind: Option<AttentionKind>,
) -> ApiResult<usize> {
    let kind = kind.map(kind_str);
    let ids: Vec<String> = ctx
        .changes
        .write(move |tx| {
            let ids = {
                let mut s = tx.prepare(
                    "SELECT id FROM attention WHERE (?1 IS NULL OR id=?1) AND (?2 IS NULL OR target=?2) AND (?3 IS NULL OR kind=?3)",
                )?;
                s.query_map(params![id, target, kind], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?
            };
            for id in &ids {
                tx.execute("DELETE FROM attention WHERE id=?1", [id])?;
                tx.remove(TOPIC, id)?;
            }
            Ok(ids)
        })
        .await
        .map_err(internal)?;
    Ok(ids.len())
}

pub async fn list(ctx: &Ctx) -> ApiResult<Vec<Attention>> {
    ctx.db
        .call(|c| {
            let mut s = c.prepare(
                "SELECT id, kind, target, workspace_id, title, created_at, reason FROM attention ORDER BY created_at",
            )?;
            let rows = s.query_map([], |r| {
                let kind: String = r.get(1)?;
                Ok(Attention {
                    id: r.get(0)?,
                    kind: serde_json::from_value(Value::String(kind)).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(1, Type::Text, Box::new(e))
                    })?,
                    target: r.get(2)?,
                    workspace_id: r.get(3)?,
                    title: r.get(4)?,
                    created_at: r.get(5)?,
                    // An unknown reason reads as none.
                    reason: r
                        .get::<_, Option<String>>(6)?
                        .and_then(|r| serde_json::from_value(Value::String(r)).ok()),
                })
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .map_err(internal)
}

#[derive(Deserialize, JsonSchema, Default)]
struct ClearParams {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    kind: Option<AttentionKind>,
}

#[derive(Serialize, JsonSchema)]
struct ClearResult {
    /// How many items were cleared.
    cleared: usize,
}

pub(crate) fn register(reg: &mut Registry) {
    reg.method(
        "attention.list",
        MethodOpts::agent("List attention items on this host (agents: those in their scope)"),
        |req, _: Empty| async move {
            let mut out = list(&req.ctx).await?;
            req.ctx
                .retain_in_scope(&req.caller, &mut out, |a| &a.workspace_id)
                .await;
            Ok(out)
        },
    );
    reg.method(
        "attention.clear",
        MethodOpts::client("Clear attention items by id or target"),
        |req, p: ClearParams| async move {
            if p.id.is_none() && p.target.is_none() {
                return Err(crate::ApiError::bad_request("id or target required"));
            }
            let cleared = clear(&req.ctx, p.id, p.target, p.kind).await?;
            Ok(ClearResult { cleared })
        },
    );
    reg.topic::<Empty, _, _>(
        TOPIC,
        MethodOpts::client("Attention items: snapshot then upsert/remove deltas"),
        |req| async move {
            let ctx = req.ctx.clone();
            let snap =
                Box::pin(async move { serde_json::to_value(list(&ctx).await?).map_err(internal) });
            req.ctx
                .changes
                .subscribe(TOPIC, Some(""), req.from, snap)
                .await
        },
    );
}
