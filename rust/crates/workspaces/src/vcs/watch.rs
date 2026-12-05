//! The `jj.status` watcher (docs/jj.md, "Watching"). One watcher per
//! workspace, alive only while some `jj.status` subscription holds it.
//!
//! Two sources:
//! - **Files.** The workspace's directories (non-recursive watches, like the
//!   old `git.status` watcher) and the colocated git dir's HEAD and refs. A
//!   change takes a debounced snapshot, and the snapshot's operation comes back
//!   through the op-heads watch.
//! - **Operations.** `op_heads/heads` of the repo. Any operation, from an
//!   agent, the user's terminal or the daemon, refreshes the status. Reads
//!   take no lock and create no operation, so a refresh can't disturb an agent.
//!
//! Nothing here computes status for a workspace nobody subscribes to, and
//! nothing snapshots unless a file moved while someone watches.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use notify::event::{AccessKind, AccessMode, ModifyKind};
use notify::{EventKind, RecursiveMode, Watcher};
use paseo_core::{Ctx, lock};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::status::{WorkspaceJj, read_status, snapshot};

pub const TOPIC: &str = "jj.status";
/// Event kind for a change of the working copy's change id.
pub const WORKING_COPY_EVENT: &str = "jj.working_copy_changed";
/// Quiet time after the last event before the workspace is snapshotted.
const DEBOUNCE: Duration = Duration::from_millis(300);
/// A steady stream of events (an install, a build) still refreshes this often.
const MAX_WAIT: Duration = Duration::from_secs(2);
/// After a refresh that took `d`, the next one waits at least `d * SLOW_FACTOR`
/// (capped at [`MAX_GAP`]).
const SLOW_FACTOR: u32 = 3;
const MAX_GAP: Duration = Duration::from_secs(10);
/// Never watched: dependency and build trees churn during installs and
/// builds, and jj's own `.jj` store and git dir are watched on purpose
/// elsewhere (or not at all).
pub const SKIP_DIRS: &[&str] = &[".git", ".jj", "node_modules", "target"];
/// Above this many directories we stop adding watches.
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
    pub fn acquire(
        self: &Arc<Self>,
        ctx: &Ctx,
        workspace_id: &str,
        ws: paseo_jj::Workspace,
    ) -> WatchGuard {
        let mut m = lock(&self.active);
        match m.get_mut(workspace_id) {
            Some((n, _)) => *n += 1,
            None => {
                let cancel = ctx.cancel.child_token();
                m.insert(workspace_id.into(), (1, cancel.clone()));
                tokio::spawn(run(ctx.clone(), workspace_id.into(), ws, cancel));
            }
        }
        WatchGuard {
            watchers: self.clone(),
            workspace_id: workspace_id.into(),
        }
    }
}

/// Where a change came from.
enum Source {
    Files(notify::Event),
    Operation,
}

/// `.git` of a colocated checkout: the git dir (a directory, or a file that
/// names one) and the common dir that holds the refs.
fn git_dirs(root: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot = root.join(".git");
    let git_dir = if dot.is_dir() {
        dot
    } else {
        let text = std::fs::read_to_string(&dot).ok()?;
        let dir = text.trim().strip_prefix("gitdir:")?.trim();
        root.join(dir)
    };
    let common = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(c) => git_dir.join(c.trim()),
        Err(_) => git_dir.clone(),
    };
    Some((git_dir, common))
}

/// The repo's `op_heads/heads` directory. A secondary workspace's `.jj/repo`
/// is a file that names the store of the main workspace.
pub(crate) fn op_heads_dir(root: &Path) -> Option<PathBuf> {
    let repo = root.join(".jj/repo");
    let store = if repo.is_dir() {
        repo
    } else {
        let named = std::fs::read_to_string(&repo).ok()?;
        root.join(".jj").join(named.trim_end())
    };
    Some(store.join("op_heads/heads"))
}

/// Opens and reads are not changes; `jj` reading its own store or `git`
/// reading an index would otherwise refresh forever.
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

