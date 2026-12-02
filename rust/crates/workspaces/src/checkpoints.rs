//! File checkpoints (V2-SPEC V3): snapshots of a git workspace's working tree,
//! taken only on request, and restoring one. Every step goes through a
//! temporary index, so the user's index, stash and branch are never touched.
//! Each checkpoint is a commit kept alive by `refs/paseo/checkpoints/<workspace>/<id>`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use paseo_core::ids::{new_id, now_ms};
use paseo_core::{ApiError, ApiResult, Caller, Ctx, Done, MethodOpts, Registry, internal, lock};
use paseo_protocol::types::{Agent, AgentStatus, Workspace};
use rusqlite::{OptionalExtension, Row, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::git::{self, Lane};
use crate::{git_ws, store, ws_for};

const REF_PREFIX: &str = "refs/paseo/checkpoints";
const MAX_LABEL: usize = 200;
const BEFORE_RESTORE: &str = "before restore";

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Checkpoint {
    pub id: String,
    pub workspace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The checkpoint's commit; its parent is HEAD at the time it was taken.
    pub commit: String,
    /// `<host>/<agent id>` for an agent, else the client's name.
    pub created_by: String,
    pub created_at: i64,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CheckpointParams {
    #[serde(alias = "workspace_id")]
    pub workspace: String,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListParams {
    #[serde(alias = "workspace_id")]
    pub workspace: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct IdParams {
    pub id: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Restored {
    /// The checkpoint the working tree now matches.
    pub restored: Checkpoint,
    /// Taken just before; restore it to undo.
    pub before: Checkpoint,
}

// ---------------------------------------------------------------- snapshots

/// Removes the temporary index file (and a stale `.lock`) when dropped.
struct TempIndex(PathBuf);

impl TempIndex {
    /// A fresh index path inside the worktree's git dir (same filesystem as
    /// the real index), seeded with a copy of the real index so `git add -A`
    /// reuses its stat data instead of hashing every file.
    async fn new(dir: &Path, seed: bool) -> ApiResult<Self> {
        let git_dir = git::git(dir)
            .run(&["rev-parse", "--absolute-git-dir"])
            .await?;
        let git_dir = PathBuf::from(git_dir.trim());
        let path = git_dir.join(format!("paseo-index-{}", new_id("tmp")));
        let t = TempIndex(path);
        if seed {
            // Keep the real index's mtime on the copy. Git (built without
            // USE_NSEC, as distributions ship it) compares stat data to the
            // second, and treats an entry whose mtime is not older than the
            // index file as racily clean and compares its content; a fresh
            // mtime on the copy would make it trust stat data and miss a
            // same-size edit made in the same second as the staged one.
            // The mtime comes from the same open file as the bytes: git
            // replaces the index by rename, and a stat of the path after
            // the copy could pair an older index with a newer timestamp.
            let real = git_dir.join("index");
            let copy = t.0.clone();
            tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                let mut src = match std::fs::File::open(&real) {
                    Ok(f) => f,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                    Err(e) => return Err(e),
                };
                let mtime = src.metadata()?.modified()?;
                let mut dst = std::fs::File::create(&copy)?;
                std::io::copy(&mut src, &mut dst)?;
                dst.set_modified(mtime)
            })
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
            .map_err(|e| ApiError::from_io(&e))?;
        }
        Ok(t)
    }

    fn git<'a>(&self, dir: &'a Path) -> git::Git<'a> {
        git::git(dir).env("GIT_INDEX_FILE", self.0.as_os_str())
    }
}

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let mut lock = self.0.clone().into_os_string();
        lock.push(".lock");
        let _ = std::fs::remove_file(lock);
    }
}

/// Write the working tree of `dir` (tracked and untracked files, honouring
/// `.gitignore`) to a tree object; returns its id. Never touches the user's
/// index. `git add -A` runs in the high lane.
pub async fn snapshot_tree(dir: &Path) -> ApiResult<String> {
    let idx = TempIndex::new(dir, true).await?;
    idx.git(dir).lane(Lane::High).run(&["add", "-A"]).await?;
    Ok(idx.git(dir).run(&["write-tree"]).await?.trim().to_string())
}

