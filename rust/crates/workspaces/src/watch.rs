//! Git status observation (spec 3.7). One watcher per workspace, alive only
//! while some `git.status` subscription holds it. Linux inotify cannot watch a
//! big tree recursively (node_modules alone can exhaust the watch limit), so we
//! watch each non-ignored directory non-recursively, like Paseo does.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use notify::event::{AccessKind, AccessMode, ModifyKind};
use notify::{EventKind, RecursiveMode, Watcher};
use paseo_core::{Ctx, lock};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::git;

pub const TOPIC: &str = "git.status";
/// Quiet time after the last event before status is recomputed.
const DEBOUNCE: Duration = Duration::from_millis(300);
/// A steady stream of events (an install, a build) still refreshes this often.
const MAX_WAIT: Duration = Duration::from_secs(2);
/// After a refresh that took `d`, the next one waits at least `d * SLOW_FACTOR`
/// (capped at [`MAX_GAP`]): a repo whose status takes a second is not
/// re-scanned back to back.
const SLOW_FACTOR: u32 = 3;
const MAX_GAP: Duration = Duration::from_secs(10);
/// Never watched, ignored or not: dependency and build trees are huge and
/// churn during installs and builds. Their changes still show up on the next
/// refresh that something else triggers.
pub const SKIP_DIRS: &[&str] = &[".git", "node_modules", "target"];
/// Above this many directories we stop adding watches; status still updates
/// on git-dir changes (stage, commit, checkout).
const MAX_DIR_WATCHES: usize = 4000;

#[derive(Default)]
pub struct Watchers {
    active: Mutex<HashMap<String, (usize, CancellationToken)>>,
}

/// Keeps a workspace's watcher alive; dropping the last one stops it.
pub struct WatchGuard {
    watchers: Arc<Watchers>,
    workspace_id: String,
}

impl Drop for WatchGuard {
    fn drop(&mut self) {
        let mut m = lock(&self.watchers.active);
        if let Some((n, cancel)) = m.get_mut(&self.workspace_id) {
            *n -= 1;
            if *n == 0 {
                cancel.cancel();
                m.remove(&self.workspace_id);
            }
        }
    }
}

impl Watchers {
    /// Someone subscribes to this workspace's `git.status`.
    pub fn watching(&self, workspace_id: &str) -> bool {
        lock(&self.active).contains_key(workspace_id)
    }

    /// Guards holding this workspace's watcher.
    #[cfg(test)]
    pub fn holders(&self, workspace_id: &str) -> usize {
        lock(&self.active).get(workspace_id).map_or(0, |(n, _)| *n)
    }

    pub fn acquire(self: &Arc<Self>, ctx: &Ctx, workspace_id: &str, dir: PathBuf) -> WatchGuard {
        let mut m = lock(&self.active);
        match m.get_mut(workspace_id) {
            Some((n, _)) => *n += 1,
            None => {
                let cancel = ctx.cancel.child_token();
                m.insert(workspace_id.into(), (1, cancel.clone()));
                tokio::spawn(run(ctx.clone(), workspace_id.into(), dir, cancel));
            }
        }
        WatchGuard {
            watchers: self.clone(),
            workspace_id: workspace_id.into(),
        }
    }
}

async fn git_dirs(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let out = git::git(dir)
        .lane(git::Lane::Background)
        .run(&["rev-parse", "--absolute-git-dir", "--git-common-dir"])
        .await
        .ok()?;
    let mut lines = out.lines();
    let git_dir = PathBuf::from(lines.next()?.trim());
    let common = PathBuf::from(lines.next()?.trim());
    let common = if common.is_absolute() {
        common
    } else {
        dir.join(common)
    };
    Some((git_dir, common))
}

/// Opens and reads are not changes. `git status` itself opens every watched
/// directory and the index; reacting to that would refresh forever.
fn changes_something(kind: &EventKind) -> bool {
    match kind {
        EventKind::Access(AccessKind::Close(AccessMode::Write)) => true,
        EventKind::Access(_) => false,
        _ => true,
    }
}

fn skipped(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|n| SKIP_DIRS.contains(&n))
}

