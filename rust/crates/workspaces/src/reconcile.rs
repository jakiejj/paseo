//! Workspaces whose checkout is gone (docs/jj.md, "Vanished workspaces"): at
//! start and every few minutes, archive an active workspace whose directory
//! no longer exists, or whose jj workspace jj forgot. Every jj command in a
//! forgotten workspace fails, so the sidebar would otherwise hold a row
//! nothing works in.
//!
//! The missing-directory rule, the skipped projects and the cadence are the TS
//! daemon's `WorkspaceReconciliationService`; the forgotten rule and the wait
//! for running agents are RS's own.

use std::path::{Path, PathBuf};
use std::time::Duration;

use paseo_core::{ApiResult, Ctx};
use paseo_protocol::types::{Project, Workspace, WorkspaceKind};

use crate::{archive_workspace, repo, store, vcs};

/// The TS daemon's `DEFAULT_RESCAN_INTERVAL_MS`.
const EVERY: Duration = Duration::from_secs(5 * 60);

/// Why a workspace's checkout counts as gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gone {
    /// Its directory does not exist.
    Directory,
    /// Its directory is there, but jj lists no workspace by its name or root.
    Forgotten,
}

/// Reconcile now and every five minutes until the daemon stops. Call it once
/// the agents are up: archiving a workspace takes its agents and terminals down.
pub fn start(ctx: &Ctx) {
    crate::managed_watch::start(ctx);
    let ctx = ctx.clone();
    tokio::spawn(async move {
        loop {
            if let Err(e) = pass(&ctx).await {
                tracing::warn!("workspace reconciliation failed: {}", e.message);
            }
            tokio::select! {
                () = ctx.cancel.cancelled() => return,
                () = tokio::time::sleep(EVERY) => {}
            }
        }
    });
}

/// One reconciliation over every project.
pub(crate) async fn pass(ctx: &Ctx) -> ApiResult<()> {
    if ctx.config.home.join("workspaces").is_dir() {
        for w in crate::managed_watch::active(ctx).await? {
            match tokio::fs::metadata(&w.path).await {
                Ok(meta) if meta.is_dir() => {
                    crate::managed_watch::refresh(ctx, std::slice::from_ref(&w)).await
                }
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => continue,
                _ => archive_gone(ctx, &w, Gone::Directory).await?,
            }
        }
    }
    for project in store::projects(ctx).await? {
        // An unmounted or offline root proves nothing about its workspaces.
        if !Path::new(&project.path).is_dir() {
            continue;
        }
        reconcile_project(ctx, &project).await?;
    }
    Ok(())
}

async fn reconcile_project(ctx: &Ctx, project: &Project) -> ApiResult<()> {
    // Records before jj's list: a workspace is recorded only after jj added it,
    // so one created in between is not mistaken for a forgotten one.
    let active: Vec<Workspace> = store::workspaces(ctx, Some(project.id.clone()), Some(false))
        .await?
        .into_iter()
        .filter(|w| w.kind == WorkspaceKind::Added)
        .collect();
    if active.is_empty() {
        return Ok(());
    }
    let known = if active.iter().any(|w| w.jj.is_some()) {
        jj_workspaces(project).await?
    } else {
        None
    };
    for w in active {
        let gone = match std::fs::metadata(&w.path) {
            Ok(m) if m.is_dir() => forgotten(known.as_deref(), &w).then_some(Gone::Forgotten),
            // Unreadable is not gone.
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => None,
            _ => Some(Gone::Directory),
        };
        let Some(gone) = gone else { continue };
        if let Err(e) = archive_gone(ctx, &w, gone).await {
            tracing::warn!(workspace_id = %w.id, path = %w.path, ?gone, "reconcile: archive failed: {}", e.message);
        }
    }
    Ok(())
}

/// jj's workspaces of `project` ([`repo::workspaces`]). `None` when it has no
/// jj repo, its root is missing or jj can't list them: nothing is known then,
/// which is not the same as nothing being listed.
pub(crate) async fn jj_workspaces(project: &Project) -> ApiResult<Option<Vec<(String, PathBuf)>>> {
    let main = Path::new(&project.path);
    if project.jj.is_none() || !main.is_dir() {
        return Ok(None);
    }
    let jj = vcs::host_jj().await?;
    Ok(repo::workspaces(&jj, main)
        .await
        .inspect_err(
            |e| tracing::warn!(project_id = %project.id, "jj workspace list: {}", e.message),
        )
        .ok())
}

/// Whether jj forgot `w`'s workspace: `known` no longer lists it.
pub(crate) fn forgotten(known: Option<&[(String, PathBuf)]>, w: &Workspace) -> bool {
    match (known, &w.jj) {
        (Some(known), Some(j)) => !repo::lists(known, &j.name, Path::new(&w.path)),
        _ => false,
    }
}

async fn archive_gone(ctx: &Ctx, w: &Workspace, gone: Gone) -> ApiResult<()> {
    // The archive takes its agents down, so a turn in progress waits.
    let running = vcs::ops::running_agents(ctx, &w.id).await?;
    if !running.is_empty() {
        tracing::info!(workspace_id = %w.id, ?gone, agents = ?running, "reconcile: checkout gone; waiting for the agents' turns to end");
        return Ok(());
    }
    // Archived or moved by someone else since the list was read.
    let now = store::workspace(ctx, &w.id).await?;
    if now.archived || now.path != w.path {
        return Ok(());
    }
    tracing::info!(workspace_id = %w.id, path = %w.path, ?gone, "reconcile: checkout gone; archiving the workspace");
    archive_workspace(ctx, &w.id).await.map(drop)
}
