//! `projects` and `workspaces` tables, plus their collection topics.

use paseo_core::db::Migrations;
use paseo_core::ids::{new_id, now_ms};
use paseo_core::{ApiError, ApiResult, Ctx, internal};
use paseo_protocol::types::{Project, Workspace, WorkspaceKind};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::json;

pub const PROJECTS: &str = "projects";
pub const WORKSPACES: &str = "workspaces";

/// This crate's tables (W2): `projects`, `workspaces`, `jj_op_labels`
/// (`checkpoints` is the pre-jj one, unused).
/// Append steps; never edit a released one.
pub static MIGRATIONS: Migrations = Migrations {
    owner: "workspaces",
    steps: &[
        // 1: the v3.0 baseline.
        baseline,
        // 2: checkpoints are labelled jj operations (docs/jj.md).
        crate::vcs::ops::migrate,
        // 3: favorites.
        add_favorite,
    ],
};

pub fn init_schema(ctx: &Ctx) -> anyhow::Result<()> {
    ctx.db.migrate(&[&MIGRATIONS])
}

/// `favorite` first shipped inside the baseline by mistake, so databases made
/// by that build already have it, and bakery's was added by hand; skip it then.
fn add_favorite(c: &Connection) -> anyhow::Result<()> {
    let has: bool = c
        .prepare("SELECT 1 FROM pragma_table_info('workspaces') WHERE name = 'favorite'")?
        .exists([])?;
    if !has {
        // 1: starred by a user; shown in the Favorites group on every device.
        c.execute_batch("ALTER TABLE workspaces ADD COLUMN favorite INTEGER NOT NULL DEFAULT 0;")?;
    }
    Ok(())
}

fn baseline(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS projects (
            id TEXT PRIMARY KEY,
            path TEXT NOT NULL UNIQUE,
            name TEXT NOT NULL,
            git INTEGER NOT NULL,
            created_at INTEGER NOT NULL,
            -- Normalized remote URL (`remote::normalize`); not unique:
            -- two clones of one remote are two projects.
            remote TEXT);
         CREATE TABLE IF NOT EXISTS workspaces (
            id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            path TEXT NOT NULL,
            title TEXT NOT NULL,
            branch TEXT,
            archived INTEGER NOT NULL DEFAULT 0,
            created_by_daemon INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            -- `<host>/<agent id>` of the agent that created it (agent scope).
            created_by TEXT,
            base TEXT,
            -- `workspace.create`'s `op`: a retry returns this row.
            create_op TEXT,
            -- 1 while the branch is a generated placeholder autoname may rename.
            auto_branch INTEGER NOT NULL DEFAULT 0,
            -- 1 while the title is one the daemon made up (the branch name)
            -- and autoname may replace it, once.
            title_auto INTEGER NOT NULL DEFAULT 0,
            -- 1: archive when its pull request merges (V7, paseo-forge).
            auto_archive_on_merge INTEGER NOT NULL DEFAULT 0);
         CREATE INDEX IF NOT EXISTS workspaces_project ON workspaces(project_id);
         -- File checkpoints (V3); each commit is kept alive by
         -- `refs/paseo/checkpoints/<workspace>/<id>`.
         CREATE TABLE IF NOT EXISTS checkpoints (
            id TEXT PRIMARY KEY,
            workspace TEXT NOT NULL,
            label TEXT,
            commit_sha TEXT NOT NULL,
            -- `<host>/<agent id>` for agents, else the client's name.
            created_by TEXT NOT NULL,
            created_at INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS checkpoints_workspace ON checkpoints(workspace);",
    )?;
    c.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS workspaces_create_op ON workspaces(create_op);
         CREATE INDEX IF NOT EXISTS projects_remote ON projects(remote);",
    )?;
    Ok(())
}

const PROJECT_COLS: &str = "id, path, name, git, created_at, remote";
const WS_COLS: &str = "id, project_id, kind, path, title, branch, archived, created_by_daemon, created_at, base, auto_archive_on_merge, favorite";

fn project_row(r: &Row) -> rusqlite::Result<Project> {
    let remote: Option<String> = r.get(5)?;
    Ok(Project {
        id: r.get(0)?,
        path: r.get(1)?,
        name: r.get(2)?,
        git: r.get(3)?,
        created_at: r.get(4)?,
        key: remote.as_deref().and_then(crate::remote::project_key),
        remote,
    })
}

