//! Operations and checkpoints (docs/jj.md, "Checkpoints are operations").
//!
//! Every jj command, snapshots included, is already an operation that can be
//! restored. A checkpoint is an operation Paseo labelled, by hand
//! (`jj.op.label`) or at the end of an agent turn. The label row keeps the
//! workspace's `@` commit at that operation, so a workspace-scope restore
//! never replays `--at-op`.
//!
//! - `jj.op.log` / the `jj.ops` topic: the op log with labels attached.
//! - `jj.op.restore`: `workspace` scope makes a new change on top of `@` with
//!   the workspace's files at that operation; `repo` scope is `jj op restore`,
//!   refused while it would rewind another workspace or a bookmark.
//! - `jj.op.revert`: undo one operation.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use notify::{RecursiveMode, Watcher};
use paseo_core::Permission;
use paseo_core::ids::now_ms;
use paseo_core::protocol::CollectionChange;
use paseo_core::{ApiError, ApiResult, Caller, Ctx, Done, MethodOpts, Registry, internal, lock};
use rusqlite::{Connection, Row, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::status::{snapshot, write};
use super::watch::op_heads_dir;
use super::{JjWs, Vcs, jj_ws};
use crate::store;

pub const TOPIC: &str = "jj.ops";
/// Operations in the `jj.ops` snapshot.
const TOPIC_LIMIT: usize = 500;
/// Default `jj.op.log` length.
const LOG_LIMIT: usize = 100;
/// Operations read per `jj op log` call while filtering by workspace.
const PAGE: usize = 200;
/// Most operations a workspace-scope `jj.op.log` looks through.
const MAX_SCAN: usize = 5000;
const MAX_LABEL: usize = 200;
/// The daemon's `operation.username`; agents run jj as their agent id.
const DAEMON_USER: &str = "paseo";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    /// A user or a `jj.op.label` call.
    Manual,
    /// The end of an agent turn.
    Turn,
}

impl OperationKind {
    fn as_str(self) -> &'static str {
        match self {
            OperationKind::Manual => "manual",
            OperationKind::Turn => "turn",
        }
    }
}

/// One entry in the repo's op log, with Paseo's label when it has one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Operation {
    pub id: String,
    /// The 12-character prefix jj prints.
    pub short_id: String,
    pub parents: Vec<String>,
    /// jj's own description, e.g. `commit 48e88d12...`, `snapshot working copy`.
    pub description: String,
    /// The jj workspace the operation ran in; absent for repo-level ones.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub workspace_name: String,
    /// An agent id, `paseo`, or the user's name.
    pub username: String,
    /// The agent that ran it, or whose turn the checkpoint ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// When the operation finished, in ms since the epoch.
    pub at: i64,
    pub is_snapshot: bool,
    /// The command line jj recorded (`attributes.args`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Set when the operation is a checkpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<OperationKind>,
}

/// A row of `jj_op_labels`: workspace `workspace_id` at operation `op_id`.
#[derive(Debug, Clone)]
struct Label {
    op_id: String,
    project_id: String,
    workspace_id: String,
    /// The workspace's `@` commit at the operation.
    wc_commit_id: String,
    label: Option<String>,
    kind: OperationKind,
    agent_id: Option<String>,
    /// For turn checkpoints: the timeline rev of the turn's end.
    turn_rev: Option<u64>,
    created_at: i64,
}

fn entry(op: paseo_jj::Operation, label: Option<&Label>) -> Operation {
    let agent_id = label
        .and_then(|l| l.agent_id.clone())
        .or_else(|| is_agent_id(&op.username).then(|| op.username.clone()));
    Operation {
        id: op.id,
        short_id: op.short_id,
        parents: op.parents,
        description: op.description,
        workspace_name: op.workspace_name,
        username: op.username,
        agent_id,
        at: op.at,
        is_snapshot: op.is_snapshot,
        args: op.args,
        label: label.and_then(|l| l.label.clone()),
        kind: label.map(|l| l.kind),
    }
}

/// The shim sets `operation.username` to the agent id (`agt_...`).
fn is_agent_id(user: &str) -> bool {
    user != DAEMON_USER && user.starts_with("agt_")
}

// ---------------------------------------------------------------- store

/// Migration step: the `jj_op_labels` table. One row per (operation,
/// workspace): two workspaces can label the same operation when neither
/// snapshot recorded anything new.
pub(crate) fn migrate(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS jj_op_labels (
            op_id TEXT NOT NULL,
            project_id TEXT NOT NULL,
            workspace_id TEXT NOT NULL,
            wc_commit_id TEXT NOT NULL,
            label TEXT,
            -- `manual` or `turn`.
            kind TEXT NOT NULL,
            agent_id TEXT,
            -- Turn checkpoints: the timeline rev of the turn's end item.
            turn_rev INTEGER,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (op_id, workspace_id));
         CREATE INDEX IF NOT EXISTS jj_op_labels_project ON jj_op_labels(project_id);
         CREATE INDEX IF NOT EXISTS jj_op_labels_turn ON jj_op_labels(agent_id, turn_rev);",
    )?;
    Ok(())
}