async fn run(ctx: Ctx, workspace_id: String, ws: paseo_jj::Workspace, cancel: CancellationToken) {
    // Nothing seen yet: the first refresh, after the watches exist, always
    // publishes. A subscriber's snapshot may predate it.
    let mut last: Option<WorkspaceJj> = None;
    let (tx, mut rx) = mpsc::unbounded_channel::<Source>();
    let file_tx = tx.clone();
    let mut watcher =
        match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res
                && changes_something(&ev.kind)
            {
                let _ = file_tx.send(Source::Files(ev));
            }
        }) {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!("jj.status watcher for {workspace_id}: {e}");
                return;
            }
        };
    if let Some((git_dir, common)) = git_dirs(ws.root()) {
        // HEAD and packed refs in the git dir; branch tips in the common refs.
        let _ = watcher.watch(&git_dir, RecursiveMode::NonRecursive);
        let _ = watcher.watch(&common.join("refs"), RecursiveMode::Recursive);
    }
    let ops_tx = tx.clone();
    let mut ops_watcher =
        match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res
                && changes_something(&ev.kind)
            {
                let _ = ops_tx.send(Source::Operation);
            }
        }) {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!("jj.status op watcher for {workspace_id}: {e}");
                return;
            }
        };
    if let Some(heads) = op_heads_dir(ws.root()) {
        let _ = ops_watcher.watch(&heads, RecursiveMode::NonRecursive);
    }
    let mut watches = DirWatches {
        watcher,
        count: 0,
        root: ws.root().to_path_buf(),
    };
    watches.add_tree(ws.root().to_path_buf()).await;
    // Changes made while the watches were being set up would otherwise go unseen.
    refresh(&ctx, &workspace_id, &ws, &mut last).await;

    let mut next_allowed = tokio::time::Instant::now();
    loop {
        let mut files = false;
        let mut ops = false;
        tokio::select! {
            _ = cancel.cancelled() => return,
            ev = rx.recv() => match ev {
                Some(ev) => note(&mut watches, ev, &mut files, &mut ops).await,
                None => return,
            },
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
                        note(&mut watches, ev, &mut files, &mut ops).await;
                        due = settle_deadline(first, tokio::time::Instant::now(), next_allowed);
                    }
                    None => return,
                },
            }
        }
        let started = tokio::time::Instant::now();
        if files && let Err(e) = snapshot(&ws).await {
            tracing::debug!("jj snapshot {workspace_id}: {}", e.message);
        }
        if ops {
            refresh_identity(&ctx, &workspace_id).await;
        }
        refresh(&ctx, &workspace_id, &ws, &mut last).await;
        next_allowed = tokio::time::Instant::now() + gap_after(started.elapsed());
    }
}

/// Sort one event into the burst: a file change or an operation, and new
/// directories added to the watch.
async fn note(watches: &mut DirWatches, ev: Source, files: &mut bool, ops: &mut bool) {
    match ev {
        Source::Files(ev) => {
            *files = true;
            watch_new_dirs(watches, &ev).await;
        }
        Source::Operation => *ops = true,
    }
}

/// When to run the next pass for a burst that started at `first` and last saw
/// an event at `latest`.
fn settle_deadline(
    first: tokio::time::Instant,
    latest: tokio::time::Instant,
    next_allowed: tokio::time::Instant,
) -> tokio::time::Instant {
    (latest + DEBOUNCE).min(first + MAX_WAIT).max(next_allowed)
}

/// Minimum time between the end of one pass and the start of the next.
fn gap_after(took: Duration) -> Duration {
    (took * SLOW_FACTOR).min(MAX_GAP)
}

