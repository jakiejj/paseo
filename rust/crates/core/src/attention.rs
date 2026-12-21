//! Attention (D5): one table for "something wants you". Feeds the app badge,
//! notifications and the CLI. Topic `attention` is a collection keyed by id.
//!
//! The table is the daemon's. Terminals raise their items directly. The
//! agent runtime records its raises and clears as `agent.attention` agent
//! events ([`raise_for_agent`], [`clear_for_agent`]) and the daemon applies
//! them ([`start_projection`]), whether the runtime runs in-process or in the
//! agent session holder.

use paseo_protocol::types::{Attention, AttentionKind, AttentionReason};
use rusqlite::params;
use rusqlite::types::Type;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use serde_json::json;

use crate::Permission;
use crate::agent_api::{self, AgentEvent, Listener};
use crate::ids::{new_id, now_ms};
use crate::registry::{Empty, MethodOpts, Registry};
use crate::{ApiResult, Ctx, internal};

pub const TOPIC: &str = "attention";

/// Table `attention`: part of core's baseline step ([`crate::ctx::MIGRATIONS`]).
pub(crate) fn create_schema(c: &rusqlite::Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS attention (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            target TEXT NOT NULL,
            workspace_id TEXT NOT NULL,
            title TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            reason TEXT,
            UNIQUE(kind, target));",
    )?;
    Ok(())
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

/// The agent event that carries the runtime's attention changes.
pub const AGENT_ATTENTION: &str = "agent.attention";

/// The agent runtime raises an item for `agent_id` (see the module docs).
pub async fn raise_for_agent(
    ctx: &Ctx,
    kind: AttentionKind,
    agent_id: &str,
    workspace_id: &str,
    title: &str,
) {
    let data = json!({
        "op": "raise", "kind": kind, "target": agent_id,
        "workspace_id": workspace_id, "title": title,
    });
    agent_api::record(ctx, agent_id, AGENT_ATTENTION, data).await;
}

/// The agent runtime clears `agent_id`'s items: one kind, or all of them.
pub async fn clear_for_agent(ctx: &Ctx, agent_id: &str, kind: Option<AttentionKind>) {
    let data = json!({"op": "clear", "kind": kind, "target": agent_id});
    agent_api::record(ctx, agent_id, AGENT_ATTENTION, data).await;
}

/// Apply the agent runtime's attention changes to this daemon's table, in
/// order. Call once, after the registry is installed.
pub fn start_projection(ctx: &Ctx) {
    let listener = Listener::durable("attention", &[AGENT_ATTENTION]).ordered();
    let c = ctx.clone();
    agent_api::follow(ctx, listener, move |ev| apply(c.clone(), ev));
}

async fn apply(ctx: Ctx, ev: AgentEvent) {
    #[derive(Deserialize)]
    struct Change {
        op: String,
        kind: Option<AttentionKind>,
        target: String,
        #[serde(default)]
        workspace_id: String,
        #[serde(default)]
        title: String,
    }
    let c: Change = match serde_json::from_value(ev.data) {
        Ok(c) => c,
        Err(e) => return tracing::warn!("agent attention change unreadable: {e}"),
    };
    let res = match (c.op.as_str(), c.kind) {
        ("raise", Some(kind)) => raise(&ctx, kind, &c.target, &c.workspace_id, &c.title)
            .await
            .map(drop),
        ("clear", kind) => clear(&ctx, None, Some(c.target), kind).await.map(drop),
        _ => Ok(()),
    };
    if let Err(e) = res {
        tracing::warn!("agent attention change not applied: {}", e.message);
    }
}

/// Until the projection applied every agent attention change recorded so
/// far in `ctx`'s own log (in-process runtimes; tests). Immediate without one.
pub async fn settled(ctx: &Ctx) -> ApiResult<()> {
    agent_api::settled(ctx, "attention").await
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

#[derive(Deserialize, JsonSchema, Default)]
struct MarkReadParams {
    /// Clear finished and error items for these agents.
    #[serde(default)]
    agent_ids: Vec<String>,
    /// Also clear waiting terminals in these workspaces.
    #[serde(default)]
    workspace_ids: Vec<String>,
}

// Select and remove in one transaction. A refresh reuses the attention id, so
// listing first and deleting by stale id could clear a newer notification.
async fn mark_read(ctx: &Ctx, p: MarkReadParams) -> ApiResult<usize> {
    if p.agent_ids.is_empty() && p.workspace_ids.is_empty() {
        return Ok(0);
    }
    ctx.changes
        .write(move |tx| {
            let ids = {
                let mut delete = tx.prepare(
                    "DELETE FROM attention
                     WHERE (kind IN (?1, ?2) AND target IN (SELECT value FROM json_each(?4)))
                        OR (kind IN (?1, ?2, ?3) AND workspace_id IN (SELECT value FROM json_each(?5)))
                     RETURNING id",
                )?;
                delete.query_map(
                    params![
                        kind_str(AttentionKind::AgentFinished),
                        kind_str(AttentionKind::AgentError),
                        kind_str(AttentionKind::TerminalWaiting),
                        serde_json::to_string(&p.agent_ids)?,
                        serde_json::to_string(&p.workspace_ids)?,
                    ],
                    |row| row.get::<_, String>(0),
                )?.collect::<Result<Vec<_>, _>>()?
            };
            for id in &ids {
                tx.remove(TOPIC, id)?;
            }
            Ok(ids.len())
        })
        .await
        .map_err(internal)
}

#[derive(Deserialize, JsonSchema)]
struct MarkUnreadParams {
    workspace_id: String,
}

// A manual mark restores an agent's badge without sending a new notification.
// Select the first still-read candidate and publish it in the same transaction.
async fn mark_unread(ctx: &Ctx, workspace_id: String) -> ApiResult<Attention> {
    use crate::agent_api::AgentApi;
    if ctx.workspace(&workspace_id).await?.archived {
        return Err(crate::ApiError::not_found("workspace archived"));
    }
    let agents = ctx
        .agent_list(&crate::Caller::Internal, Some(&workspace_id), Some(false))
        .await?;
    let active: std::collections::HashSet<_> = agents.iter().map(|a| a.id.as_str()).collect();
    let mut candidates: Vec<_> = agents
        .iter()
        .filter(|a| {
            matches!(a.status.as_str(), "idle" | "closed" | "error")
                && !a
                    .parent
                    .as_deref()
                    .is_some_and(|p| active.contains(p.rsplit('/').next().unwrap_or(p)))
        })
        .cloned()
        .collect();
    candidates.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.id.cmp(&b.id)));
    ctx.changes.write(move |tx| {
        for agent in candidates {
            if tx.prepare_cached("SELECT 1 FROM attention WHERE target=?1")?.exists([&agent.id])? {
                continue;
            }
            let item = Attention {
                id: new_id("att"),
                kind: if agent.status == "error" { AttentionKind::AgentError } else { AttentionKind::AgentFinished },
                target: agent.id,
                workspace_id,
                title: agent.title,
                created_at: now_ms(),
                reason: None,
            };
            tx.execute(
                "INSERT INTO attention (id, kind, target, workspace_id, title, created_at) VALUES (?1,?2,?3,?4,?5,?6)",
                params![item.id, kind_str(item.kind), item.target, item.workspace_id, item.title, item.created_at],
            )?;
            tx.upsert(TOPIC, &item)?;
            return Ok(Some(item));
        }
        Ok(None)
    }).await.map_err(internal)?.ok_or_else(|| crate::ApiError::conflict("Workspace has no read agent to mark unread"))
}