const COLS: &str =
    "op_id, project_id, workspace_id, wc_commit_id, label, kind, agent_id, turn_rev, created_at";

fn sqlite_turn_rev(turn_rev: Option<u64>) -> ApiResult<Option<i64>> {
    turn_rev
        .map(i64::try_from)
        .transpose()
        .map_err(|_| internal("turn revision exceeds the SQLite INTEGER range"))
}

fn turn_rev_from_sqlite(turn_rev: Option<i64>) -> rusqlite::Result<Option<u64>> {
    turn_rev.map(u64::try_from).transpose().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            7,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}

fn row(r: &Row) -> rusqlite::Result<Label> {
    let kind: String = r.get(5)?;
    let turn_rev = turn_rev_from_sqlite(r.get(7)?)?;
    Ok(Label {
        op_id: r.get(0)?,
        project_id: r.get(1)?,
        workspace_id: r.get(2)?,
        wc_commit_id: r.get(3)?,
        label: r.get(4)?,
        kind: if kind == "turn" {
            OperationKind::Turn
        } else {
            OperationKind::Manual
        },
        agent_id: r.get(6)?,
        turn_rev,
        created_at: r.get(8)?,
    })
}

/// Insert or update a label. A manual label replaces the row's label and
/// makes it manual; a turn label only adds its agent and rev, so a checkpoint
/// the user named keeps its name.
async fn upsert(ctx: &Ctx, l: Label) -> ApiResult<Label> {
    let l2 = l.clone();
    let turn_rev = sqlite_turn_rev(l2.turn_rev)?;
    let on_conflict = match l.kind {
        OperationKind::Manual => "label=excluded.label, kind='manual'",
        OperationKind::Turn => "agent_id=excluded.agent_id, turn_rev=excluded.turn_rev",
    };
    let stored = ctx
        .db
        .call(move |db| {
            db.execute(
                &format!(
                    "INSERT INTO jj_op_labels ({COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT(op_id, workspace_id) DO UPDATE SET {on_conflict}"
                ),
                params![
                    l2.op_id,
                    l2.project_id,
                    l2.workspace_id,
                    l2.wc_commit_id,
                    l2.label,
                    l2.kind.as_str(),
                    l2.agent_id,
                    turn_rev,
                    l2.created_at
                ],
            )?;
            Ok(db.query_row(
                &format!("SELECT {COLS} FROM jj_op_labels WHERE op_id=?1 AND workspace_id=?2"),
                params![l2.op_id, l2.workspace_id],
                row,
            )?)
        })
        .await
        .map_err(internal)?;
    Ok(stored)
}

