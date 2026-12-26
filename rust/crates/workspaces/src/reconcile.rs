use std::path::{Path, PathBuf};
use std::time::Duration;

use paseo_core::{ApiResult, Ctx};
use paseo_protocol::types::{Project, Workspace, WorkspaceKind};

use crate::{archive_workspace, repo, store, vcs};

const EVERY: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gone {
    Directory,
    Forgotten,
}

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
        if !Path::new(&project.path).is_dir() {
            continue;
        }
        reconcile_project(ctx, &project).await?;
    }
    Ok(())
}

async fn reconcile_project(ctx: &Ctx, project: &Project) -> ApiResult<()> {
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

pub(crate) fn forgotten(known: Option<&[(String, PathBuf)]>, w: &Workspace) -> bool {
    match (known, &w.jj) {
        (Some(known), Some(j)) => !repo::lists(known, &j.name, Path::new(&w.path)),
        _ => false,
    }
}

async fn archive_gone(ctx: &Ctx, w: &Workspace, gone: Gone) -> ApiResult<()> {
    let running = vcs::ops::running_agents(ctx, &w.id).await?;
    if !running.is_empty() {
        tracing::info!(workspace_id = %w.id, ?gone, agents = ?running, "reconcile: checkout gone; waiting for the agents' turns to end");
        return Ok(());
    }
    let now = store::workspace(ctx, &w.id).await?;
    if now.archived || now.path != w.path {
        return Ok(());
    }
    tracing::info!(workspace_id = %w.id, path = %w.path, ?gone, "reconcile: checkout gone; archiving the workspace");
    archive_workspace(ctx, &w.id).await.map(drop)
}