/// Write the working tree of `dir` to a commit whose parent is HEAD (no
/// parent on an unborn branch) and return the commit id. Tracked and
/// untracked files are included, ignored ones are not. Creates no ref and
/// never touches the user's index, stash or branch; the caller keeps the
/// commit alive with a ref of its own.
pub async fn snapshot_worktree(dir: &Path, message: &str) -> ApiResult<String> {
    let tree = snapshot_tree(dir).await?;
    let head = git::git(dir)
        .ok_codes(&[0, 1, 128])
        .run(&["rev-parse", "-q", "--verify", "HEAD^{commit}"])
        .await?;
    let head = head.trim();
    let mut args = vec!["commit-tree", tree.as_str()];
    if !head.is_empty() {
        args.extend(["-p", head]);
    }
    args.extend(["-m", message]);
    // A fixed identity: a checkpoint must not fail on an unconfigured user.
    let out = git::git(dir)
        .env("GIT_AUTHOR_NAME", "Paseo")
        .env("GIT_AUTHOR_EMAIL", "paseo@localhost")
        .env("GIT_COMMITTER_NAME", "Paseo")
        .env("GIT_COMMITTER_EMAIL", "paseo@localhost")
        .run(&args)
        .await?;
    Ok(out.trim().to_string())
}

fn ref_name(workspace: &str, id: &str) -> String {
    format!("{REF_PREFIX}/{workspace}/{id}")
}

// ---------------------------------------------------------------- store

const COLS: &str = "id, workspace, label, commit_sha, created_by, created_at";

fn row(r: &Row) -> rusqlite::Result<Checkpoint> {
    Ok(Checkpoint {
        id: r.get(0)?,
        workspace: r.get(1)?,
        label: r.get(2)?,
        commit: r.get(3)?,
        created_by: r.get(4)?,
        created_at: r.get(5)?,
    })
}

async fn insert(ctx: &Ctx, c: Checkpoint) -> ApiResult<Checkpoint> {
    let c2 = c.clone();
    ctx.db
        .call(move |db| {
            db.execute(
                &format!("INSERT INTO checkpoints ({COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6)"),
                params![
                    c2.id,
                    c2.workspace,
                    c2.label,
                    c2.commit,
                    c2.created_by,
                    c2.created_at
                ],
            )?;
            Ok(())
        })
        .await
        .map_err(internal)?;
    Ok(c)
}

async fn get(ctx: &Ctx, id: &str) -> ApiResult<Checkpoint> {
    let id = id.to_string();
    let found = ctx
        .db
        .call(move |db| {
            Ok(db
                .query_row(
                    &format!("SELECT {COLS} FROM checkpoints WHERE id=?1"),
                    [&id],
                    row,
                )
                .optional()?)
        })
        .await
        .map_err(internal)?;
    found.ok_or_else(|| ApiError::not_found("no such checkpoint"))
}

