use std::time::Duration;

use paseo_core::agent_api::AgentApi;
use paseo_core::ids::now_ms;
use paseo_core::{ApiResult, Caller, Ctx, internal};
use paseo_protocol::types::{Terminal, Workspace, WorkspaceKind};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;

use crate::{
    WorkspacesConfig, archive_locked, create_lock, managed, nested, setup, store, verify_landed,
};

const EVERY: Duration = Duration::from_secs(5 * 60);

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
                    Ok(_) | Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                },
            }
        }
    });
}

pub(crate) async fn pass(ctx: &Ctx) -> ApiResult<()> {
    if !config(ctx)?.auto_archive_finished {
        return Ok(());
    }
    for w in store::workspaces(ctx, None, Some(false)).await? {
        if candidate(&w)
            && let Err(e) = archive_if_finished(ctx, &w.id).await
        {
            tracing::warn!(workspace_id = %w.id, "auto-archive failed: {}", e.message);
        }
    }
    Ok(())
}

pub(crate) async fn archive_if_finished(ctx: &Ctx, id: &str) -> ApiResult<()> {
    if !config(ctx)?.auto_archive_finished {
        return Ok(());
    }
    let project_id = store::workspace(ctx, id).await?.project_id;
    let _checkout = create_lock(&project_id).lock_owned().await;
    let w = store::workspace(ctx, id).await?;
    if !candidate(&w) {
        return Ok(());
    }
    if let Some(why) = unfinished(ctx, &w).await? {
        tracing::debug!(workspace_id = %w.id, "auto-archive: kept, {why}");
        return Ok(());
    }
    archive_locked(ctx, &Caller::Internal, &w.id, Some(false)).await?;
    tracing::info!(workspace_id = %w.id, path = %w.path, "auto-archive: archived finished agent workspace");
    Ok(())
}

fn config(ctx: &Ctx) -> ApiResult<WorkspacesConfig> {
    ctx.config
        .section::<WorkspacesConfig>("workspaces")
        .map_err(internal)
}

fn candidate(w: &Workspace) -> bool {
    !w.archived
        && !w.favorite
        && ((w.kind == WorkspaceKind::Added && w.created_by_daemon && w.jj.is_some())
            || (managed::owned(w) && w.hidden && w.last_opened_at.is_none()))
        && w.origin.as_ref().is_some_and(|o| o.kind == "agent")
}

async fn unfinished(ctx: &Ctx, w: &Workspace) -> ApiResult<Option<String>> {
    if setup::running(ctx, &w.id)? {
        return Ok(Some("setup is running".into()));
    }
    if managed::owned(w) {
        let Some(path) = managed::root(ctx, w).await? else {
            return Ok(Some("directory replaced".into()));
        };
        if managed::entries(&path).await? > 0 {
            return Ok(Some("directory contains files".into()));
        }
        let Some(owner) = w.origin.as_ref().and_then(|o| o.source_id.as_deref()) else {
            return Ok(Some("unknown creator".into()));
        };
        let Some((host, id)) = owner.split_once('/') else {
            return Ok(Some("unknown creator host".into()));
        };
        if host != ctx.host_id || !store::created_by(ctx, &w.id, owner).await? {
            return Ok(Some("not a local creator".into()));
        }
        let creator = ctx.agent_get(&Caller::Internal, id).await?;
        let quiet = config(ctx)?
            .auto_archive_quiet_minutes
            .saturating_mul(60_000);
        if !creator.archived
            || (now_ms()
                .saturating_sub(creator.archived_at.unwrap_or(creator.updated_at))
                .max(0) as u64)
                < quiet
        {
            return Ok(Some("creator is active or recently archived".into()));
        }
        return Ok(crate::check_agent_cleanup(ctx, w)
            .await
            .err()
            .map(|e| e.message));
    }
    let agents = ctx.agent_list(&Caller::Internal, Some(&w.id), None).await?;
    if agents.is_empty() {
        return Ok(Some("it has no agent yet".into()));
    }
    for agent in agents.iter().filter(|a| !a.archived) {
        if agent.status != "closed" {
            return Ok(Some(format!("agent {} is {}", agent.id, agent.status)));
        }
    }
    let last = agents
        .iter()
        .map(|a| {
            a.created_at
                .max(a.updated_at)
                .max(a.last_user_message_at.unwrap_or(0))
        })
        .max()
        .unwrap_or(0);
    let quiet_ms = config(ctx)?
        .auto_archive_quiet_minutes
        .saturating_mul(60_000) as i64;
    let quiet_for = now_ms() - last;
    if quiet_for < quiet_ms {
        return Ok(Some(format!(
            "its agents changed {} s ago, inside the quiet period",
            quiet_for / 1000
        )));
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
