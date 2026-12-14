//! Workspaces whose checkout is gone (docs/jj.md, "Vanished workspaces"), the
//! TS daemon's workspace reconciliation: at start and every few minutes,
//! archive an active workspace whose directory no longer exists, or whose jj
//! workspace jj forgot (`jj workspace forget`, or a `jj op restore` to before
//! it was added). Every jj command in a forgotten workspace fails, so the
//! sidebar would otherwise hold a row nothing works in.
//!
//! - A project whose root is missing is skipped: an unmounted or offline
//!   location proves nothing about its workspaces.
//! - A forgotten workspace's directory stays. jj recorded nothing in it since
//!   the forget, so it may hold the only copy of an agent's edits.
//! - A workspace with an agent in a turn waits for a later pass, since the
//!   archive takes its agents down.

use std::path::Path;
use std::time::Duration;

use paseo_core::{ApiResult, Ctx};
use paseo_protocol::types::{Project, Workspace, WorkspaceKind};

use crate::{Files, archive_workspace_with, repo, store, vcs};

/// The TS daemon's rescan interval.
const EVERY: Duration = Duration::from_secs(5 * 60);

/// Why a workspace's checkout counts as gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gone {
    /// Its directory does not exist.
    Directory,
    /// Its directory is there, but jj lists no workspace by its name or root.
    Forgotten,
}

/// Run [`pass`] now and every [`EVERY`] until the daemon stops.
pub fn start(ctx: &Ctx) {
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
    for project in store::projects(ctx).await? {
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
    let known = match (&project.jj, active.iter().any(|w| w.jj.is_some())) {
        (Some(_), true) => {
            let jj = vcs::host_jj().await?;
            match repo::workspaces(&jj, Path::new(&project.path)).await {
                Ok(list) => Some(list),
                Err(e) => {
                    tracing::warn!(project_id = %project.id, "reconcile: jj workspace list: {}", e.message);
                    None
                }
            }
        }
        _ => None,
    };
    for w in active {
        let gone = match std::fs::metadata(&w.path) {
            Ok(m) if m.is_dir() => match (&w.jj, &known) {
                (Some(j), Some(known)) => {
                    (!repo::lists(known, &j.name, Path::new(&w.path))).then_some(Gone::Forgotten)
                }
                _ => None,
            },
            Ok(_) => Some(Gone::Directory),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Gone::Directory),
            // Unreadable is not gone.
            Err(_) => None,
        };
        let Some(gone) = gone else { continue };
        if let Err(e) = archive_gone(ctx, &w, gone).await {
            tracing::warn!(workspace_id = %w.id, path = %w.path, ?gone, "reconcile: archive failed: {}", e.message);
        }
    }
    Ok(())
}

async fn archive_gone(ctx: &Ctx, w: &Workspace, gone: Gone) -> ApiResult<()> {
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
    let files = match gone {
        Gone::Directory => Files::Remove,
        Gone::Forgotten => Files::Keep,
    };
    archive_workspace_with(ctx, &w.id, files).await.map(drop)
}
