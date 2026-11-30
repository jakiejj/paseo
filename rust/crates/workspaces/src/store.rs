//! `projects` and `workspaces` tables, plus their collection topics.

use paseo_core::ids::{new_id, now_ms};
use paseo_core::{ApiError, ApiResult, Ctx, internal};
use paseo_protocol::types::{Project, Workspace, WorkspaceKind};
use rusqlite::{OptionalExtension, Row, params};

pub const PROJECTS: &str = "projects";
pub const WORKSPACES: &str = "workspaces";

pub fn init_schema(ctx: &Ctx) -> anyhow::Result<()> {
    ctx.db.with(|c| {
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS projects (
                id TEXT PRIMARY KEY,
                path TEXT NOT NULL UNIQUE,
                name TEXT NOT NULL,
                git INTEGER NOT NULL,
                created_at INTEGER NOT NULL);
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
                title_auto INTEGER NOT NULL DEFAULT 0);
             CREATE INDEX IF NOT EXISTS workspaces_project ON workspaces(project_id);",
        )?;
        // Databases from builds before `create_op` / `auto_branch` / `title_auto`.
        for (col, ty) in [
            ("create_op", "TEXT"),
            ("auto_branch", "INTEGER NOT NULL DEFAULT 0"),
            ("title_auto", "INTEGER NOT NULL DEFAULT 0"),
        ] {
            let has: bool = c.query_row(
                "SELECT COUNT(*) > 0 FROM pragma_table_info('workspaces') WHERE name=?1",
                [col],
                |r| r.get(0),
            )?;
            if !has {
                c.execute_batch(&format!("ALTER TABLE workspaces ADD COLUMN {col} {ty}"))?;
            }
        }
        c.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS workspaces_create_op ON workspaces(create_op)",
        )?;
        Ok(())
    })
}

const PROJECT_COLS: &str = "id, path, name, git, created_at";
const WS_COLS: &str =
    "id, project_id, kind, path, title, branch, archived, created_by_daemon, created_at, base";

fn project_row(r: &Row) -> rusqlite::Result<Project> {
    Ok(Project {
        id: r.get(0)?,
        path: r.get(1)?,
        name: r.get(2)?,
        git: r.get(3)?,
        created_at: r.get(4)?,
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
) -> ApiResult<(Project, Workspace)> {
    let now = now_ms();
    let p = Project {
        id: new_id("prj"),
        path: path.into(),
        name: name.into(),
        git,
        created_at: now,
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
    };
    let (pp, ww) = (p.clone(), w.clone());
    ctx.changes
        .write(move |tx| {
            tx.execute(
                "INSERT INTO projects (id, path, name, git, created_at) VALUES (?1,?2,?3,?4,?5)",
                params![pp.id, pp.path, pp.name, pp.git, pp.created_at],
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
}

/// Apply one field change; publishes the row when it changed. Returns the
/// current row either way.
pub async fn set_field(ctx: &Ctx, id: &str, field: WsField) -> ApiResult<Workspace> {
    let id = id.to_string();
    let found = ctx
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
            Ok(w)
        })
        .await
        .map_err(internal)?;
    found.ok_or_else(|| ApiError::not_found("no such workspace"))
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
