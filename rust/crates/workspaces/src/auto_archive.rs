//! Archive an agent-created workspace once nothing in it is left to keep
//! (`[workspaces] auto_archive_finished`, on by default).
//!
//! Finished means: no setup or running terminal, every agent in it archived or
//! closed, no nested checkout, and no change absent from trunk or a pushed
//! bookmark ([`crate::verify_landed`]). A workspace that fails any of these
//! stays in the sidebar, and the next check tries again. The check runs under
//! the project's create lock, so an agent creating a workspace cannot race it.
//! The check runs when an agent is archived (`agent.archived` on the event bus)
//! and on a slow sweep.

use std::time::Duration;

use paseo_core::agent_api::AgentApi;
use paseo_core::{ApiResult, Caller, Ctx, internal};
use paseo_protocol::types::{Terminal, Workspace, WorkspaceKind};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;

use crate::{WorkspacesConfig, archive_locked, create_lock, nested, setup, store, verify_landed};

/// The sweep cadence. Matches the reconcile sweep.
const EVERY: Duration = Duration::from_secs(5 * 60);

/// Sweep and react to agent archives until the daemon stops. Call it once the
/// agents are up: archiving a workspace takes its agents and terminals down.
pub fn start(ctx: &Ctx) {
    let ctx = ctx.clone();
    tokio::spawn(async move {
        let mut events = ctx.events.subscribe();
        let mut tick = tokio::time::interval(EVERY);
        loop {
            tokio::select! {
                () = ctx.cancel.cancelled() => return,
                _ = tick.tick() => {
                    if let Err(e) = pass(&ctx).await {
                        tracing::warn!("auto-archive sweep failed: {}", e.message);
                    }
                }
                event = events.recv() => match event {
                    Ok(ev) if ev.kind == "agent.archived" => {
                        let Some(id) = ev.data["workspace_id"].as_str().map(str::to_string) else {
                            continue;
                        };
                        let ctx = ctx.clone();
                        tokio::spawn(async move {
                            if let Err(e) = archive_if_finished(&ctx, &id).await {
                                tracing::warn!(workspace_id = %id, "auto-archive failed: {}", e.message);
                            }
                        });
                    }
                    // A lagged bus is caught up by the next sweep.
                    Ok(_) | Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                },
            }
        }
    });
}

/// One sweep over every active agent-created workspace.
pub(crate) async fn pass(ctx: &Ctx) -> ApiResult<()> {
    if !enabled(ctx)? {
        return Ok(());
    }
    for w in store::workspaces(ctx, None, Some(false)).await? {
        if candidate(&w) {
            archive_if_finished(ctx, &w.id).await?;
        }
    }
    Ok(())
}

/// Archive `id` if it is an active agent-created workspace that is finished.
/// Anything else, including an unfinished workspace, is a no-op.
pub(crate) async fn archive_if_finished(ctx: &Ctx, id: &str) -> ApiResult<()> {
    if !enabled(ctx)? {
        return Ok(());
    }
    let project_id = store::workspace(ctx, id).await?.project_id;
    let _checkout = create_lock(&project_id).lock_owned().await;
    // Re-read under the lock: another archive may have won the race.
    let w = store::workspace(ctx, id).await?;
    if !candidate(&w) {
        return Ok(());
    }
    if let Some(why) = unfinished(ctx, &w).await? {
        tracing::debug!(workspace_id = %w.id, "auto-archive: kept, {why}");
        return Ok(());
    }
    archive_locked(ctx, &Caller::Internal, &w.id).await?;
    tracing::info!(workspace_id = %w.id, path = %w.path, "auto-archive: archived finished agent workspace");
    Ok(())
}

fn enabled(ctx: &Ctx) -> ApiResult<bool> {
    Ok(ctx
        .config
        .section::<WorkspacesConfig>("workspaces")
        .map_err(internal)?
        .auto_archive_finished)
}

/// Active, daemon-made jj workspaces that an agent created. Favorites stay
/// visible: a person starred them.
fn candidate(w: &Workspace) -> bool {
    !w.archived
        && !w.favorite
        && w.kind == WorkspaceKind::Added
        && w.created_by_daemon
        && w.jj.is_some()
        && w.origin.as_ref().is_some_and(|o| o.kind == "agent")
}

/// Why `w` is not finished, or `None` when it is.
async fn unfinished(ctx: &Ctx, w: &Workspace) -> ApiResult<Option<String>> {
    if setup::running(ctx, &w.id)? {
        return Ok(Some("setup is running".into()));
    }
    for agent in ctx
        .agent_list(&Caller::Internal, Some(&w.id), Some(false))
        .await?
    {
        // `closed` is the status an archived or closed agent reports.
        if agent.status != "closed" {
            return Ok(Some(format!("agent {} is {}", agent.id, agent.status)));
        }
    }
    let terminals: Vec<Terminal> = ctx
        .call_internal("terminal.list", json!({"workspace_id": w.id}))
        .await?;
    if terminals.iter().any(|t| t.running) {
        return Ok(Some("a terminal is running".into()));
    }
    if let Err(e) = nested::guard(ctx, w, &Caller::Internal).await {
        return Ok(Some(e.message));
    }
    match verify_landed(ctx, w).await {
        Ok(()) => Ok(None),
        Err(e) => Ok(Some(e.message)),
    }
}