/// Non-ignored directories under `dir` (itself included), [`SKIP_DIRS`]
/// excluded, at most `max`. Ignore files of parent directories apply too.
pub(crate) fn worktree_dirs(dir: &Path, max: usize) -> Vec<PathBuf> {
    ignore::WalkBuilder::new(dir)
        .hidden(false)
        .filter_entry(|e| e.depth() == 0 || !skipped(e.file_name()))
        .build()
        .flatten()
        .filter(|e| e.file_type().is_some_and(|t| t.is_dir()))
        .map(|e| e.into_path())
        .take(max)
        .collect()
}

/// Watches directories non-recursively, within [`MAX_DIR_WATCHES`].
struct DirWatches {
    watcher: notify::RecommendedWatcher,
    count: usize,
    /// The workspace dir; skip rules apply to paths below it only.
    root: PathBuf,
}

impl DirWatches {
    /// Watch `root` and every non-ignored directory below it. A new directory
    /// can arrive with subdirectories already inside (`mkdir -p`, checkout,
    /// `cp -r`); their own create events happened before the watch existed.
    async fn add_tree(&mut self, root: PathBuf) {
        let budget = MAX_DIR_WATCHES.saturating_sub(self.count);
        if budget == 0 {
            return;
        }
        let dirs = tokio::task::spawn_blocking(move || worktree_dirs(&root, budget))
            .await
            .unwrap_or_default();
        for d in &dirs {
            if self.watcher.watch(d, RecursiveMode::NonRecursive).is_ok() {
                self.count += 1;
            }
        }
    }
}

async fn run(ctx: Ctx, workspace_id: String, dir: PathBuf, cancel: CancellationToken) {
    // Nothing seen yet: the first refresh, after the watches exist, always
    // publishes. A subscriber's snapshot may predate it, and anything changed
    // before the watches existed produced no event.
    let mut last: Option<git::GitStatus> = None;
    let (tx, mut rx) = mpsc::unbounded_channel::<notify::Event>();
    let mut watcher =
        match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res
                && changes_something(&ev.kind)
            {
                let _ = tx.send(ev);
            }
        }) {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!("git.status watcher for {workspace_id}: {e}");
                return;
            }
        };
    if let Some((git_dir, common)) = git_dirs(&dir).await {
        // HEAD and index live in the (per-worktree) git dir; branch tips in the common refs.
        let _ = watcher.watch(&git_dir, RecursiveMode::NonRecursive);
        let _ = watcher.watch(&common.join("refs"), RecursiveMode::Recursive);
    }
    let mut watches = DirWatches {
        watcher,
        count: 0,
        root: dir.clone(),
    };
    watches.add_tree(dir.clone()).await;
    // Changes made while the watches were being set up would otherwise go unseen.
    refresh(&ctx, &workspace_id, &dir, &mut last).await;

    let mut next_allowed = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            ev = rx.recv() => {
                let Some(ev) = ev else { return };
                watch_new_dirs(&mut watches, &ev).await;
            }
        }
        // Trailing debounce: wait for DEBOUNCE of quiet, but no longer than
        // MAX_WAIT after the first event, and not before the slow-repo gap.
        let first = tokio::time::Instant::now();
        let mut due = settle_deadline(first, first, next_allowed);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep_until(due) => break,
                ev = rx.recv() => match ev {
                    Some(ev) => {
                        watch_new_dirs(&mut watches, &ev).await;
                        due = settle_deadline(first, tokio::time::Instant::now(), next_allowed);
                    }
                    None => return,
                },
            }
        }
        let started = tokio::time::Instant::now();
        refresh(&ctx, &workspace_id, &dir, &mut last).await;
        next_allowed = tokio::time::Instant::now() + gap_after(started.elapsed());
    }
}

/// When to refresh for a burst that started at `first` and last saw an event
/// at `latest`.
fn settle_deadline(
    first: tokio::time::Instant,
    latest: tokio::time::Instant,
    next_allowed: tokio::time::Instant,
) -> tokio::time::Instant {
    (latest + DEBOUNCE).min(first + MAX_WAIT).max(next_allowed)
}