async fn query(ctx: &Ctx, sql: &'static str, key: String) -> ApiResult<Vec<Label>> {
    ctx.db
        .call(move |db| {
            Ok(db
                .prepare(&format!("SELECT {COLS} FROM jj_op_labels WHERE {sql}"))?
                .query_map([&key], row)?
                .collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .map_err(internal)
}

/// A project's labels by operation id. Where two workspaces labelled one
/// operation, `prefer`'s row wins.
async fn labels(
    ctx: &Ctx,
    project_id: &str,
    prefer: Option<&str>,
) -> ApiResult<HashMap<String, Label>> {
    let mut by_op: HashMap<String, Label> = HashMap::new();
    for l in query(ctx, "project_id=?1", project_id.into()).await? {
        if project_id.is_empty() && prefer != Some(l.workspace_id.as_str()) {
            continue;
        }
        let keep = match by_op.get(&l.op_id) {
            None => true,
            Some(_) => prefer == Some(l.workspace_id.as_str()),
        };
        if keep {
            by_op.insert(l.op_id.clone(), l);
        }
    }
    Ok(by_op)
}

async fn label_of(ctx: &Ctx, op_id: &str, workspace_id: &str) -> ApiResult<Option<Label>> {
    Ok(query(ctx, "op_id=?1", op_id.into())
        .await?
        .into_iter()
        .find(|l| l.workspace_id == workspace_id))
}

/// Drop the labels of an archived workspace. The operations stay in the repo.
pub(crate) async fn forget_workspace(ctx: &Ctx, workspace_id: &str) {
    let id = workspace_id.to_string();
    let res = ctx
        .db
        .call(move |db| {
            db.execute("DELETE FROM jj_op_labels WHERE workspace_id=?1", [&id])?;
            Ok(())
        })
        .await;
    if let Err(e) = res {
        tracing::warn!(workspace_id = %workspace_id, "op labels: {e}");
    }
}

// ---------------------------------------------------------------- jj reads

/// Up to `limit` operations, newest first, starting at `at` (inclusive) or
/// the current operation.
async fn read_ops(
    ws: &paseo_jj::Workspace,
    at: Option<&str>,
    limit: usize,
) -> ApiResult<Vec<paseo_jj::Operation>> {
    let mut args = vec![
        "op".to_string(),
        "log".into(),
        "--no-graph".into(),
        format!("--limit={limit}"),
        "--template".into(),
        paseo_jj::template::OPERATION.into(),
    ];
    if let Some(at) = at {
        args.push(format!("--at-operation={at}"));
    }
    let out = ws.read().run(&args).await.map_err(op_error)?;
    paseo_jj::template::parse_operations(&out)
}

/// The operation `id` (a full id or a unique prefix) names.
async fn read_op(ws: &paseo_jj::Workspace, id: &str) -> ApiResult<paseo_jj::Operation> {
    check_op_id(id)?;
    read_ops(ws, Some(id), 1)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| ApiError::not_found(format!("no operation {id}")))
}

/// The repo's current operation.
async fn head(ws: &paseo_jj::Workspace) -> ApiResult<paseo_jj::Operation> {
    read_ops(ws, None, 1)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| internal("jj op log printed no operation"))
}

/// The workspace's `@` commit at operation `op`; `None` when the workspace
/// didn't exist then.
async fn wc_commit_at(ws: &paseo_jj::Workspace, op: &str) -> ApiResult<Option<String>> {
    let out = ws
        .read()
        .output(&[
            "log".to_string(),
            "--no-graph".into(),
            "--revisions=@".into(),
            "--template=commit_id".into(),
            format!("--at-operation={op}"),
        ])
        .await;
    match out {
        Ok(o) => Ok(Some(String::from_utf8_lossy(&o.stdout).trim().to_string())),
        Err(e) if stderr(&e).contains("working-copy commit") => Ok(None),
        Err(e) => Err(op_error(e)),
    }
}

/// Every workspace's `@` commit by jj workspace name, now or at `op`.
async fn working_copies(
    ws: &paseo_jj::Workspace,
    op: Option<&str>,
) -> ApiResult<HashMap<String, String>> {
    let mut args = vec![
        "workspace".to_string(),
        "list".into(),
        "--template".into(),
        r#"json(name) ++ " " ++ target.commit_id() ++ "\n""#.into(),
    ];
    if let Some(op) = op {
        args.push(format!("--at-operation={op}"));
    }
    let out = ws.read().run(&args).await.map_err(op_error)?;
    parse_named(&out)
}

/// Every local bookmark's targets (comma-joined commit ids), now or at `op`.
async fn bookmark_targets(
    ws: &paseo_jj::Workspace,
    op: Option<&str>,
) -> ApiResult<HashMap<String, String>> {
    let mut args = vec![
        "bookmark".to_string(),
        "list".into(),
        "--template".into(),
        r#"if(remote, "", json(name) ++ " " ++ self.added_targets().map(|c| c.commit_id()).join(",") ++ "\n")"#.into(),
    ];
    if let Some(op) = op {
        args.push(format!("--at-operation={op}"));
    }
    let out = ws.read().run(&args).await.map_err(op_error)?;
    parse_named(&out)
}

/// Lines of `<json string> <value>`.
fn parse_named(out: &str) -> ApiResult<HashMap<String, String>> {
    out.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            let (name, value) = line
                .rsplit_once(' ')
                .ok_or_else(|| internal(format!("unexpected jj output {line:?}")))?;
            let name: String = serde_json::from_str(name).map_err(internal)?;
            Ok((name, value.to_string()))
        })
        .collect()
}

/// Keys whose values differ between `a` and `b`, including keys only one has.
fn changed(a: &HashMap<String, String>, b: &HashMap<String, String>) -> Vec<String> {
    let mut out: Vec<String> = a
        .keys()
        .chain(b.keys())
        .filter(|k| a.get(*k) != b.get(*k))
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    out.sort();
    out
}

pub(crate) fn stderr(e: &ApiError) -> &str {
    e.data
        .as_ref()
        .and_then(|d| d.get("stderr"))
        .and_then(|s| s.as_str())
        .unwrap_or_default()
}

/// jj's answers about a bad operation id are the caller's: an unknown id is
/// `not_found`, an ambiguous or malformed one `bad_request`.
fn op_error(e: ApiError) -> ApiError {
    let err = stderr(&e);
    let code = if err.contains("No operation ID matching") {
        paseo_protocol::code::NOT_FOUND
    } else if err.contains("is ambiguous") {
        paseo_protocol::code::BAD_REQUEST
    } else {
        return e;
    };
    ApiError {
        code: code.to_string(),
        ..e
    }
}

