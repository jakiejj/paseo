//! Observe the roots that have no project watcher. One task owns the watch
//! set and serializes refreshes, including when an archive races a rescan.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::{Event, EventKind, RecursiveMode, Watcher};
use paseo_core::{ApiResult, Ctx};
use paseo_protocol::types::{LocalCheckout, Workspace};
use tokio::sync::{broadcast::error::RecvError, mpsc};

use crate::{git, repo, store, vcs};

type Roots = HashMap<PathBuf, Vec<Workspace>>;

pub(super) fn start(ctx: &Ctx) {
    let ctx = ctx.clone();
    tokio::spawn(async move {
        let mut changes = ctx.changes.listen();
        let (tx, mut rx) = mpsc::channel(128);
        let mut watcher = match notify::recommended_watcher(move |event: notify::Result<Event>| {
            let Ok(event) = event else { return };
            if matches!(event.kind, EventKind::Access(_)) {
                return;
            }
            for path in event.paths {
                let root = match path.file_name().and_then(|n| n.to_str()) {
                    Some(".git" | ".jj") => path.parent(),
                    Some("HEAD" | "repo") => path.parent().and_then(Path::parent),
                    _ => None,
                };
                if let Some(root) = root {
                    let _ = tx.try_send(root.to_owned());
                }
            }
        }) {
            Ok(w) => w,
            Err(error) => {
                tracing::warn!(%error,"cannot watch managed directories");
                return;
            }
        };
        let mut roots = Roots::new();
        let mut watched = HashSet::new();
        loop {
            let rows = match active(&ctx).await {
                Ok(rows) => rows,
                Err(error) => {
                    tracing::warn!("managed directory watches: {}", error.message);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            let mut next = Roots::new();
            for row in rows {
                next.entry(PathBuf::from(&row.path)).or_default().push(row);
            }
            let mut wanted = HashSet::new();
            for root in next.keys() {
                wanted.insert(root.clone());
                for marker in [".git", ".jj"] {
                    let dir = root.join(marker);
                    if dir.is_dir() {
                        wanted.insert(dir);
                    }
                }
            }
            for path in watched.difference(&wanted) {
                let _ = watcher.unwatch(path);
            }
            watched.retain(|path| wanted.contains(path));
            // A new watch missed what happened before it, such as `git init`
            // writing HEAD just after it made `.git`.
            let mut added = HashSet::new();
            for path in wanted {
                if !watched.contains(&path)
                    && watcher.watch(&path, RecursiveMode::NonRecursive).is_ok()
                {
                    added.insert(path.clone());
                    if let Some(parent) = path.parent() {
                        added.insert(parent.to_owned());
                    }
                    watched.insert(path);
                }
            }
            for (path, rows) in &next {
                if added.contains(path)
                    || roots
                        .get(path)
                        .is_none_or(|old| rows.iter().any(|w| !old.iter().any(|o| o.id == w.id)))
                {
                    refresh(&ctx, rows).await;
                }
            }
            roots = next;
            loop {
                tokio::select! {
                    _ = ctx.cancel.cancelled() => return,
                    change = changes.recv() => match change {
                        Ok(c) if c.topic == store::WORKSPACES && c.delta["item"]["project_id"] == "" => break,
                        Ok(_) => continue,
                        Err(RecvError::Lagged(_)) => break,
                        Err(RecvError::Closed) => return,
                    },
                    Some(path) = rx.recv() => {
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        let mut dirty = HashSet::from([path]);
                        while let Ok(path) = rx.try_recv() {dirty.insert(path);}
                        for path in dirty {
                            if let Some(rows) = roots.get(&path) {refresh(&ctx,rows).await;}
                        }
                        break;
                    }
                }
            }
        }
    });
}

pub(super) async fn active(ctx: &Ctx) -> ApiResult<Vec<Workspace>> {
    store::workspaces(ctx, Some(String::new()), Some(false)).await
}

pub(super) async fn refresh(ctx: &Ctx, rows: &[Workspace]) {
    let root = Path::new(&rows[0].path);
    if !root.is_dir() {
        return;
    }
    // Never discover a repository above the managed root (even when the
    // daemon home lives inside a checkout).
    let jj = if root.join(".jj/repo").is_dir() {
        let Ok(tool) = vcs::host_jj().await else {
            return;
        };
        let Ok(info) = repo::workspace_at(&tool, root).await else {
            return;
        };
        Some(info)
    } else {
        None
    };
    let checkout = if root.join(".git").exists() {
        let git = git::git(root).env("GIT_DIR", root.join(".git"));
        let Ok(view) = git.run(&["rev-parse", "--is-inside-work-tree"]).await else {
            return;
        };
        if view.trim() != "true" {
            return;
        }
        let branch = git
            .run(&["symbolic-ref", "--quiet", "--short", "HEAD"])
            .await
            .ok()
            .map(|s| s.trim().to_owned());
        Some(LocalCheckout { branch })
    } else {
        None
    };
    for row in rows {
        if let Err(error) = store::set_field(
            ctx,
            &row.id,
            store::WsField::ManagedCheckout {
                checkout: checkout.clone(),
                jj: jj.clone(),
            },
        )
        .await
        {
            tracing::warn!(workspace_id=%row.id,"managed directory: {}",error.message);
        }
    }
}