fn ws_row(r: &Row) -> rusqlite::Result<Workspace> {
    let kind: String = r.get(2)?;
    Ok(Workspace {
        id: r.get(0)?,
        project_id: r.get(1)?,
        kind: if kind == "worktree" {
            WorkspaceKind::Worktree
        } else {
            WorkspaceKind::Main
        },
        path: r.get(3)?,
        title: r.get(4)?,
        branch: r.get(5)?,
        archived: r.get(6)?,
        created_by_daemon: r.get(7)?,
        created_at: r.get(8)?,
        base: r.get(9)?,
        auto_archive_on_merge: r.get(10)?,
        favorite: r.get(11)?,
    })
}

fn kind_str(k: WorkspaceKind) -> &'static str {
    match k {
        WorkspaceKind::Main => "main",
        WorkspaceKind::Worktree => "worktree",
    }
}

// ---------------------------------------------------------------- projects

pub async fn project(ctx: &Ctx, id: &str) -> ApiResult<Project> {
    let id = id.to_string();
    let q = format!("SELECT {PROJECT_COLS} FROM projects WHERE id=?1");
    let found = ctx
        .db
        .call(move |c| Ok(c.query_row(&q, [&id], project_row).optional()?))
        .await
        .map_err(internal)?;
    found.ok_or_else(|| ApiError::not_found("no such project"))
}

pub async fn project_by_path(ctx: &Ctx, path: &str) -> ApiResult<Option<Project>> {
    let path = path.to_string();
    let q = format!("SELECT {PROJECT_COLS} FROM projects WHERE path=?1");
    ctx.db
        .call(move |c| Ok(c.query_row(&q, [&path], project_row).optional()?))
        .await
        .map_err(internal)
}