/// Operation ids are hex; anything else never reaches jj's argument parser.
fn check_op_id(id: &str) -> ApiResult<()> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(ApiError::bad_request(format!(
            "invalid operation id {id:?}"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------- operations

/// Serialize restores and labels across every workspace sharing this checkout.
fn ws_lock(path: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
        LazyLock::new(Mutex::default);
    lock(&LOCKS).entry(path.to_string()).or_default().clone()
}

fn active(jw: &JjWs) -> ApiResult<()> {
    if jw.w.archived {
        return Err(ApiError::conflict("the workspace is archived"));
    }
    Ok(())
}

/// Publish `op` on the project's `jj.ops` topic.
async fn publish(ctx: &Ctx, project_id: &str, op: &Operation) {
    let delta = match serde_json::to_value(CollectionChange::Upsert { item: op }) {
        Ok(d) => d,
        Err(e) => return tracing::warn!("serialize jj.ops: {e}"),
    };
    if let Err(e) = ctx.changes.emit(TOPIC, project_id, delta).await {
        tracing::warn!("emit jj.ops: {e}");
    }
}

/// What a new label records besides the operation.
struct NewLabel {
    label: Option<String>,
    kind: OperationKind,
    agent_id: Option<String>,
    turn_rev: Option<u64>,
}

/// Snapshot, then label the current operation for this workspace. The
/// caller holds the workspace lock.
async fn label_now(ctx: &Ctx, jw: &JjWs, n: NewLabel) -> ApiResult<Operation> {
    snapshot(&jw.ws).await?;
    let op = head(&jw.ws).await?;
    let wc_commit_id = wc_commit_at(&jw.ws, &op.id)
        .await?
        .ok_or_else(|| internal("the workspace has no working copy"))?;
    let stored = upsert(
        ctx,
        Label {
            op_id: op.id.clone(),
            project_id: jw.w.project_id.clone(),
            workspace_id: jw.w.id.clone(),
            wc_commit_id,
            label: n
                .label
                .map(|l| l.trim().chars().take(MAX_LABEL).collect::<String>())
                .filter(|l| !l.is_empty()),
            kind: n.kind,
            agent_id: n.agent_id,
            turn_rev: n.turn_rev,
            created_at: now_ms(),
        },
    )
    .await?;
    let e = entry(op, Some(&stored));
    publish(ctx, &jw.w.project_id, &e).await;
    tracing::info!(workspace_id = %jw.w.id, op = %e.short_id, kind = stored.kind.as_str(), "operation labelled");
    Ok(e)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JjOpScope {
    /// Only this workspace's operations, or its files.
    #[default]
    Workspace,
    /// The whole repo.
    Repo,
}

/// The op log, newest first, with labels. `workspace` scope keeps the
/// operations that ran in this workspace and the ones labelled for it.
async fn op_log(
    ctx: &Ctx,
    jw: &JjWs,
    scope: JjOpScope,
    limit: usize,
    before: Option<&str>,
) -> ApiResult<Vec<Operation>> {
    if let Some(b) = before {
        check_op_id(b)?;
    }
    let labels = labels(ctx, &jw.w.project_id, Some(&jw.w.id)).await?;
    let name = jw.ws.name().to_string();
    let keep = |op: &paseo_jj::Operation| match scope {
        JjOpScope::Repo => true,
        JjOpScope::Workspace => {
            op.workspace_name == name
                || labels
                    .get(&op.id)
                    .is_some_and(|l| l.workspace_id == jw.w.id)
        }
    };
    let mut out = vec![];
    let mut at = before.map(String::from);
    // `--at-operation` lists that operation first; it is the previous page's
    // last (or `before`), so it is skipped.
    let mut skip = at.clone();
    let mut scanned = 0;
    loop {
        let page = read_ops(&jw.ws, at.as_deref(), PAGE).await?;
        let full = page.len() == PAGE;
        scanned += page.len();
        let last = page.last().map(|o| o.id.clone());
        for op in page {
            if skip.as_deref().is_some_and(|s| op.id.starts_with(s)) {
                skip = None;
                continue;
            }
            if keep(&op) {
                let l = labels.get(&op.id);
                out.push(entry(op, l));
                if out.len() == limit {
                    return Ok(out);
                }
            }
        }
        if !full || scanned >= MAX_SCAN {
            return Ok(out);
        }
        at = last.clone();
        skip = last;
    }
}

/// Agents of the workspace that are in a turn, through the agent interface;
/// a build without agents has none.
pub(crate) async fn running_agents(ctx: &Ctx, workspace_id: &str) -> ApiResult<Vec<String>> {
    use paseo_core::agent_api::AgentApi;
    match ctx
        .agent_list(&Caller::Internal, Some(workspace_id), Some(false))
        .await
    {
        Ok(all) => Ok(all
            .into_iter()
            .filter(|a| matches!(a.status.as_str(), "running" | "blocked"))
            .map(|a| a.id)
            .collect()),
        Err(e) if e.code == paseo_protocol::code::UNKNOWN_METHOD => Ok(vec![]),
        Err(e) => Err(e),
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct JjOpRestored {
    /// The operation the restore made.
    pub op: Operation,
    /// The operation right before the restore; restoring it undoes the restore.
    pub before: Operation,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct JjOpReverted {
    pub op: Operation,
}

async fn restore(ctx: &Ctx, jw: &JjWs, p: JjOpRestoreParams) -> ApiResult<JjOpRestored> {
    active(jw)?;
    let guard = ws_lock(&jw.w.path);
    let _guard = guard.lock().await;
    let mut running = Vec::new();
    for peer in crate::store::workspaces(ctx, Some(jw.w.project_id.clone()), Some(false)).await? {
        if peer.path == jw.w.path {
            running.extend(running_agents(ctx, &peer.id).await?);
        }
    }
    if !running.is_empty() {
        return Err(ApiError::conflict(format!(
            "agents are running a turn in this workspace: {}",
            running.join(", ")
        ))
        .with_data(json!({ "agents": running })));
    }
    let target = read_op(&jw.ws, &p.op_id).await?;
    snapshot(&jw.ws).await?;
    let before = head(&jw.ws).await?;
    match p.scope {
        JjOpScope::Workspace => restore_files(ctx, jw, &target.id).await?,
        JjOpScope::Repo => {
            if !p.force {
                refuse_if_others_move(jw, &target.id).await?;
            }
            write(&jw.ws, &["op", "restore", target.id.as_str()]).await?;
        }
    }
    let op = head(&jw.ws).await?;
    let labels = labels(ctx, &jw.w.project_id, Some(&jw.w.id)).await?;
    tracing::info!(workspace_id = %jw.w.id, target = %target.short_id, scope = ?p.scope, "operation restored");
    Ok(JjOpRestored {
        before: {
            let l = labels.get(&before.id);
            entry(before, l)
        },
        op: {
            let l = labels.get(&op.id);
            entry(op, l)
        },
    })
}

/// Workspace scope: a change on top of `@` whose files are the workspace's
/// files at `op`. The stack and every other workspace stay as they are. An
/// empty, undescribed `@` takes the files itself instead of growing the
/// stack by an empty change.
async fn restore_files(ctx: &Ctx, jw: &JjWs, op: &str) -> ApiResult<()> {
    let wc = match label_of(ctx, op, &jw.w.id).await? {
        Some(l) => l.wc_commit_id,
        None => wc_commit_at(&jw.ws, op).await?.ok_or_else(|| {
            ApiError::failed_precondition("this workspace did not exist at that operation")
        })?,
    };
    let at = jw.ws.log("@", 1, false).await?;
    let reuse = at
        .first()
        .is_some_and(|c| c.empty && c.description.is_empty());
    if !reuse {
        write(&jw.ws, &["new"]).await?;
    }
    write(&jw.ws, &["restore", "--from", wc.as_str(), "--into", "@"]).await?;
    Ok(())
}

/// Repo scope rewinds every workspace and bookmark. Refuse when that would
/// move another workspace's `@` or any bookmark that changed after `op`.
async fn refuse_if_others_move(jw: &JjWs, op: &str) -> ApiResult<()> {
    let (wc_then, wc_now, bm_then, bm_now) = tokio::try_join!(
        working_copies(&jw.ws, Some(op)),
        working_copies(&jw.ws, None),
        bookmark_targets(&jw.ws, Some(op)),
        bookmark_targets(&jw.ws, None),
    )?;
    let me = jw.ws.name();
    let workspaces: Vec<String> = changed(&wc_then, &wc_now)
        .into_iter()
        .filter(|n| n != me)
        .map(|n| jw.names.id(&n).cloned().unwrap_or(n))
        .collect();
    let bookmarks = changed(&bm_then, &bm_now);
    if workspaces.is_empty() && bookmarks.is_empty() {
        return Ok(());
    }
    let mut what = vec![];
    if !workspaces.is_empty() {
        what.push(format!("{} other workspace(s)", workspaces.len()));
    }
    if !bookmarks.is_empty() {
        what.push(format!("{} bookmark(s)", bookmarks.len()));
    }
    Err(ApiError::conflict(format!(
        "restoring the project to that operation would rewind {}; pass force to do it anyway",
        what.join(" and ")
    ))
    .with_data(json!({ "workspaces": workspaces, "bookmarks": bookmarks })))
}

async fn revert(ctx: &Ctx, jw: &JjWs, op_id: &str) -> ApiResult<JjOpReverted> {
    active(jw)?;
    let target = read_op(&jw.ws, op_id).await?;
    write(&jw.ws, &["op", "revert", target.id.as_str()]).await?;
    let op = head(&jw.ws).await?;
    let labels = labels(ctx, &jw.w.project_id, Some(&jw.w.id)).await?;
    let l = labels.get(&op.id);
    Ok(JjOpReverted { op: entry(op, l) })
}

async fn unlabel(ctx: &Ctx, vcs: &Vcs, op_id: &str) -> ApiResult<()> {
    check_op_id(op_id)?;
    let rows = query(ctx, "op_id=?1", op_id.into()).await?;
    let Some(first) = rows.first().cloned() else {
        return Err(ApiError::not_found("no label on that operation"));
    };
    let id = op_id.to_string();
    ctx.db
        .call(move |db| {
            db.execute("DELETE FROM jj_op_labels WHERE op_id=?1", [&id])?;
            Ok(())
        })
        .await
        .map_err(internal)?;
    // Tell `jj.ops` subscribers; the operation itself is unchanged.
    match jj_ws(ctx, &Caller::Internal, vcs, &first.workspace_id).await {
        Ok(jw) => match read_op(&jw.ws, op_id).await {
            Ok(op) => publish(ctx, &first.project_id, &entry(op, None)).await,
            Err(e) => tracing::debug!("jj.ops after unlabel: {}", e.message),
        },
        Err(e) => tracing::debug!("jj.ops after unlabel: {}", e.message),
    }
    Ok(())
}

// ---------------------------------------------------------------- turn checkpoints

/// Label the operation at the end of every agent turn in a jj workspace
/// (`kind: turn`), from the `agent.turn_finished` agent event. Durable: a
/// turn that ends while no daemon runs (the agent session holder keeps
/// working through a daemon replacement) is labelled once the next daemon
/// starts, with the workspace as it is then.
pub fn spawn_turn_labels(ctx: &Ctx, vcs: Arc<Vcs>) {
    let c = ctx.clone();
    paseo_core::agent_api::follow(
        ctx,
        paseo_core::agent_api::Listener::durable("turn-checkpoints", &["agent.turn_finished"]),
        move |ev| label_turn(c.clone(), vcs.clone(), ev.data),
    );
}

async fn label_turn(ctx: Ctx, vcs: Arc<Vcs>, data: Value) {
    let s = |k: &str| data.get(k).and_then(Value::as_str).unwrap_or_default();
    let (workspace_id, agent_id) = (s("workspace_id"), s("agent_id"));
    if workspace_id.is_empty() {
        return;
    }
    let w = match store::workspace(&ctx, workspace_id).await {
        Ok(w) => w,
        Err(e) => return tracing::debug!("turn checkpoint {workspace_id}: {}", e.message),
    };
    // Not a jj workspace (yet): nothing to label.
    if w.archived || !Path::new(&w.path).join(".jj").is_dir() || vcs.jj().is_err() {
        return tracing::debug!("turn checkpoint {workspace_id}: not a jj workspace");
    }
    let jw = match jj_ws(&ctx, &Caller::Internal, &vcs, workspace_id).await {
        Ok(jw) => jw,
        Err(e) => return tracing::debug!("turn checkpoint {workspace_id}: {}", e.message),
    };
    let guard = ws_lock(&jw.w.path);
    let _guard = guard.lock().await;
    let n = NewLabel {
        label: None,
        kind: OperationKind::Turn,
        agent_id: Some(agent_id.to_string()).filter(|a| !a.is_empty()),
        turn_rev: data.get("rev").and_then(Value::as_u64),
    };
    if let Err(e) = label_now(&ctx, &jw, n).await {
        tracing::warn!(workspace_id = %workspace_id, "turn checkpoint: {}", e.message);
    }
}

// ---------------------------------------------------------------- jj.ops topic

/// One op-heads watcher per project, alive while a `jj.ops` subscription
/// holds it.
#[derive(Default)]
pub struct OpsWatchers {
    active: Mutex<HashMap<String, (usize, CancellationToken)>>,
}

pub struct OpsGuard {
    watchers: Arc<OpsWatchers>,
    project_id: String,
}

impl Drop for OpsGuard {
    fn drop(&mut self) {
        let mut m = lock(&self.watchers.active);
        if let Some((n, cancel)) = m.get_mut(&self.project_id) {
            *n -= 1;
            if *n == 0 {
                cancel.cancel();
                m.remove(&self.project_id);
            }
        }
    }
}

impl OpsWatchers {
    fn acquire(self: &Arc<Self>, ctx: &Ctx, project_id: &str, ws: paseo_jj::Workspace) -> OpsGuard {
        let mut m = lock(&self.active);
        match m.get_mut(project_id) {
            Some((n, _)) => *n += 1,
            None => {
                let cancel = ctx.cancel.child_token();
                m.insert(project_id.into(), (1, cancel.clone()));
                // jj records times in whole milliseconds.
                let started = now_ms();
                tokio::spawn(watch_ops(
                    ctx.clone(),
                    project_id.into(),
                    ws,
                    started,
                    cancel,
                ));
            }
        }
        OpsGuard {
            watchers: self.clone(),
            project_id: project_id.into(),
        }
    }
}

/// Quiet time after an op-heads change before the new operations are read.
const OPS_DEBOUNCE: Duration = Duration::from_millis(100);
/// Operations read after each op-heads change.
const OPS_READ: usize = 50;

async fn watch_ops(
    ctx: Ctx,
    project_id: String,
    ws: paseo_jj::Workspace,
    started: i64,
    cancel: CancellationToken,
) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let wake = tx.clone();
    let mut watcher =
        match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if res.is_ok() {
                let _ = tx.send(());
            }
        }) {
            Ok(w) => w,
            Err(e) => return tracing::warn!("jj.ops watcher for {project_id}: {e}"),
        };
    let Some(heads) = op_heads_dir(ws.root()) else {
        return;
    };
    if let Err(e) = watcher.watch(&heads, RecursiveMode::NonRecursive) {
        return tracing::warn!("jj.ops watch {}: {e}", heads.display());
    }
    // Operations from before the first subscription are in its snapshot. Newer
    // ones may have missed both the snapshot and the watch, so they go through
    // a first pass; an upsert the snapshot already holds changes nothing.
    let mut seen: HashSet<String> = match read_ops(&ws, None, OPS_READ).await {
        Ok(ops) => ops
            .into_iter()
            .filter(|o| o.at < started)
            .map(|o| o.id)
            .collect(),
        Err(_) => HashSet::new(),
    };
    let _ = wake.send(());
    drop(wake);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            ev = rx.recv() => if ev.is_none() { return },
        }
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(OPS_DEBOUNCE) => break,
                ev = rx.recv() => if ev.is_none() { return },
            }
        }
        let ops = match read_ops(&ws, None, OPS_READ).await {
            Ok(ops) => ops,
            Err(e) => {
                tracing::debug!("jj.ops {project_id}: {}", e.message);
                continue;
            }
        };
        let fresh: Vec<_> = ops.into_iter().filter(|o| !seen.contains(&o.id)).collect();
        if fresh.is_empty() {
            continue;
        }
        let labels = labels(&ctx, &project_id, None).await.unwrap_or_default();
        // Oldest first, so subscribers see them in the order they happened.
        for op in fresh.into_iter().rev() {
            seen.insert(op.id.clone());
            let l = labels.get(&op.id);
            publish(&ctx, &project_id, &entry(op, l)).await;
        }
        if seen.len() > 10 * TOPIC_LIMIT {
            seen.clear();
        }
    }
}