#[derive(Serialize, JsonSchema)]
struct ClearResult {
    /// How many items were cleared.
    cleared: usize,
}

pub(crate) fn register(reg: &mut Registry) {
    reg.capability("attention_mark_read");
    reg.capability("workspace_mark_unread");
    reg.method(
        "workspace.mark_unread",
        MethodOpts::client("Restore attention on the newest settled, read root agent")
            .permission(Permission::WorkspaceWrite),
        |req, p: MarkUnreadParams| async move { mark_unread(&req.ctx, p.workspace_id).await },
    );
    reg.method(
        "attention.list",
        MethodOpts::agent("List attention items on this host (agents: those in their scope)")
            .permission(Permission::WorkspaceRead),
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
        MethodOpts::client("Clear attention items by id or target")
            .permission(Permission::WorkspaceWrite),
        |req, p: ClearParams| async move {
            if p.id.is_none() && p.target.is_none() {
                return Err(crate::ApiError::bad_request("id or target required"));
            }
            let cleared = clear(&req.ctx, p.id, p.target, p.kind).await?;
            Ok(ClearResult { cleared })
        },
    );
    reg.method(
        "attention.mark_read",
        MethodOpts::client(
            "Mark agents or workspaces as read, preserving permissions and trust prompts",
        )
        .permission(Permission::WorkspaceWrite),
        |req, p: MarkReadParams| async move {
            let cleared = mark_read(&req.ctx, p).await?;
            Ok(ClearResult { cleared })
        },
    );
    reg.topic::<Empty, _, _>(
        TOPIC,
        MethodOpts::client("Attention items: snapshot then upsert/remove deltas")
            .permission(Permission::WorkspaceRead),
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
    reg.topic_events::<Vec<Attention>, paseo_protocol::CollectionChange<Attention>>(TOPIC);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db::Db;

    #[tokio::test]
    async fn mark_read_removes_each_matching_badge_once() -> anyhow::Result<()> {
        use AttentionKind::*;
        let ctx = Ctx::with_db(Config::default(), Db::open_in_memory()?)?;
        let mut removed = Vec::new();
        for (kind, target, workspace, clear) in [
            (AgentFinished, "a", "w1", true),
            (AgentError, "a", "w1", true),
            (AgentFinished, "b", "w2", true),
            (AgentError, "c", "w2", true),
            (TerminalWaiting, "term", "w2", true),
            (TerminalWaiting, "a", "w1", false),
            (PermissionPending, "a", "w1", false),
            (PermissionPending, "b", "w2", false),
            (ProjectUntrusted, "proj", "w2", false),
            (ThreadPost, "thread", "w2", false),
            (AgentFinished, "other", "w1", false),
        ] {
            let item = raise(&ctx, kind, target, workspace, "test")
                .await
                .expect("raise");
            if clear {
                removed.push(item.id);
            }
        }
        let mut changes = ctx.changes.listen();
        assert_eq!(
            mark_read(&ctx, MarkReadParams::default())
                .await
                .expect("empty"),
            0
        );
        let params = || MarkReadParams {
            agent_ids: vec!["a".into(), "a".into(), "b".into()],
            workspace_ids: vec!["w2".into(), "w2".into()],
        };
        assert_eq!(
            mark_read(&ctx, params()).await.expect("mark"),
            removed.len()
        );
        assert_eq!(mark_read(&ctx, params()).await.expect("repeat"), 0);
        let mut actual = Vec::new();
        while let Ok(event) = changes.try_recv() {
            assert_eq!(event.topic, TOPIC);
            assert_eq!(event.delta["op"], "remove");
            actual.push(event.delta["id"].as_str().expect("removed id").to_owned());
        }
        actual.sort();
        removed.sort();
        assert_eq!(actual, removed);
        assert_eq!(list(&ctx).await.expect("list").len(), 6);
        Ok(())
    }
}