/// Minimum time between the end of one refresh and the start of the next.
fn gap_after(took: Duration) -> Duration {
    (took * SLOW_FACTOR).min(MAX_GAP)
}

/// Recompute status and publish it when it differs from `last`.
async fn refresh(ctx: &Ctx, workspace_id: &str, dir: &Path, last: &mut Option<git::GitStatus>) {
    // The watcher knows only the id; the base lives on the workspace.
    let base = crate::store::workspace(ctx, workspace_id)
        .await
        .ok()
        .and_then(|w| w.base);
    let st = match git::status(dir, base.as_deref(), git::Lane::Background).await {
        Ok(st) => st,
        Err(e) => {
            tracing::debug!("git.status {workspace_id}: {e}");
            return;
        }
    };
    if last.as_ref() == Some(&st) {
        return;
    }
    if let Some(b) = st.branch.clone()
        && let Err(e) =
            crate::store::set_field(ctx, workspace_id, crate::store::WsField::Branch(b)).await
    {
        tracing::warn!("sync branch {workspace_id}: {e}");
    }
    match serde_json::to_value(&st) {
        Ok(v) => {
            if let Err(e) = ctx.changes.emit(TOPIC, workspace_id, v).await {
                tracing::warn!("emit git.status: {e}");
            }
        }
        Err(e) => tracing::warn!("serialize git.status: {e}"),
    }
    *last = Some(st);
}

/// A build output dir (`dist/`, `.next/`) must not eat the watch budget.
async fn ignored(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    let p = path.to_string_lossy();
    git::git(parent)
        .lane(git::Lane::Background)
        .ok_codes(&[0, 1])
        .output(&["check-ignore", "-q", "--", &p])
        .await
        .is_ok_and(|o| o.status.success())
}

async fn watch_new_dirs(watches: &mut DirWatches, ev: &notify::Event) {
    // A directory moved in arrives as a rename, with its whole tree inside.
    if !matches!(
        ev.kind,
        EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(_))
    ) {
        return;
    }
    for p in &ev.paths {
        if !in_skipped_dir(&watches.root, p) && p.is_dir() && !ignored(p).await {
            watches.add_tree(p.clone()).await;
        }
    }
}

/// True when `p` is (inside) a [`SKIP_DIRS`] dir of the workspace. Only the
/// part below `root` counts: a workspace at `~/target/app` is watched.
fn in_skipped_dir(root: &Path, p: &Path) -> bool {
    p.strip_prefix(root)
        .unwrap_or(p)
        .components()
        .any(|c| skipped(c.as_os_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walk_skips_dependency_and_build_dirs() -> std::io::Result<()> {
        let t = tempfile::tempdir()?;
        for d in [
            "src/a",
            "node_modules/x/y",
            "target/debug",
            "pkg/node_modules/z",
            ".git/refs",
        ] {
            std::fs::create_dir_all(t.path().join(d))?;
        }
        let mut got: Vec<String> = worktree_dirs(t.path(), 100)
            .iter()
            .filter_map(|p| p.strip_prefix(t.path()).ok())
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        got.sort();
        assert_eq!(got, vec!["", "pkg", "src", "src/a"]);
        Ok(())
    }

    #[test]
    fn debounce_settles_within_bounds() {
        let t0 = tokio::time::Instant::now();
        // Quiet after one event: DEBOUNCE later.
        assert_eq!(settle_deadline(t0, t0, t0), t0 + DEBOUNCE);
        // A burst keeps pushing it out, up to MAX_WAIT from the first event.
        let late = t0 + Duration::from_millis(1900);
        assert_eq!(settle_deadline(t0, late, t0), t0 + MAX_WAIT);
        // A slow repo's gap wins over both.
        let gap = t0 + Duration::from_secs(5);
        assert_eq!(settle_deadline(t0, t0, gap), gap);
        assert_eq!(
            gap_after(Duration::from_millis(100)),
            Duration::from_millis(300)
        );
        assert_eq!(gap_after(Duration::from_secs(60)), MAX_GAP);
    }
}