/// Projects whose normalized remote is `remote`, oldest first.
pub async fn projects_by_remote(ctx: &Ctx, remote: &str) -> ApiResult<Vec<Project>> {
    let remote = remote.to_string();
    let q = format!("SELECT {PROJECT_COLS} FROM projects WHERE remote=?1 ORDER BY created_at");
    ctx.db
        .call(move |c| {
            Ok(c.prepare(&q)?
                .query_map([&remote], project_row)?
                .collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .map_err(internal)
}

/// Record a project's normalized remote; publishes the row when it changed.
pub async fn set_project_remote(ctx: &Ctx, id: &str, remote: Option<String>) -> ApiResult<Project> {
    let id = id.to_string();
    let found = ctx
        .changes
        .write(move |tx| {
            let n = tx.execute(
                "UPDATE projects SET remote=?2 WHERE id=?1 AND remote IS NOT ?2",
                params![id, remote],
            )?;
            let q = format!("SELECT {PROJECT_COLS} FROM projects WHERE id=?1");
            let p = tx.query_row(&q, [&id], project_row).optional()?;
            if let (Some(p), true) = (&p, n > 0) {
                tx.upsert(PROJECTS, p)?;
            }
            Ok(p)
        })
        .await
        .map_err(internal)?;
    found.ok_or_else(|| ApiError::not_found("no such project"))
}

pub async fn projects(ctx: &Ctx) -> ApiResult<Vec<Project>> {
    let q = format!("SELECT {PROJECT_COLS} FROM projects ORDER BY created_at");
    ctx.db
        .call(move |c| {
            Ok(c.prepare(&q)?
                .query_map([], project_row)?
                .collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .map_err(internal)
}

/// Insert a project together with its Main workspace.
pub async fn insert_project(
    ctx: &Ctx,
    path: &str,
    name: &str,
    git: bool,
    branch: Option<String>,
    remote: Option<String>,
) -> ApiResult<(Project, Workspace)> {
    let now = now_ms();
    let p = Project {
        id: new_id("prj"),
        path: path.into(),
        name: name.into(),
        git,
        created_at: now,
        key: remote.as_deref().and_then(crate::remote::project_key),
        remote,
    };
    let w = Workspace {
        id: new_id("wks"),
        project_id: p.id.clone(),
        kind: WorkspaceKind::Main,
        path: path.into(),
        title: name.into(),
        branch,
        archived: false,
        created_by_daemon: false,
        base: None,
        created_at: now,
        auto_archive_on_merge: false,
        favorite: false,
    };
    let (pp, ww) = (p.clone(), w.clone());
    ctx.changes
        .write(move |tx| {
            tx.execute(
                "INSERT INTO projects (id, path, name, git, created_at, remote) VALUES (?1,?2,?3,?4,?5,?6)",
                params![pp.id, pp.path, pp.name, pp.git, pp.created_at, pp.remote],
            )?;
            insert_ws_row(tx, &ww, &Insert::default())?;
            tx.upsert(PROJECTS, &pp)?;
            tx.upsert(WORKSPACES, &ww)?;
            Ok(())
        })
        .await
        .map_err(internal)?;
    Ok((p, w))
}

/// Forget a project and its workspaces. Files are untouched.
pub async fn remove_project(ctx: &Ctx, id: &str) -> ApiResult<()> {
    let id = id.to_string();
    let found = ctx
        .changes
        .write(move |tx| {
            let ids = tx
                .prepare("SELECT id FROM workspaces WHERE project_id=?1")?
                .query_map([&id], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            tx.execute("DELETE FROM workspaces WHERE project_id=?1", [&id])?;
            if tx.execute("DELETE FROM projects WHERE id=?1", [&id])? == 0 {
                return Ok(false);
            }
            for w in ids {
                tx.remove(WORKSPACES, &w)?;
            }
            tx.remove(PROJECTS, &id)?;
            Ok(true)
        })
        .await
        .map_err(internal)?;
    if found {
        Ok(())
    } else {
        Err(ApiError::not_found("no such project"))
    }
}

/// Fold project `from` into `into`: its workspaces move over as worktrees
/// (ids kept, so agents stay attached) and `from` is forgotten. Repairs
/// worktree folders that were once opened as projects of their own.
pub async fn merge_project(ctx: &Ctx, from: &str, into: &str) -> ApiResult<Vec<Workspace>> {
    let (from, into) = (from.to_string(), into.to_string());
    ctx.changes
        .write(move |tx| {
            tx.execute(
                "UPDATE workspaces SET project_id=?2, kind='worktree' WHERE project_id=?1",
                params![from, into],
            )?;
            let q =
                format!("SELECT {WS_COLS} FROM workspaces WHERE project_id=?1 ORDER BY created_at");
            let all = tx
                .prepare(&q)?
                .query_map([&into], ws_row)?
                .collect::<Result<Vec<_>, _>>()?;
            for w in &all {
                tx.upsert(WORKSPACES, w)?;
            }
            if tx.execute("DELETE FROM projects WHERE id=?1", [&from])? > 0 {
                tx.remove(PROJECTS, &from)?;
            }
            Ok(all)
        })
        .await
        .map_err(internal)
}

/// The workspace at `path`, archived or not.
pub async fn workspace_by_path(ctx: &Ctx, path: &str) -> ApiResult<Option<Workspace>> {
    let path = path.to_string();
    let q = format!("SELECT {WS_COLS} FROM workspaces WHERE path=?1 ORDER BY created_at LIMIT 1");
    ctx.db
        .call(move |c| Ok(c.query_row(&q, [&path], ws_row).optional()?))
        .await
        .map_err(internal)
}

// ---------------------------------------------------------------- workspaces

/// Stored columns a `Workspace` does not carry.
#[derive(Default)]
pub struct Insert {
    /// The creating agent's `<host>/<agent id>`.
    pub created_by: Option<String>,
    /// `workspace.create`'s idempotency key.
    pub create_op: Option<String>,
    /// The branch is a generated placeholder that autoname may rename.
    pub auto_branch: bool,
    /// The title is a placeholder the daemon picked, which autoname may replace.
    pub title_auto: bool,
}

fn insert_ws_row(c: &rusqlite::Connection, w: &Workspace, x: &Insert) -> rusqlite::Result<usize> {
    c.execute(
        "INSERT INTO workspaces (id, project_id, kind, path, title, branch, archived, created_by_daemon, created_at, created_by, base, create_op, auto_branch, title_auto)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
        params![w.id, w.project_id, kind_str(w.kind), w.path, w.title, w.branch, w.archived, w.created_by_daemon, w.created_at, x.created_by, w.base, x.create_op, x.auto_branch, x.title_auto],
    )
}

pub async fn insert_workspace(ctx: &Ctx, w: &Workspace, x: Insert) -> ApiResult<()> {
    let ww = w.clone();
    ctx.changes
        .write(move |tx| {
            insert_ws_row(tx, &ww, &x)?;
            tx.upsert(WORKSPACES, &ww)?;
            Ok(())
        })
        .await
        .map_err(internal)
}

/// One field of a workspace. Writers change only the column they own, so a
/// slow writer (autoname waiting on an LLM, the status watcher) never puts
/// back fields someone else changed meanwhile.
pub enum WsField {
    /// A title someone chose; autoname never replaces it.
    Title(String),
    /// Autoname's title: set only while the title is still the placeholder
    /// `old` and the workspace is active. Once set it is no placeholder.
    AutoTitle {
        title: String,
        old: String,
    },
    Branch(String),
    Archived(bool),
    /// The ref `git.status` and `git.log since_base` compare against.
    Base(String),
    /// Archive when the workspace's pull request merges (paseo-forge watches it).
    AutoArchiveOnMerge(bool),
    /// Starred (Favorites group).
    Favorite(bool),
}

/// Apply one field change; publishes the row when it changed. Returns the
/// current row either way.
pub async fn set_field(ctx: &Ctx, id: &str, field: WsField) -> ApiResult<Workspace> {
    let id = id.to_string();
    let branch = matches!(field, WsField::Branch(_));
    let (found, changed) = ctx
        .changes
        .write(move |tx| {
            let n = match &field {
                WsField::Title(t) => tx.execute(
                    "UPDATE workspaces SET title=?2, title_auto=0 WHERE id=?1 AND (title<>?2 OR title_auto=1)",
                    params![id, t],
                )?,
                WsField::AutoTitle { title, old } => tx.execute(
                    "UPDATE workspaces SET title=?2, title_auto=0 WHERE id=?1 AND title=?3 AND title_auto=1 AND archived=0",
                    params![id, title, old],
                )?,
                WsField::Branch(b) => tx.execute(
                    "UPDATE workspaces SET branch=?2 WHERE id=?1 AND branch IS NOT ?2",
                    params![id, b],
                )?,
                WsField::Base(b) => tx.execute(
                    "UPDATE workspaces SET base=?2 WHERE id=?1 AND base IS NOT ?2",
                    params![id, b],
                )?,
                WsField::AutoArchiveOnMerge(a) => tx.execute(
                    "UPDATE workspaces SET auto_archive_on_merge=?2 WHERE id=?1 AND auto_archive_on_merge<>?2",
                    params![id, a],
                )?,
                WsField::Favorite(f) => tx.execute(
                    "UPDATE workspaces SET favorite=?2 WHERE id=?1 AND favorite<>?2",
                    params![id, f],
                )?,
                WsField::Archived(a) => tx.execute(
                    "UPDATE workspaces SET archived=?2 WHERE id=?1 AND archived<>?2",
                    params![id, a],
                )?,
            };
            let q = format!("SELECT {WS_COLS} FROM workspaces WHERE id=?1");
            let w = tx.query_row(&q, [&id], ws_row).optional()?;
            if let (Some(w), true) = (&w, n > 0) {
                tx.upsert(WORKSPACES, w)?;
            }
            Ok((w, n > 0))
        })
        .await
        .map_err(internal)?;
    let w = found.ok_or_else(|| ApiError::not_found("no such workspace"))?;
    // Lifecycle hooks (`checkout_changed`): a switch, a rename, or a branch
    // change the `git.status` watcher noticed.
    if branch && changed {
        ctx.events.emit(
            "workspace.checkout_changed",
            json!({"workspace_id": w.id, "branch": w.branch}),
        );
    }
    Ok(w)
}

/// The workspace an earlier `workspace.create` with this `op` made.
pub async fn workspace_by_op(ctx: &Ctx, op: &str) -> ApiResult<Option<Workspace>> {
    let op = op.to_string();
    let q = format!("SELECT {WS_COLS} FROM workspaces WHERE create_op=?1");
    ctx.db
        .call(move |c| Ok(c.query_row(&q, [&op], ws_row).optional()?))
        .await
        .map_err(internal)
}

/// Take the right to rename workspace `id`'s placeholder branch `branch`:
/// true once, while the branch is still that placeholder and the workspace
/// is active.
pub async fn claim_auto_branch(ctx: &Ctx, id: &str, branch: &str) -> ApiResult<bool> {
    let (id, branch) = (id.to_string(), branch.to_string());
    ctx.db
        .call(move |c| {
            Ok(c.execute(
                "UPDATE workspaces SET auto_branch=0 WHERE id=?1 AND branch=?2 AND auto_branch=1 AND archived=0",
                [&id, &branch],
            )? > 0)
        })
        .await
        .map_err(internal)
}

/// True when `agent` (`<host>/<agent id>`) created workspace `id`.
pub async fn created_by(ctx: &Ctx, id: &str, agent: &str) -> ApiResult<bool> {
    let (id, agent) = (id.to_string(), agent.to_string());
    ctx.db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT 1 FROM workspaces WHERE id=?1 AND created_by=?2",
                [&id, &agent],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
        })
        .await
        .map_err(internal)
}

/// Whether autoname has anything left to replace: an active workspace whose
/// title or branch is still a placeholder.
pub async fn has_placeholder(ctx: &Ctx, id: &str) -> ApiResult<bool> {
    let id = id.to_string();
    ctx.db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT 1 FROM workspaces WHERE id=?1 AND archived=0 AND (title_auto=1 OR auto_branch=1)",
                [&id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
        })
        .await
        .map_err(internal)
}

pub async fn workspace(ctx: &Ctx, id: &str) -> ApiResult<Workspace> {
    let id = id.to_string();
    let q = format!("SELECT {WS_COLS} FROM workspaces WHERE id=?1");
    let found = ctx
        .db
        .call(move |c| Ok(c.query_row(&q, [&id], ws_row).optional()?))
        .await
        .map_err(internal)?;
    found.ok_or_else(|| ApiError::not_found("no such workspace"))
}

/// Workspaces, optionally for one project. `archived = None` lists all.
pub async fn workspaces(
    ctx: &Ctx,
    project_id: Option<String>,
    archived: Option<bool>,
) -> ApiResult<Vec<Workspace>> {
    let q = format!(
        "SELECT {WS_COLS} FROM workspaces WHERE (?1 IS NULL OR project_id=?1) AND (?2 IS NULL OR archived=?2)
         ORDER BY created_at"
    );
    ctx.db
        .call(move |c| {
            Ok(c.prepare(&q)?
                .query_map(params![project_id, archived], ws_row)?
                .collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .map_err(internal)
}

pub async fn main_workspace(ctx: &Ctx, project_id: &str) -> ApiResult<Workspace> {
    workspaces(ctx, Some(project_id.into()), None)
        .await?
        .into_iter()
        .find(|w| w.kind == WorkspaceKind::Main)
        .ok_or_else(|| ApiError::not_found("project has no main workspace"))
}

#[cfg(test)]
mod migration_tests {
    use super::*;

    fn columns(c: &Connection) -> anyhow::Result<Vec<String>> {
        let mut stmt = c.prepare("SELECT name FROM pragma_table_info('workspaces')")?;
        let names = stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(names)
    }

    #[test]
    fn a_baseline_database_gains_favorite() -> anyhow::Result<()> {
        let c = Connection::open_in_memory()?;
        baseline(&c)?;
        assert!(!columns(&c)?.contains(&"favorite".to_string()));
        add_favorite(&c)?;
        assert!(columns(&c)?.contains(&"favorite".to_string()));
        c.prepare(&format!("SELECT {WS_COLS} FROM workspaces"))?;
        Ok(())
    }

    #[test]
    fn a_database_that_already_has_favorite_is_left_alone() -> anyhow::Result<()> {
        let c = Connection::open_in_memory()?;
        baseline(&c)?;
        add_favorite(&c)?;
        add_favorite(&c)?;
        assert_eq!(columns(&c)?.iter().filter(|n| *n == "favorite").count(), 1);
        Ok(())
    }
}