async fn list(ctx: &Ctx, workspace: &str) -> ApiResult<Vec<Checkpoint>> {
    let ws = workspace.to_string();
    ctx.db
        .call(move |db| {
            Ok(db
                .prepare(&format!(
                    "SELECT {COLS} FROM checkpoints WHERE workspace=?1 ORDER BY created_at DESC, rowid DESC"
                ))?
                .query_map([&ws], row)?
                .collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .map_err(internal)
}

async fn remove_rows(ctx: &Ctx, sql: &'static str, key: String) -> ApiResult<()> {
    ctx.db
        .call(move |db| {
            db.execute(sql, [&key])?;
            Ok(())
        })
        .await
        .map_err(internal)
}

// ---------------------------------------------------------------- operations

/// One restore at a time per workspace, and no checkpoint while one runs.
fn ws_lock(workspace: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
        LazyLock::new(Mutex::default);
    lock(&LOCKS)
        .entry(workspace.to_string())
        .or_default()
        .clone()
}

fn created_by(caller: &Caller) -> String {
    caller
        .agent_ref()
        .unwrap_or_else(|| caller.name().to_string())
}

fn active(w: &Workspace) -> ApiResult<()> {
    if w.archived {
        return Err(ApiError::conflict("the workspace is archived"));
    }
    Ok(())
}

/// Snapshot and record a checkpoint; the caller holds the workspace lock.
async fn take(
    ctx: &Ctx,
    caller: &Caller,
    w: &Workspace,
    dir: &Path,
    label: Option<String>,
) -> ApiResult<Checkpoint> {
    let label = label
        .map(|l| l.trim().chars().take(MAX_LABEL).collect::<String>())
        .filter(|l| !l.is_empty());
    let id = new_id("ckp");
    let message = format!(
        "paseo checkpoint {id}{}",
        label
            .as_deref()
            .map(|l| format!(": {l}"))
            .unwrap_or_default()
    );
    let commit = snapshot_worktree(dir, &message).await?;
    git::git(dir)
        .run(&["update-ref", &ref_name(&w.id, &id), &commit])
        .await?;
    let c = insert(
        ctx,
        Checkpoint {
            id,
            workspace: w.id.clone(),
            label,
            commit,
            created_by: created_by(caller),
            created_at: now_ms(),
        },
    )
    .await?;
    tracing::info!(workspace_id = %w.id, checkpoint = %c.id, commit = %c.commit, "checkpoint taken");
    Ok(c)
}

/// Agents of the workspace that are in a turn. Asked of the agents crate
/// through the registry; a build without it has none.
async fn running_agents(ctx: &Ctx, workspace: &str) -> ApiResult<Vec<String>> {
    match ctx
        .call_internal::<Vec<Agent>>("agent.list", json!({ "workspace_id": workspace }))
        .await
    {
        Ok(all) => Ok(all
            .into_iter()
            .filter(|a| {
                !a.archived && matches!(a.status, AgentStatus::Running | AgentStatus::Blocked)
            })
            .map(|a| a.id)
            .collect()),
        Err(e) if e.code == paseo_protocol::code::UNKNOWN_METHOD => Ok(vec![]),
        Err(e) => Err(e),
    }
}

async fn restore(ctx: &Ctx, caller: &Caller, id: &str) -> ApiResult<Restored> {
    let target = get(ctx, id).await?;
    let (w, dir) = git_ws(ctx, caller, &target.workspace).await?;
    active(&w)?;
    let guard = ws_lock(&w.id);
    let _guard = guard.lock().await;
    let running = running_agents(ctx, &w.id).await?;
    if !running.is_empty() {
        return Err(ApiError::conflict(format!(
            "agents are running a turn in this workspace: {}",
            running.join(", ")
        ))
        .with_data(json!({ "agents": running })));
    }
    let before = take(ctx, caller, &w, &dir, Some(BEFORE_RESTORE.into())).await?;

    // Files the current tree has and the checkpoint lacks go first, so a
    // file replaced by a directory (or the reverse) is out of the way when
    // `checkout-index` writes the checkpoint.
    let gone = git::git(&dir)
        .run(&[
            "diff-tree",
            "-r",
            "-z",
            "--name-only",
            "--no-renames",
            "--diff-filter=D",
            &before.commit,
            &target.commit,
        ])
        .await?;
    for rel in gone.split('\0').filter(|p| !p.is_empty()) {
        remove_tracked(&dir, rel).await;
    }

    // Only paths whose content differs are written: rewriting every file
    // would wake every watcher and build tool in a big tree.
    let changed = git::git(&dir)
        .run(&[
            "diff-tree",
            "-r",
            "-z",
            "--name-only",
            "--no-renames",
            "--diff-filter=AMT",
            &before.commit,
            &target.commit,
        ])
        .await?;
    let changed: Vec<&str> = changed.split('\0').filter(|p| !p.is_empty()).collect();
    if !changed.is_empty() {
        let idx = TempIndex::new(&dir, false).await?;
        idx.git(&dir)
            .run(&["read-tree", &format!("{}^{{tree}}", target.commit)])
            .await?;
        for chunk in changed.chunks(500) {
            let mut args = vec!["checkout-index", "-f", "--"];
            args.extend(chunk);
            idx.git(&dir).lane(Lane::High).run(&args).await?;
        }
    }
    tracing::info!(workspace_id = %w.id, checkpoint = %target.id, before = %before.id, "checkpoint restored");
    Ok(Restored {
        restored: target,
        before,
    })
}

/// Delete one file (never following a symlink), then the directories it
/// leaves empty, up to the workspace root.
async fn remove_tracked(root: &Path, rel: &str) {
    let path = root.join(rel);
    if !path.starts_with(root) || rel.split('/').any(|c| c == "..") {
        return;
    }
    match tokio::fs::symlink_metadata(&path).await {
        Ok(m) if !m.is_dir() => {
            if let Err(e) = tokio::fs::remove_file(&path).await {
                tracing::warn!(path = %path.display(), "restore: remove failed: {e}");
                return;
            }
        }
        _ => return,
    }
    let mut parent = path.parent();
    while let Some(p) = parent {
        if p == root || tokio::fs::remove_dir(p).await.is_err() {
            break;
        }
        parent = p.parent();
    }
}

async fn delete(ctx: &Ctx, caller: &Caller, id: &str) -> ApiResult<()> {
    let c = get(ctx, id).await?;
    let w = ws_for(ctx, caller, &c.workspace).await?;
    let project = store::project(ctx, &w.project_id).await?;
    // The ref lives in the shared repository; the worktree may be gone.
    let dir = if Path::new(&w.path).exists() {
        PathBuf::from(&w.path)
    } else {
        PathBuf::from(&project.path)
    };
    git::git(&dir)
        .run(&["update-ref", "-d", &ref_name(&w.id, &c.id)])
        .await?;
    remove_rows(ctx, "DELETE FROM checkpoints WHERE id=?1", c.id.clone()).await?;
    tracing::info!(workspace_id = %w.id, checkpoint = %c.id, "checkpoint deleted");
    Ok(())
}

/// Drop every checkpoint of an archived workspace: its refs under
/// `refs/paseo/checkpoints/<workspace>/` and its rows. `repo` is any
/// directory of the repository (the project folder). Logs failures.
pub(crate) async fn forget_workspace(ctx: &Ctx, repo: &Path, workspace: &str) {
    let prefix = format!("{REF_PREFIX}/{workspace}/");
    match git::git(repo)
        .run(&["for-each-ref", "--format=%(refname)", &prefix])
        .await
    {
        Ok(refs) => {
            for r in refs.lines().filter(|l| !l.is_empty()) {
                if let Err(e) = git::git(repo).run(&["update-ref", "-d", r]).await {
                    tracing::warn!(workspace_id = %workspace, "checkpoint ref {r}: {}", e.message);
                }
            }
        }
        Err(e) => tracing::warn!(workspace_id = %workspace, "checkpoint refs: {}", e.message),
    }
    if let Err(e) = remove_rows(
        ctx,
        "DELETE FROM checkpoints WHERE workspace=?1",
        workspace.to_string(),
    )
    .await
    {
        tracing::warn!(workspace_id = %workspace, "checkpoint rows: {}", e.message);
    }
}

/// The two sides of `git.diff {from_checkpoint, to_checkpoint}` as tree-ish
/// ids; an absent side is the working tree (snapshotted to a tree).
pub(crate) async fn diff_sides(
    ctx: &Ctx,
    w: &Workspace,
    dir: &Path,
    from: Option<&str>,
    to: Option<&str>,
) -> ApiResult<(String, String)> {
    async fn side(ctx: &Ctx, w: &Workspace, dir: &Path, id: Option<&str>) -> ApiResult<String> {
        match id {
            Some(id) => {
                let c = get(ctx, id).await?;
                if c.workspace != w.id {
                    return Err(ApiError::bad_request(format!(
                        "checkpoint {id} belongs to another workspace"
                    )));
                }
                Ok(c.commit)
            }
            None => snapshot_tree(dir).await,
        }
    }
    Ok((side(ctx, w, dir, from).await?, side(ctx, w, dir, to).await?))
}

// ---------------------------------------------------------------- methods

pub(crate) fn register(reg: &mut Registry) {
    reg.method(
        "workspace.checkpoint",
        MethodOpts::agent(
            "Save the working tree (tracked and untracked files, not ignored ones) as a checkpoint; the index, stash and branch stay untouched",
        )
        .mcp(),
        |req, p: CheckpointParams| async move {
            let (w, dir) = git_ws(&req.ctx, &req.caller, &p.workspace).await?;
            active(&w)?;
            let guard = ws_lock(&w.id);
            let _guard = guard.lock().await;
            take(&req.ctx, &req.caller, &w, &dir, p.label).await
        },
    );
    reg.method(
        "workspace.checkpoints",
        MethodOpts::agent("A workspace's checkpoints, newest first").mcp(),
        |req, p: ListParams| async move {
            git_ws(&req.ctx, &req.caller, &p.workspace).await?;
            list(&req.ctx, &p.workspace).await
        },
    );
    reg.method(
        "workspace.checkpoint.delete",
        MethodOpts::agent("Delete a checkpoint and its ref"),
        |req, p: IdParams| async move {
            delete(&req.ctx, &req.caller, &p.id).await?;
            Ok(Done::ok())
        },
    );
    reg.method(
        "workspace.restore",
        MethodOpts::client(
            "Set the working tree to a checkpoint (after taking a \"before restore\" one); conflict while an agent in the workspace runs a turn",
        ),
        |req, p: IdParams| async move { restore(&req.ctx, &req.caller, &p.id).await },
    );
}
