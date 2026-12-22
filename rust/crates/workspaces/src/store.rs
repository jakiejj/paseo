//! `projects` and `workspaces` tables, plus their collection topics.

use paseo_core::db::Migrations;
use paseo_core::ids::{new_id, now_ms};
use paseo_core::{ApiError, ApiResult, Ctx, internal};
use paseo_protocol::MessageOrigin;
use paseo_protocol::types::{
    Populate, Project, ProjectJj, Workspace, WorkspaceJjInfo, WorkspaceKind,
};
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
        // 4: jj (docs/jj.md): branches become bookmarks, worktrees jj workspaces.
        jj,
        // 5: when a client last opened the workspace (`workspace.open`).
        add_last_opened_at,
        // 6: what an archive took down, so unarchive can bring it back; who created it.
        add_archive_record,
        // 7: preserve the derived name across project renames and resets.
        add_custom_name,
        // 8: background workspaces: hidden from default listings until asked for.
        add_background,
        // 9: hidden workspaces, kept out of the app's sidebar until opened.
        add_hidden,
        // 10: Git placement for a managed directory, including a detached HEAD.
        add_local_checkout,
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

fn add_last_opened_at(c: &Connection) -> anyhow::Result<()> {
    let has: bool = c
        .prepare("SELECT 1 FROM pragma_table_info('workspaces') WHERE name = 'last_opened_at'")?
        .exists([])?;
    if !has {
        c.execute_batch("ALTER TABLE workspaces ADD COLUMN last_opened_at INTEGER;")?;
    }
    Ok(())
}

/// Step 6. `archived_at`: unix ms of the last archive. `archived_change`: the jj change a
/// daemon-made workspace is recreated on. `archived_agents`: JSON array of the agent ids the
/// archive took down. `origin`: JSON `MessageOrigin` of whoever created the workspace.
fn add_archive_record(c: &Connection) -> anyhow::Result<()> {
    for (name, ty) in [
        ("archived_at", "INTEGER"),
        ("archived_change", "TEXT"),
        ("archived_agents", "TEXT"),
        ("origin", "TEXT"),
    ] {
        let has: bool = c
            .prepare("SELECT 1 FROM pragma_table_info('workspaces') WHERE name = ?1")?
            .exists([name])?;
        if !has {
            c.execute_batch(&format!("ALTER TABLE workspaces ADD COLUMN {name} {ty};"))?;
        }
    }
    Ok(())
}

/// Step 9. Existing workspaces are shown.
fn add_hidden(c: &Connection) -> anyhow::Result<()> {
    let has: bool = c
        .prepare("SELECT 1 FROM pragma_table_info('workspaces') WHERE name = 'hidden'")?
        .exists([])?;
    if !has {
        c.execute_batch("ALTER TABLE workspaces ADD COLUMN hidden INTEGER NOT NULL DEFAULT 0;")?;
    }
    Ok(())
}