/// The project's repo, read through its Main workspace (the project root).
async fn project_ws(ctx: &Ctx, vcs: &Vcs, project_id: &str) -> ApiResult<paseo_jj::Workspace> {
    let p = store::project(ctx, project_id).await?;
    let jj = vcs.jj()?;
    if !Path::new(&p.path).join(".jj").is_dir() {
        return Err(ApiError::failed_precondition(format!(
            "{} is not a jj repo; run `jj git init --colocate` in it",
            p.path
        )));
    }
    Ok(paseo_jj::Workspace::new(jj, &p.path, "default"))
}

// ---------------------------------------------------------------- methods

#[derive(Debug, Deserialize, JsonSchema)]
pub struct JjOpLogParams {
    pub workspace_id: String,
    /// Default `workspace`.
    #[serde(default)]
    pub scope: JjOpScope,
    /// Default 100.
    #[serde(default)]
    pub limit: Option<usize>,
    /// An operation id: list the ones before it.
    #[serde(default)]
    pub before: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct JjOpsParams {
    pub project_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct JjOpLabelParams {
    pub workspace_id: String,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct JjOpIdParams {
    pub op_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct JjOpRestoreParams {
    pub workspace_id: String,
    pub op_id: String,
    /// Default `workspace`.
    #[serde(default)]
    pub scope: JjOpScope,
    /// `repo` scope: restore even when other workspaces or bookmarks would
    /// rewind.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct JjOpRevertParams {
    pub workspace_id: String,
    pub op_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct JjTurnCheckpointParams {
    pub workspace_id: String,
    pub agent_id: String,
    /// The last timeline rev kept.
    pub rev: u64,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct JjTurnCheckpoint {
    /// The newest turn checkpoint of the agent at or before `rev`, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_id: Option<String>,
}

pub fn register(reg: &mut Registry, vcs: Arc<Vcs>, watchers: Arc<OpsWatchers>) {
    let v = vcs.clone();
    reg.method(
        "jj.op.log",
        MethodOpts::agent(
            "The op log, newest first, with checkpoint labels: this workspace's operations (default) or the whole repo's",
        ).permission(Permission::WorkspaceRead)
        .mcp(),
        move |req, p: JjOpLogParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let limit = p.limit.unwrap_or(LOG_LIMIT).clamp(1, 1000);
                op_log(&req.ctx, &jw, p.scope, limit, p.before.as_deref()).await
            }
        },
    );
    let v = vcs.clone();
    reg.method(
        "jj.op.label",
        MethodOpts::agent(
            "Add a checkpoint: snapshot the workspace, then label the current operation",
        )
        .permission(Permission::WorkspaceWrite)
        .mcp(),
        move |req, p: JjOpLabelParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                active(&jw)?;
                let guard = ws_lock(&jw.w.path);
                let _guard = guard.lock().await;
                let n = NewLabel {
                    label: p.label,
                    kind: OperationKind::Manual,
                    agent_id: req
                        .caller
                        .agent_ref()
                        .and_then(|r| r.rsplit_once('/').map(|(_, id)| id.to_string())),
                    turn_rev: None,
                };
                label_now(&req.ctx, &jw, n).await
            }
        },
    );
    let v = vcs.clone();
    reg.method(
        "jj.op.unlabel",
        MethodOpts::client("Remove a checkpoint's label; the operation stays in the op log")
            .permission(Permission::WorkspaceWrite),
        move |req, p: JjOpIdParams| {
            let v = v.clone();
            async move {
                unlabel(&req.ctx, &v, &p.op_id).await?;
                Ok(Done::ok())
            }
        },
    );
    let v = vcs.clone();
    reg.method(
        "jj.op.restore",
        MethodOpts::client(
            "Restore to an operation: `workspace` scope adds a change on top of @ with the workspace's files then; `repo` scope is `jj op restore`, refused with `conflict` when other workspaces or bookmarks would rewind (unless `force`). Returns `before`: restore it to undo",
        ).permission(Permission::WorkspaceWrite),
        move |req, p: JjOpRestoreParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                restore(&req.ctx, &jw, p).await
            }
        },
    );
    let v = vcs.clone();
    reg.method(
        "jj.op.revert",
        MethodOpts::client("Undo one operation (`jj op revert`), keeping everything after it")
            .permission(Permission::WorkspaceWrite),
        move |req, p: JjOpRevertParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                revert(&req.ctx, &jw, &p.op_id).await
            }
        },
    );
    reg.method(
        "jj.op.turn_checkpoint",
        MethodOpts::internal(
            "The newest turn checkpoint an agent left in a workspace at or before a timeline rev (for `agent.rewind {files}`)",
        ),
        |req, p: JjTurnCheckpointParams| async move {
            let found = query(&req.ctx, "agent_id=?1", p.agent_id)
                .await?
                .into_iter()
                .filter(|l| l.workspace_id == p.workspace_id)
                .filter(|l| l.turn_rev.is_some_and(|r| r <= p.rev))
                .max_by_key(|l| (l.turn_rev, l.created_at));
            Ok(JjTurnCheckpoint {
                op_id: found.map(|l| l.op_id),
            })
        },
    );

    let v = vcs;
    reg.topic::<JjOpsParams, _, _>(
        TOPIC,
        MethodOpts::client(
            "A project's operations: the newest 500 with labels, then an upsert per new or relabelled operation",
        ).permission(Permission::WorkspaceRead),
        move |req| {
            let v = v.clone();
            let watchers = watchers.clone();
            async move {
                let p: JjOpsParams = serde_json::from_value(req.params)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                let ws = project_ws(&req.ctx, &v, &p.project_id).await?;
                let guard = watchers.acquire(&req.ctx, &p.project_id, ws.clone());
                let ctx = req.ctx.clone();
                let pid = p.project_id.clone();
                let snap: BoxFuture<'static, ApiResult<Value>> = Box::pin(async move {
                    let labels = labels(&ctx, &pid, None).await?;
                    let ops: Vec<Operation> = read_ops(&ws, None, TOPIC_LIMIT)
                        .await?
                        .into_iter()
                        .map(|op| {
                            let l = labels.get(&op.id);
                            entry(op, l)
                        })
                        .collect();
                    serde_json::to_value(ops).map_err(internal)
                });
                let mut sub = req
                    .ctx
                    .changes
                    .subscribe(TOPIC, Some(&p.project_id), req.from, snap)
                    .await?;
                use futures::StreamExt;
                sub.events = sub
                    .events
                    .map(move |e| {
                        let _keep = &guard;
                        e
                    })
                    .boxed();
                Ok(sub)
            }
        },
    );
    reg.topic_events::<Vec<Operation>, CollectionChange<Operation>>(TOPIC);
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn changed_lists_moved_added_and_removed_keys() {
        let m = |xs: &[(&str, &str)]| -> HashMap<String, String> {
            xs.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let then = m(&[("a", "1"), ("b", "2"), ("gone", "3")]);
        let now = m(&[("a", "1"), ("b", "9"), ("new", "4")]);
        assert_eq!(changed(&then, &now), vec!["b", "gone", "new"]);
    }

    #[test]
    fn parses_names_with_spaces_and_quotes() -> ApiResult<()> {
        let got = parse_named("\"a b\" c1\n\"q\\\"\" c2,c3\n")?;
        assert_eq!(got.get("a b").map(String::as_str), Some("c1"));
        assert_eq!(got.get("q\"").map(String::as_str), Some("c2,c3"));
        Ok(())
    }

    #[test]
    fn op_ids_are_hex_only() {
        assert!(check_op_id("abc123").is_ok());
        assert!(check_op_id("").is_err());
        assert!(check_op_id("--at-op").is_err());
        assert!(check_op_id("@-").is_err());
    }

    #[test]
    fn turn_revisions_round_trip_sqlite_integer_range() {
        assert_eq!(sqlite_turn_rev(None).unwrap(), None);
        assert_eq!(sqlite_turn_rev(Some(0)).unwrap(), Some(0));
        assert_eq!(
            sqlite_turn_rev(Some(i64::MAX as u64)).unwrap(),
            Some(i64::MAX)
        );
        assert!(sqlite_turn_rev(Some(u64::MAX)).is_err());

        assert_eq!(turn_rev_from_sqlite(None).unwrap(), None);
        assert_eq!(turn_rev_from_sqlite(Some(0)).unwrap(), Some(0));
        assert_eq!(
            turn_rev_from_sqlite(Some(i64::MAX)).unwrap(),
            Some(i64::MAX as u64)
        );
        assert!(turn_rev_from_sqlite(Some(-1)).is_err());
    }
}