/// An operation can change the project's remotes, its shallowness (a
/// `jj git fetch` after `git fetch --unshallow`) and so its root. Re-read
/// them and publish the project when one of them changed.
async fn refresh_identity(ctx: &Ctx, workspace_id: &str) {
    let Ok(w) = crate::store::workspace(ctx, workspace_id).await else {
        return;
    };
    let Ok(p) = crate::store::project(ctx, &w.project_id).await else {
        return;
    };
    if p.jj.is_none() {
        return;
    }
    let Ok(jj) = crate::vcs::host_jj().await else {
        return;
    };
    let root = std::path::Path::new(&p.path);
    let changed = crate::root::record(&jj, &p.path, root).await;
    let learned = crate::root::learn(&jj, &p.path).await;
    if !(changed || learned) {
        return;
    }
    let remote = crate::remote::normalized(&jj, root).await;
    if let Err(e) = crate::store::refresh_project(ctx, &p.id, p.jj, remote, true).await {
        tracing::debug!("jj identity {workspace_id}: {}", e.message);
    }
}

/// Read the status and publish it when it differs from `last`. A stale
/// working copy is updated first, so the published status is not stale.
async fn refresh(
    ctx: &Ctx,
    workspace_id: &str,
    ws: &paseo_jj::Workspace,
    last: &mut Option<WorkspaceJj>,
) {
    // Re-read each time: a rename or a new workspace changes both.
    let loaded = match crate::store::workspace(ctx, workspace_id).await {
        Ok(w) => super::Names::load(ctx, &w)
            .await
            .map(|names| (names, super::default_bookmark(&w))),
        Err(e) => Err(e),
    };
    let (names, bookmark) = match loaded {
        Ok(x) => x,
        Err(e) => {
            tracing::debug!("jj.status {workspace_id}: {}", e.message);
            return;
        }
    };
    let mut st = match read_status(ws, &names, workspace_id, &bookmark).await {
        Ok(st) => st,
        Err(e) => {
            tracing::debug!("jj.status {workspace_id}: {}", e.message);
            return;
        }
    };
    if st.stale {
        if let Err(e) = snapshot(ws).await {
            tracing::debug!("jj update-stale {workspace_id}: {}", e.message);
        }
        match read_status(ws, &names, workspace_id, &bookmark).await {
            Ok(fresh) => st = fresh,
            Err(e) => {
                tracing::debug!("jj.status {workspace_id}: {}", e.message);
                return;
            }
        }
    }
    if last.as_ref() == Some(&st) {
        return;
    }
    if let Some(prev) = last.as_ref()
        && prev.working_copy.change_id != st.working_copy.change_id
    {
        ctx.events.emit(
            WORKING_COPY_EVENT,
            serde_json::json!({
                "workspace_id": workspace_id,
                "change_id": st.working_copy.change_id,
            }),
        );
    }
    match serde_json::to_value(&st) {
        Ok(v) => {
            if let Err(e) = ctx.changes.emit(TOPIC, workspace_id, v).await {
                tracing::warn!("emit jj.status: {e}");
            }
        }
        Err(e) => tracing::warn!("serialize jj.status: {e}"),
    }
    *last = Some(st);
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
        if !in_skipped_dir(&watches.root, p) && p.is_dir() {
            watches.add_tree(p.clone()).await;
        }
    }
}

/// True when `p` is (inside) a [`SKIP_DIRS`] dir of the workspace. Only the
/// part below `root` counts.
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
    fn walk_skips_dependency_build_and_jj_dirs() -> std::io::Result<()> {
        let t = tempfile::tempdir()?;
        for d in [
            "src/a",
            "node_modules/x/y",
            "target/debug",
            "pkg/node_modules/z",
            ".git/refs",
            ".jj/repo",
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

    #[test]
    fn op_heads_follow_secondary_workspace_store() -> std::io::Result<()> {
        let t = tempfile::tempdir()?;
        let main = t.path().join("main");
        let side = t.path().join("side");
        std::fs::create_dir_all(main.join(".jj/repo/op_heads/heads"))?;
        std::fs::create_dir_all(side.join(".jj"))?;
        std::fs::write(
            side.join(".jj/repo"),
            format!("{}/.jj/repo", main.display()),
        )?;
        assert_eq!(
            op_heads_dir(&main),
            Some(main.join(".jj/repo/op_heads/heads"))
        );
        assert_eq!(
            op_heads_dir(&side),
            Some(main.join(".jj/repo/op_heads/heads"))
        );
        Ok(())
    }
}