/// Step 8. Existing workspaces are foreground.
fn add_background(c: &Connection) -> anyhow::Result<()> {
    let has: bool = c
        .prepare("SELECT 1 FROM pragma_table_info('workspaces') WHERE name = 'background'")?
        .exists([])?;
    if !has {
        c.execute_batch(
            "ALTER TABLE workspaces ADD COLUMN background INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    Ok(())
}

fn add_custom_name(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch("ALTER TABLE projects ADD COLUMN custom_name TEXT;")?;
    Ok(())
}

fn add_local_checkout(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch("ALTER TABLE workspaces ADD COLUMN local_checkout TEXT")?;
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

/// Step 4. A git worktree's branch is a bookmark once its repo is
/// converted (`jj git init` imports branches), so `branch` carries over as
/// `bookmark`. The Main workspace's branch was whatever it had checked out,
/// usually trunk: never a default push target, so it goes.
fn jj(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "ALTER TABLE projects DROP COLUMN git;
         -- NULL: not a jj repo (a plain directory, or git not converted yet).
         ALTER TABLE projects ADD COLUMN jj_colocated INTEGER;
         ALTER TABLE workspaces RENAME COLUMN branch TO bookmark;
         ALTER TABLE workspaces RENAME COLUMN auto_branch TO auto_bookmark;
         ALTER TABLE workspaces DROP COLUMN base;
         -- NULL: no jj workspace (a plain directory, or a pre-jj git worktree).
         ALTER TABLE workspaces ADD COLUMN jj_name TEXT;
         ALTER TABLE workspaces ADD COLUMN jj_colocated INTEGER NOT NULL DEFAULT 0;
         -- `Populate` as JSON.
         ALTER TABLE workspaces ADD COLUMN populate TEXT;
         UPDATE workspaces SET kind='added' WHERE kind='worktree';
         UPDATE workspaces SET bookmark=NULL, auto_bookmark=0 WHERE kind='main';",
    )?;
    Ok(())
}

const PROJECT_COLS: &str =
    "id, path, COALESCE(custom_name, name), jj_colocated, created_at, remote, custom_name";
const WS_COLS: &str = "id, project_id, kind, path, title, bookmark, archived, created_by_daemon, created_at, jj_name, jj_colocated, populate, auto_archive_on_merge, favorite, last_opened_at, archived_at, origin, created_by, background, hidden, local_checkout";

fn project_row(r: &Row) -> rusqlite::Result<Project> {
    let remote: Option<String> = r.get(5)?;
    let path: String = r.get(1)?;
    Ok(Project {
        id: r.get(0)?,
        root_commit: crate::root::cached(&path),
        remotes: crate::root::remotes(&path),
        shallow: crate::root::shallow(&path),
        path,
        name: r.get(2)?,
        custom_name: r.get(6)?,
        jj: r
            .get::<_, Option<bool>>(3)?
            .map(|colocated| ProjectJj { colocated }),
        created_at: r.get(4)?,
        key: remote.as_deref().and_then(crate::remote::project_key),
        remote,
    })
}

fn ws_row(r: &Row) -> rusqlite::Result<Workspace> {
    let kind: String = r.get(2)?;
    let populate: Option<String> = r.get(11)?;
    Ok(Workspace {
        id: r.get(0)?,
        project_id: r.get(1)?,
        kind: if kind == "added" {
            WorkspaceKind::Added
        } else {
            WorkspaceKind::Main
        },
        path: r.get(3)?,
        title: r.get(4)?,
        bookmark: r.get(5)?,
        archived: r.get(6)?,
        local_checkout: r.get::<_, Option<String>>(20)?.map(|branch| {
            paseo_protocol::types::LocalCheckout {
                branch: (!branch.is_empty()).then_some(branch),
            }
        }),
        created_by_daemon: r.get(7)?,
        created_at: r.get(8)?,
        jj: r
            .get::<_, Option<String>>(9)?
            .map(|name| -> rusqlite::Result<WorkspaceJjInfo> {
                Ok(WorkspaceJjInfo {
                    name,
                    colocated: r.get(10)?,
                })
            })
            .transpose()?,
        populate: populate.and_then(|p| serde_json::from_str::<Populate>(&p).ok()),
        caches: Vec::new(),
        auto_archive_on_merge: r.get(12)?,
        favorite: r.get(13)?,
        last_opened_at: r.get(14)?,
        archived_at: r.get(15)?,
        origin: origin(r.get(16)?, r.get(17)?),
        background: r.get(18)?,
        hidden: r.get(19)?,
    })
}

/// The stored origin; a workspace an agent created before origins were recorded still names
/// that agent through `created_by`.
fn origin(stored: Option<String>, created_by: Option<String>) -> Option<MessageOrigin> {
    stored
        .and_then(|o| serde_json::from_str(&o).ok())
        .or_else(|| created_by.map(|agent| MessageOrigin::source("agent", agent)))
}

fn kind_str(k: WorkspaceKind) -> &'static str {
    match k {
        WorkspaceKind::Main => "main",
        WorkspaceKind::Added => "added",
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

/// Record what a reopen found: whether the project is a jj repo now, and its
/// normalized remote. Publishes the row when it changed, or when
/// `republish` (a derived field such as `root_commit` changed).
pub async fn refresh_project(
    ctx: &Ctx,
    id: &str,
    jj: Option<ProjectJj>,
    remote: Option<String>,
    republish: bool,
) -> ApiResult<Project> {
    let id = id.to_string();
    let colocated = jj.map(|j| j.colocated);
    let found = ctx
        .changes
        .write(move |tx| {
            let n = tx.execute(
                "UPDATE projects SET remote=?2, jj_colocated=?3 WHERE id=?1 AND (remote IS NOT ?2 OR jj_colocated IS NOT ?3)",
                params![id, remote, colocated],
            )?;
            let q = format!("SELECT {PROJECT_COLS} FROM projects WHERE id=?1");
            let p = tx.query_row(&q, [&id], project_row).optional()?;
            if let (Some(p), true) = (&p, n > 0 || republish) {
                tx.upsert(PROJECTS, p)?;
            }
            Ok(p)
        })
        .await
        .map_err(internal)?;
    found.ok_or_else(|| ApiError::not_found("no such project"))
}

pub async fn rename_project(ctx: &Ctx, id: String, name: Option<String>) -> ApiResult<Project> {
    ctx.changes
        .write(move |tx| {
            let name = name.as_deref().map(str::trim).filter(|n| !n.is_empty());
            let q =
                format!("UPDATE projects SET custom_name=?2 WHERE id=?1 RETURNING {PROJECT_COLS}");
            let project = tx
                .query_row(&q, params![id, name], project_row)
                .optional()?;
            if let Some(p) = &project {
                tx.upsert(PROJECTS, p)?;
            }
            Ok(project)
        })
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("no such project"))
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

/// Insert a project together with its Main workspace (`main_jj`: the jj
/// workspace at the project root).
pub async fn insert_project(
    ctx: &Ctx,
    path: &str,
    name: &str,
    main_jj: Option<WorkspaceJjInfo>,
    remote: Option<String>,
) -> ApiResult<(Project, Workspace)> {
    let now = now_ms();
    let p = Project {
        id: new_id("prj"),
        path: path.into(),
        name: name.into(),
        custom_name: None,
        jj: main_jj.as_ref().map(|j| ProjectJj {
            colocated: j.colocated,
        }),
        created_at: now,
        key: remote.as_deref().and_then(crate::remote::project_key),
        remote,
        root_commit: crate::root::cached(path),
        remotes: crate::root::remotes(path),
        shallow: crate::root::shallow(path),
    };
    let w = Workspace {
        id: new_id("wks"),
        project_id: p.id.clone(),
        kind: WorkspaceKind::Main,
        path: path.into(),
        title: name.into(),
        jj: main_jj,
        bookmark: None,
        populate: None,
        caches: Vec::new(),
        archived: false,
        local_checkout: None,
        created_by_daemon: false,
        created_at: now,
        auto_archive_on_merge: false,
        favorite: false,
        last_opened_at: None,
        archived_at: None,
        background: false,
        hidden: false,
        origin: paseo_core::origin::current(),
    };
    let (pp, ww) = (p.clone(), w.clone());
    ctx.changes
        .write(move |tx| {
            tx.execute(
                "INSERT INTO projects (id, path, name, jj_colocated, created_at, remote) VALUES (?1,?2,?3,?4,?5,?6)",
                params![pp.id, pp.path, pp.name, pp.jj.map(|j| j.colocated), pp.created_at, pp.remote],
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

/// Bind full ancestor paths, so e.g. /repo never matches /repo-copy. For
/// multiple workspaces at the same path use the same order as workspace_by_path.
pub(super) async fn active_workspace_containing(
    ctx: &Ctx,
    path: &std::path::Path,
) -> ApiResult<Option<Workspace>> {
    let ancestors =
        serde_json::to_string(&path.ancestors().collect::<Vec<_>>()).map_err(internal)?;
    let q = format!(
        "SELECT {WS_COLS} FROM workspaces
         WHERE archived=0 AND path IN (SELECT value FROM json_each(?1))
         ORDER BY length(path) DESC, created_at, rowid LIMIT 1"
    );
    ctx.db
        .call(move |c| {
            Ok(c.prepare_cached(&q)?
                .query_row([ancestors], ws_row)
                .optional()?)
        })
        .await
        .map_err(internal)
}

/// The workspace at `path`, archived or not.
pub async fn workspace_by_path(ctx: &Ctx, path: &str) -> ApiResult<Option<Workspace>> {
    let path = path.to_string();
    let q = format!(
        "SELECT {WS_COLS} FROM workspaces WHERE path=?1 ORDER BY archived, created_at, rowid LIMIT 1"
    );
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
    /// The bookmark name is a generated placeholder that autoname may rename.
    pub auto_bookmark: bool,
    /// The title is a placeholder the daemon picked, which autoname may replace.
    pub title_auto: bool,
}

fn insert_ws_row(c: &rusqlite::Connection, w: &Workspace, x: &Insert) -> rusqlite::Result<usize> {
    c.execute(
        "INSERT INTO workspaces (id, project_id, kind, path, title, bookmark, archived, created_by_daemon, created_at, created_by, jj_name, jj_colocated, populate, create_op, auto_bookmark, title_auto, origin, background, hidden)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
        params![
            w.id,
            w.project_id,
            kind_str(w.kind),
            w.path,
            w.title,
            w.bookmark,
            w.archived,
            w.created_by_daemon,
            w.created_at,
            x.created_by,
            w.jj.as_ref().map(|j| &j.name),
            w.jj.as_ref().is_some_and(|j| j.colocated),
            w.populate.map(|p| json!(p).to_string()),
            x.create_op,
            x.auto_bookmark,
            x.title_auto,
            w.origin.as_ref().map(|o| json!(o).to_string()),
            w.background,
            w.hidden
        ],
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
    ManagedCheckout {
        checkout: Option<paseo_protocol::types::LocalCheckout>,
        jj: Option<WorkspaceJjInfo>,
    },
    /// A title someone chose; autoname never replaces it.
    Title(String),
    /// Autoname's title: set only while the title is still the placeholder
    /// `old` and the workspace is active. Once set it is no placeholder.
    AutoTitle {
        title: String,
        old: String,
    },
    Bookmark(String),
    /// Archived at `at` (unix ms), taking down agents `agents`. Only an active workspace
    /// changes: archiving again keeps the first archive's record.
    Archive {
        at: i64,
        agents: Vec<String>,
    },
    /// Active again; the archive record is cleared.
    Unarchived,
    /// A client opened the workspace at this time (unix ms).
    LastOpened(i64),
    /// The jj workspace behind it (its name changes on autoname, and a Main
    /// workspace gains one when its repo is converted).
    Jj(Option<WorkspaceJjInfo>),
    /// Archive when the workspace's pull request merges (paseo-forge watches it).
    AutoArchiveOnMerge(bool),
    /// Starred (Favorites group).
    Favorite(bool),
    /// Kept out of the app's sidebar.
    Hidden(bool),
}

/// Apply one field change; publishes the row when it changed. Returns the
/// current row either way.
pub async fn set_field(ctx: &Ctx, id: &str, field: WsField) -> ApiResult<Workspace> {
    let id = id.to_string();
    let found = ctx
        .changes
        .write(move |tx| {
            let n = match &field {
                WsField::ManagedCheckout{checkout,jj} => {
                    // NULL is no repository. The empty string denotes a detached HEAD.
                    let branch = checkout.as_ref().map(|c|c.branch.as_deref().unwrap_or_default());
                    let name = jj.as_ref().map(|j|&j.name);
                    let colocated = jj.as_ref().is_some_and(|j|j.colocated);
                    tx.execute("UPDATE workspaces SET local_checkout=?2,jj_name=?3,jj_colocated=?4
                      WHERE id=?1 AND archived=0 AND project_id='' AND
                        (local_checkout IS NOT ?2 OR jj_name IS NOT ?3 OR jj_colocated<>?4)",
                      params![id,branch,name,colocated])?
                }
                WsField::Title(t) => tx.execute(
                    "UPDATE workspaces SET title=?2, title_auto=0 WHERE id=?1 AND (title<>?2 OR title_auto=1)",
                    params![id, t],
                )?,
                WsField::AutoTitle { title, old } => tx.execute(
                    "UPDATE workspaces SET title=?2, title_auto=0 WHERE id=?1 AND title=?3 AND title_auto=1 AND archived=0",
                    params![id, title, old],
                )?,
                WsField::Bookmark(b) => tx.execute(
                    "UPDATE workspaces SET bookmark=?2 WHERE id=?1 AND bookmark IS NOT ?2",
                    params![id, b],
                )?,
                WsField::Jj(j) => {
                    let (name, colocated) = (j.as_ref().map(|j| &j.name), j.as_ref().is_some_and(|j| j.colocated));
                    tx.execute(
                        "UPDATE workspaces SET jj_name=?2, jj_colocated=?3 WHERE id=?1 AND (jj_name IS NOT ?2 OR jj_colocated<>?3)",
                        params![id, name, colocated],
                    )?
                }
                WsField::AutoArchiveOnMerge(a) => tx.execute(
                    "UPDATE workspaces SET auto_archive_on_merge=?2 WHERE id=?1 AND auto_archive_on_merge<>?2",
                    params![id, a],
                )?,
                WsField::Favorite(f) => tx.execute(
                    "UPDATE workspaces SET favorite=?2 WHERE id=?1 AND favorite<>?2",
                    params![id, f],
                )?,
                WsField::Hidden(h) => tx.execute(
                    "UPDATE workspaces SET hidden=?2 WHERE id=?1 AND hidden<>?2",
                    params![id, h],
                )?,
                // At most once a minute: a write inside the minute changes no row, so it
                // neither persists nor publishes.
                WsField::LastOpened(at) => tx.execute(
                    "UPDATE workspaces SET last_opened_at=?2 WHERE id=?1
                     AND (last_opened_at IS NULL OR last_opened_at <= ?2 - 60000)",
                    params![id, at],
                )?,
                WsField::Archive { at, agents } => tx.execute(
                    "UPDATE workspaces SET archived=1, archived_at=?2, archived_agents=?3, archived_change=NULL
                     WHERE id=?1 AND archived=0",
                    params![id, at, json!(agents).to_string()],
                )?,
                WsField::Unarchived => tx.execute(
                    "UPDATE workspaces SET archived=0, archived_at=NULL, archived_change=NULL, archived_agents=NULL
                     WHERE id=?1 AND archived<>0",
                    [&id],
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

/// What an archive took down, kept until the workspace is active again.
#[derive(Debug, Default)]
pub struct ArchiveRecord {
    /// The jj change a daemon-made workspace is recreated on.
    pub change: Option<String>,
    /// The agents the archive archived; `None` when nothing was recorded: the workspace is
    /// active, or an archive from before the daemon recorded them.
    pub agents: Option<Vec<String>>,
}

pub async fn archive_record(ctx: &Ctx, id: &str) -> ApiResult<ArchiveRecord> {
    let id = id.to_string();
    let row: Option<(Option<String>, Option<String>)> = ctx
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT archived_change, archived_agents FROM workspaces WHERE id=?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
        })
        .await
        .map_err(internal)?;
    let (change, agents) = row.ok_or_else(|| ApiError::not_found("no such workspace"))?;
    Ok(ArchiveRecord {
        change,
        agents: agents.map(|a| serde_json::from_str(&a).unwrap_or_default()),
    })
}

/// Record the change an archived workspace is recreated on. Clients never see it, so
/// nothing is published.
pub async fn set_archived_change(ctx: &Ctx, id: &str, change: &str) -> ApiResult<()> {
    let (id, change) = (id.to_string(), change.to_string());
    ctx.db
        .call(move |c| {
            c.execute(
                "UPDATE workspaces SET archived_change=?2 WHERE id=?1 AND archived=1",
                [&id, &change],
            )?;
            Ok(())
        })
        .await
        .map_err(internal)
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

/// Take the right to rename workspace `id`'s placeholder bookmark
/// `bookmark`: true once, while the bookmark is still that placeholder and
/// the workspace is active.
pub async fn claim_auto_bookmark(ctx: &Ctx, id: &str, bookmark: &str) -> ApiResult<bool> {
    let (id, bookmark) = (id.to_string(), bookmark.to_string());
    ctx.db
        .call(move |c| {
            Ok(c.execute(
                "UPDATE workspaces SET auto_bookmark=0 WHERE id=?1 AND bookmark=?2 AND auto_bookmark=1 AND archived=0",
                [&id, &bookmark],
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
/// title or bookmark is still a placeholder.
pub async fn has_placeholder(ctx: &Ctx, id: &str) -> ApiResult<bool> {
    let id = id.to_string();
    ctx.db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT 1 FROM workspaces WHERE id=?1 AND archived=0 AND (title_auto=1 OR auto_bookmark=1)",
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

/// One workspace read from the host database at `path` without taking a
/// writer: for a process that does not own that database, such as the agent
/// session holder, which keeps workspace references by stable id.
pub fn read_workspace(path: &std::path::Path, id: &str) -> ApiResult<Workspace> {
    paseo_core::db::read_host(path, |c| {
        let q = format!("SELECT {WS_COLS} FROM workspaces WHERE id=?1");
        c.query_row(&q, [id], ws_row).optional()
    })
    .map_err(internal)?
    .ok_or_else(|| ApiError::not_found("no such workspace"))
}

/// [`created_by`] from the host database at `path`, read without a writer:
/// for the agent holder, which does not own the workspaces.
pub fn read_created_by(path: &std::path::Path, id: &str, agent: &str) -> ApiResult<bool> {
    paseo_core::db::read_host(path, |c| {
        c.query_row(
            "SELECT 1 FROM workspaces WHERE id=?1 AND created_by=?2",
            [id, agent],
            |_| Ok(()),
        )
        .optional()
        .map(|found| found.is_some())
    })
    .map_err(internal)
}

/// Workspaces, optionally for one project. `archived = None` lists all.
pub async fn workspaces(
    ctx: &Ctx,
    project_id: Option<String>,
    archived: Option<bool>,
) -> ApiResult<Vec<Workspace>> {
    let q = format!(
        "SELECT {WS_COLS} FROM workspaces WHERE (?1 IS NULL OR project_id=?1) AND (?2 IS NULL OR archived=?2)
         ORDER BY created_at, rowid"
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
        .filter(|w| w.kind == WorkspaceKind::Main)
        // Opening a directory should not resurrect archived sessions when a sibling is active.
        .min_by_key(|w| w.archived)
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
        jj(&c)?;
        add_last_opened_at(&c)?;
        add_archive_record(&c)?;
        add_custom_name(&c)?;
        add_archive_record(&c)?;
        add_background(&c)?;
        add_hidden(&c)?;
        add_local_checkout(&c)?;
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

    #[test]
    fn a_database_gains_background_and_keeps_it_once() -> anyhow::Result<()> {
        let c = Connection::open_in_memory()?;
        baseline(&c)?;
        add_favorite(&c)?;
        jj(&c)?;
        add_last_opened_at(&c)?;
        add_archive_record(&c)?;
        add_custom_name(&c)?;
        assert!(!columns(&c)?.contains(&"background".to_string()));
        add_background(&c)?;
        add_background(&c)?;
        assert_eq!(
            columns(&c)?.iter().filter(|n| *n == "background").count(),
            1
        );
        // Existing rows read as visible workspaces.
        c.execute_batch(
            "INSERT INTO projects (id, path, name, created_at) VALUES ('p', '/p', 'p', 0);
             INSERT INTO workspaces (id, project_id, kind, path, title, archived, created_by_daemon, created_at, favorite, auto_archive_on_merge)
             VALUES ('w', 'p', 'main', '/p', 'p', 0, 0, 0, 0, 0);",
        )?;
        let background: bool = c.query_row(
            &format!("SELECT background FROM workspaces WHERE id='w'"),
            [],
            |r| r.get(0),
        )?;
        assert!(!background);
        Ok(())
    }

    #[test]
    fn a_database_gains_hidden_and_keeps_it_once() -> anyhow::Result<()> {
        let c = Connection::open_in_memory()?;
        baseline(&c)?;
        add_favorite(&c)?;
        jj(&c)?;
        add_last_opened_at(&c)?;
        add_archive_record(&c)?;
        add_custom_name(&c)?;
        add_background(&c)?;
        assert!(!columns(&c)?.contains(&"hidden".to_string()));
        add_hidden(&c)?;
        add_hidden(&c)?;
        assert_eq!(columns(&c)?.iter().filter(|n| *n == "hidden").count(), 1);
        add_local_checkout(&c)?;
        c.prepare(&format!("SELECT {WS_COLS} FROM workspaces"))?;
        // Existing rows read as shown in the sidebar.
        c.execute_batch(
            "INSERT INTO projects (id, path, name, created_at) VALUES ('p', '/p', 'p', 0);
             INSERT INTO workspaces (id, project_id, kind, path, title, archived, created_by_daemon, created_at, favorite, auto_archive_on_merge)
             VALUES ('w', 'p', 'main', '/p', 'p', 0, 0, 0, 0, 0);",
        )?;
        let hidden: bool = c.query_row("SELECT hidden FROM workspaces WHERE id='w'", [], |r| {
            r.get(0)
        })?;
        assert!(!hidden);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A v3.0 store: a worktree's branch becomes its bookmark, Main's goes,
    /// and nothing has a jj workspace until the repo is opened again.
    #[test]
    fn jj_step_carries_branches_over_as_bookmarks() -> anyhow::Result<()> {
        let c = Connection::open_in_memory()?;
        baseline(&c)?;
        c.execute_batch(
            "INSERT INTO projects (id, path, name, git, created_at) VALUES ('prj_1', '/r', 'r', 1, 1);
             INSERT INTO workspaces (id, project_id, kind, path, title, branch, created_at, base, auto_branch)
               VALUES ('wks_m', 'prj_1', 'main', '/r', 'r', 'main', 1, NULL, 0),
                      ('wks_w', 'prj_1', 'worktree', '/w', 'w', 'feat/x', 2, 'main', 1);",
        )?;
        add_favorite(&c)?;
        jj(&c)?;
        add_last_opened_at(&c)?;
        add_archive_record(&c)?;
        add_custom_name(&c)?;
        add_background(&c)?;
        add_hidden(&c)?;
        add_local_checkout(&c)?;
        let p = c.query_row(
            &format!("SELECT {PROJECT_COLS} FROM projects"),
            [],
            project_row,
        )?;
        assert_eq!(p.jj, None);
        let q = format!("SELECT {WS_COLS} FROM workspaces ORDER BY created_at");
        let ws = c
            .prepare(&q)?
            .query_map([], ws_row)?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(ws[0].kind, WorkspaceKind::Main);
        assert_eq!(ws[0].bookmark, None);
        assert_eq!(ws[1].kind, WorkspaceKind::Added);
        assert_eq!(ws[1].bookmark.as_deref(), Some("feat/x"));
        assert_eq!(ws[1].jj, None);
        let auto: bool = c.query_row(
            "SELECT auto_bookmark FROM workspaces WHERE id='wks_w'",
            [],
            |r| r.get(0),
        )?;
        assert!(auto);
        Ok(())
    }
}
