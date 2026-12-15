//! `jj.status`: what a workspace's working copy and stack look like, read
//! without a snapshot, plus the snapshot the topic takes first.

use std::path::Path;
use std::sync::Arc;

use futures::StreamExt;
use futures::future::BoxFuture;
use paseo_core::{ApiError, ApiResult, MethodOpts, Registry, internal};
use paseo_jj::model::{Bookmark, Change, FileStatus};
use paseo_jj::template::{DIFF_ENTRY, parse_diff_entries};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::watch;
use super::{Names, Vcs, WsParams, default_bookmark, jj_ws};

/// Most changes `WorkspaceJj.stack` lists.
pub const STACK_LIMIT: usize = 100;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceJj {
    pub workspace_id: String,
    /// The repo's current operation.
    pub op_id: String,
    /// The working copy (`@`).
    pub working_copy: Change,
    /// `trunk()..@-`, newest first, at most [`STACK_LIMIT`].
    pub stack: Vec<Change>,
    pub trunk: Change,
    /// Files changed in `@` against its parent.
    pub files: Vec<JjFile>,
    /// Changes with conflicts: `@` first, then the stack.
    pub conflicts: Vec<JjConflict>,
    /// The workspace's working copy was rewritten by another operation and has
    /// not been updated on disk yet. The next snapshot updates it.
    pub stale: bool,
    /// `@` or a change in the stack has more than one visible commit.
    pub divergent: bool,
    /// The workspace's own bookmark, once it exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bookmark: Option<Bookmark>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JjFile {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub status: FileStatus,
    pub conflict: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JjConflict {
    pub change_id: String,
    pub paths: Vec<String>,
}

/// Read the status of `ws`. Reads only: no snapshot, no operation, no lock.
/// Files on disk that jj has not snapshotted yet are not in `files`.
pub async fn read_status(
    ws: &paseo_jj::Workspace,
    names: &Names,
    workspace_id: &str,
    bookmark: &str,
) -> ApiResult<WorkspaceJj> {
    let (ops, working, stack, trunk, files, bookmarks) = tokio::try_join!(
        ws.op_log(1),
        ws.log("@", 1, true),
        ws.log("trunk()..@-", STACK_LIMIT, true),
        ws.log("trunk()", 1, false),
        working_copy_files(ws),
        ws.bookmarks(),
    )?;
    let op_id = ops
        .into_iter()
        .next()
        .map(|o| o.id)
        .ok_or_else(|| internal("jj op log printed no operation"))?;
    let working_copy = names.change(one(working, "@")?);
    let trunk = names.change(one(trunk, "trunk()")?);
    let stack = names.changes(stack);
    let stale = is_stale(ws).await;
    let divergent = working_copy.divergent || stack.iter().any(|c| c.divergent);
    let mut conflicts = vec![];
    for c in std::iter::once(&working_copy).chain(stack.iter()) {
        if c.conflict {
            conflicts.push(JjConflict {
                change_id: c.change_id.clone(),
                paths: c.conflicted_paths.clone(),
            });
        }
    }
    let bookmark = bookmarks.into_iter().find(|b| b.name == bookmark);
    Ok(WorkspaceJj {
        workspace_id: workspace_id.to_string(),
        op_id,
        working_copy,
        stack,
        trunk,
        files,
        conflicts,
        stale,
        divergent,
        bookmark,
    })
}

fn one(changes: Vec<Change>, what: &str) -> ApiResult<Change> {
    changes
        .into_iter()
        .next()
        .ok_or_else(|| internal(format!("jj log printed no change for {what}")))
}

/// `@` against its parent, without patches (the patch is only for the diff
/// view).
async fn working_copy_files(ws: &paseo_jj::Workspace) -> ApiResult<Vec<JjFile>> {
    let out = ws
        .read()
        .lane(paseo_jj::Lane::High)
        .run(&[
            "diff".to_string(),
            "--revisions=@".into(),
            "--template".into(),
            DIFF_ENTRY.into(),
        ])
        .await?;
    Ok(parse_diff_entries(&out)?
        .into_iter()
        .map(|e| JjFile {
            path: e.path,
            old_path: e.old_path,
            status: e.status,
            conflict: e.conflicted,
        })
        .collect())
}

/// The working copy was left behind by another operation: its checkout
/// records an operation whose `@` differs from the repo's current `@`.
///
/// Reads the checkout file jj writes (`.jj/working_copy/checkout`: field 2,
/// the 64-byte operation id), so this costs two reads and no lock. The
/// format is jj 0.48's; any other layout answers `false`.
async fn is_stale(ws: &paseo_jj::Workspace) -> bool {
    let Some(op) = checkout_op(ws.root()) else {
        return false;
    };
    let now = ws
        .read()
        .run(&["log", "--no-graph", "-r", "@", "-T", "commit_id"])
        .await;
    let then = ws
        .read()
        .run(&[
            "log".to_string(),
            "--no-graph".into(),
            "-r".into(),
            "@".into(),
            "-T".into(),
            "commit_id".into(),
            format!("--at-operation={op}"),
        ])
        .await;
    matches!((now, then), (Ok(a), Ok(b)) if a != b)
}

fn checkout_op(root: &Path) -> Option<String> {
    let bytes = std::fs::read(root.join(".jj/working_copy/checkout")).ok()?;
    if bytes.len() < 66 || bytes[0] != 0x12 || bytes[1] != 0x40 {
        return None;
    }
    Some(bytes[2..66].iter().map(|b| format!("{b:02x}")).collect())
}

/// Run a jj write. If another operation left the working copy stale, bring
/// it up to date (`jj workspace update-stale`) and run the write again.
pub async fn write<S: AsRef<str>>(ws: &paseo_jj::Workspace, args: &[S]) -> ApiResult<String> {
    match ws.write().run(args).await {
        Err(e) if is_stale_error(&e) => {
            ws.write().run(&["workspace", "update-stale"]).await?;
            ws.write().run(args).await
        }
        other => other,
    }
}

/// Record files on disk into `@`, updating a stale working copy first.
pub async fn snapshot(ws: &paseo_jj::Workspace) -> ApiResult<()> {
    match ws.snapshot().await {
        Err(e) if is_stale_error(&e) => {
            ws.write().run(&["workspace", "update-stale"]).await?;
            ws.snapshot().await
        }
        other => other,
    }
}

/// A workspace `jj workspace forget` removed outside Paseo keeps its directory
/// and `.jj`, but every jj command in it fails. It is no longer a jj
/// workspace, so it answers like a directory that never was one: clients that
/// read status before acting (archive asks what it would lose) can go on.
fn forgotten(e: ApiError, path: &str) -> ApiError {
    let gone = |s: &str| s.contains("doesn't have a working-copy commit");
    if gone(&e.message) || gone(super::ops::stderr(&e)) {
        ApiError::failed_precondition(format!(
            "{path} is not a jj workspace any more: jj has forgotten it"
        ))
    } else {
        e
    }
}

fn is_stale_error(e: &ApiError) -> bool {
    e.message.contains("working copy is stale")
}

pub fn register(reg: &mut Registry, vcs: Arc<Vcs>) {
    let v = vcs.clone();
    reg.method(
        "jj.status",
        MethodOpts::agent(
            "A workspace's working copy, stack, changed files, conflicts and bookmark; reads only, so files not yet snapshotted are missing",
        )
        .mcp(),
        move |req, p: WsParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let (w, ws) = (&jw.w, &jw.ws);
                read_status(ws, &jw.names, &w.id, &default_bookmark(w))
                    .await
                    .map_err(|e| forgotten(e, &w.path))
            }
        },
    );
    let v = vcs.clone();
    reg.topic::<WsParams, _, _>(
        watch::TOPIC,
        MethodOpts::client(
            "A workspace's jj status: snapshot first, then the full status after every operation that touches the repo",
        ),
        move |req| {
            let v = v.clone();
            async move {
                let p: WsParams = serde_json::from_value(req.params)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let (w, ws) = (&jw.w, &jw.ws);
                let bookmark = default_bookmark(w);
                let guard = v.watchers.acquire(&req.ctx, &p.workspace_id, ws.clone());
                // Taken after the watch starts listening, so a change right after
                // the snapshot still arrives as a delta.
                let snap_ws = ws.clone();
                let names = jw.names.clone();
                let id = p.workspace_id.clone();
                let path = w.path.clone();
                let snap: BoxFuture<'static, ApiResult<Value>> = Box::pin(async move {
                    async {
                        snapshot(&snap_ws).await?;
                        read_status(&snap_ws, &names, &id, &bookmark).await
                    }
                    .await
                    .map_err(|e| forgotten(e, &path))
                    .and_then(|st| serde_json::to_value(st).map_err(internal))
                });
                let mut sub = req
                    .ctx
                    .changes
                    .subscribe(watch::TOPIC, Some(&p.workspace_id), None, snap)
                    .await?;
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
    reg.topic_events::<WorkspaceJj, WorkspaceJj>(watch::TOPIC);
}
