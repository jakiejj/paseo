//! Changes: the log, diffs with conflict sides, and the methods that rewrite
//! changes. Every write runs through `status::write`, so a stale working copy
//! is updated before the command runs.

use std::sync::Arc;

use paseo_core::Permission;
use paseo_core::{ApiError, ApiResult, MethodOpts, Registry};
use paseo_jj::model::{Change, DiffFile};
use paseo_jj::{DiffRange, Workspace};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::conflict::{ConflictSide, two_sides};
use super::status::write;
use super::{Vcs, jj_ws};

/// The log when the caller names no revset: the stack and its trunk.
const DEFAULT_LOG_REVSET: &str = "trunk()..@ | trunk()";

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LogParams {
    pub workspace_id: String,
    #[serde(default)]
    pub revset: Option<String>,
    /// Default 50, at most 1000.
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DiffParams {
    pub workspace_id: String,
    /// The change to diff against its parents; default `@`. Ignored when
    /// `from` or `to` is given.
    #[serde(default)]
    pub change_id: Option<String>,
    /// Old side: a change id, a commit id, a revset, or `op:<operation id>`
    /// (the workspace's `@` at that operation).
    #[serde(default)]
    pub from: Option<String>,
    /// New side, same forms as `from`; default `change_id` or `@`.
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct JjDiff {
    pub files: Vec<JjDiffFile>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct JjDiffFile {
    #[serde(flatten)]
    pub file: DiffFile,
    /// Set for a conflicted file: the sides jj recorded, empty when they
    /// can't be read (more than two sides, or unexpected markers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict: Option<ConflictView>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ConflictView {
    pub sides: Vec<ConflictSide>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DescribeParams {
    pub workspace_id: String,
    #[serde(default)]
    pub change_id: Option<String>,
    pub message: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct NewParams {
    pub workspace_id: String,
    /// Parents; default `@`. Several make a merge change.
    #[serde(default)]
    pub parents: Option<Vec<String>>,
    #[serde(default)]
    pub message: Option<String>,
    /// Insert between this change and its children (`jj new --insert-after`).
    #[serde(default)]
    pub insert_after: Option<String>,
    /// Insert between this change and its parents (`jj new --insert-before`).
    #[serde(default)]
    pub insert_before: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CommitParams {
    pub workspace_id: String,
    pub message: String,
    /// Only these files go into the committed change; the rest stays in `@`.
    #[serde(default)]
    pub paths: Option<Vec<String>>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct JjCommitted {
    pub committed: Change,
    pub working_copy: Change,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EditParams {
    pub workspace_id: String,
    pub change_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SquashParams {
    pub workspace_id: String,
    /// Default `@`.
    #[serde(default)]
    pub from: Option<String>,
    /// Default `@-`.
    #[serde(default)]
    pub into: Option<String>,
    #[serde(default)]
    pub paths: Option<Vec<String>>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SplitParams {
    pub workspace_id: String,
    /// Default `@`.
    #[serde(default)]
    pub change_id: Option<String>,
    /// These files go into the first of the two changes.
    pub paths: Vec<String>,
    pub message: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AbandonParams {
    pub workspace_id: String,
    pub change_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RebaseParams {
    pub workspace_id: String,
    /// Exactly one of these; default `branch: @`.
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub revision: Option<String>,
    /// Default `trunk()`.
    #[serde(default)]
    pub onto: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RestoreParams {
    pub workspace_id: String,
    /// The change whose files are restored; default `@`.
    #[serde(default)]
    pub change_id: Option<String>,
    /// Take the files from this change; default the change's parent.
    #[serde(default)]
    pub from: Option<String>,
    /// Limit to these paths; default all files.
    #[serde(default)]
    pub paths: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Take {
    Ours,
    Theirs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ResolveParams {
    pub workspace_id: String,
    pub change_id: String,
    pub path: String,
    pub take: Take,
}

/// A change that must be non-blank: a revset, a change id, `@`.
fn revset(s: &str) -> ApiResult<&str> {
    let t = s.trim();
    if t.is_empty() || t.starts_with('-') || t.chars().any(char::is_control) {
        return Err(ApiError::bad_request(format!("invalid revision {s:?}")));
    }
    Ok(t)
}

/// The commit id of `rev` in the workspace as it was after operation `op`.
async fn rev_at_op(ws: &Workspace, op: &str, rev: &str) -> ApiResult<String> {
    let out = ws
        .read()
        .run(&[
            "log".to_string(),
            "--no-graph".into(),
            "-r".into(),
            rev.into(),
            "-T".into(),
            "commit_id".into(),
            format!("--at-operation={op}"),
        ])
        .await?;
    Ok(out.trim().to_string())
}

/// A diff side as jj takes it. `op:<id>` is the workspace's `@` at that
/// operation; anything else is a revset.
async fn side(ws: &Workspace, s: &str) -> ApiResult<String> {
    match s.strip_prefix("op:") {
        Some(op) => rev_at_op(ws, revset(op)?, "@").await,
        None => Ok(revset(s)?.to_string()),
    }
}

/// The sides of the conflicted file `path` at `rev`.
async fn conflict_view(ws: &Workspace, rev: &str, path: &str) -> ApiResult<ConflictView> {
    let text = ws
        .read()
        .run(&[
            "file".to_string(),
            "show".into(),
            "-r".into(),
            rev.into(),
            "--config".into(),
            "ui.conflict-marker-style=git".into(),
            "--".into(),
            paseo_jj::diff::path_fileset(path),
        ])
        .await?;
    Ok(ConflictView {
        sides: two_sides(&text).unwrap_or_default(),
    })
}

pub fn register(reg: &mut Registry, vcs: Arc<Vcs>) {
    let v = vcs.clone();
    reg.method(
        "jj.log",
        MethodOpts::agent("Changes in a revset, newest first; default the stack and its trunk")
            .permission(Permission::WorkspaceRead)
            .mcp(),
        move |req, p: LogParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let revset = p.revset.as_deref().unwrap_or(DEFAULT_LOG_REVSET);
                let limit = p.limit.unwrap_or(50).clamp(1, 1000);
                jw.log(revset, limit, true).await
            }
        },
    );

    let v = vcs.clone();
    reg.method(
        "jj.diff",
        MethodOpts::agent(
            "Files changed by a change, or between two sides, with Git-format patches; conflicted files carry their sides",
        ).permission(Permission::WorkspaceRead),
        move |req, p: DiffParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let ws = &jw.ws;
                let paths: Vec<&str> = p.path.as_deref().into_iter().collect();
                let target = revset(p.change_id.as_deref().unwrap_or("@"))?.to_string();
                if p.from.is_none() && p.to.is_none() {
                    let files = ws.diff(DiffRange::Revisions(&target), &paths).await?;
                    return Ok(JjDiff {
                        files: decorate(ws, files, &target).await?,
                    });
                }
                // Without `to`, the new side is the change; without `from`, its parent.
                let to = match &p.to {
                    Some(t) => side(ws, t).await?,
                    None => target,
                };
                let from = match &p.from {
                    Some(f) => side(ws, f).await?,
                    None => format!("{to}-"),
                };
                let files = ws
                    .diff(DiffRange::FromTo { from: &from, to: &to }, &paths)
                    .await?;
                Ok(JjDiff {
                    files: decorate(ws, files, &to).await?,
                })
            }
        },
    );

    let v = vcs.clone();
    reg.method(
        "jj.change.describe",
        MethodOpts::agent("Set a change's description").permission(Permission::WorkspaceWrite),
        move |req, p: DescribeParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let ws = &jw.ws;
                let rev = revset(p.change_id.as_deref().unwrap_or("@"))?.to_string();
                write(
                    ws,
                    &["describe", "-r", &rev, &format!("--message={}", p.message)],
                )
                .await?;
                jw.change(&rev).await
            }
        },
    );

    let v = vcs.clone();
    reg.method(
        "jj.change.new",
        MethodOpts::agent("Start a new change on top of the given parents (default `@`) and make it the working copy").permission(Permission::WorkspaceWrite),
        move |req, p: NewParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let ws = &jw.ws;
                let mut args: Vec<String> = vec!["new".into()];
                let inserting = p.insert_after.is_some() || p.insert_before.is_some();
                if let Some(after) = &p.insert_after {
                    args.push(format!("--insert-after={}", revset(after)?));
                }
                if let Some(before) = &p.insert_before {
                    args.push(format!("--insert-before={}", revset(before)?));
                }
                if !inserting {
                    for parent in p.parents.clone().unwrap_or_else(|| vec!["@".into()]) {
                        args.push(revset(&parent)?.to_string());
                    }
                }
                if let Some(m) = &p.message {
                    args.push(format!("--message={m}"));
                }
                write(ws, &args).await?;
                jw.change("@").await
            }
        },
    );

    let v = vcs.clone();
    reg.method(
        "jj.change.commit",
        MethodOpts::agent("Commit the working copy: the files named in `paths` (default all) go into a change, the rest stays in `@`").permission(Permission::WorkspaceWrite),
        move |req, p: CommitParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let ws = &jw.ws;
                if p.message.trim().is_empty() {
                    return Err(ApiError::bad_request("message is empty"));
                }
                let mut args: Vec<String> = vec!["commit".into(), format!("--message={}", p.message)];
                if let Some(paths) = p.paths.as_ref().filter(|p| !p.is_empty()) {
                    args.push("--".into());
                    args.extend(paths.iter().map(|x| paseo_jj::diff::path_fileset(x)));
                }
                write(ws, &args).await?;
                Ok(JjCommitted {
                    committed: jw.change("@-").await?,
                    working_copy: jw.change("@").await?,
                })
            }
        },
    );

    let v = vcs.clone();
    reg.method(
        "jj.change.edit",
        MethodOpts::client(
            "Make a change the working copy; refused while another workspace has it as its `@`",
        )
        .permission(Permission::WorkspaceWrite),
        move |req, p: EditParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let ws = &jw.ws;
                let rev = revset(&p.change_id)?.to_string();
                // jj names, not Paseo ids: a workspace Paseo doesn't know still counts.
                let target = ws
                    .log(&rev, 1, false)
                    .await?
                    .into_iter()
                    .next()
                    .ok_or_else(|| ApiError::not_found(format!("no change matches {rev}")))?;
                if let Some(other) = target
                    .working_copies
                    .iter()
                    .find(|w| w.as_str() != ws.name())
                {
                    return Err(ApiError::conflict(format!(
                        "change {} is the working copy of workspace {other}",
                        target.short_change_id
                    )));
                }
                write(ws, &["edit", "-r", &rev]).await?;
                jw.change("@").await
            }
        },
    );

    let v = vcs.clone();
    reg.method(
        "jj.change.squash",
        MethodOpts::client("Move files (default all) from one change into its parent")
            .permission(Permission::WorkspaceWrite),
        move |req, p: SquashParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let ws = &jw.ws;
                let from = revset(p.from.as_deref().unwrap_or("@"))?.to_string();
                let into = revset(p.into.as_deref().unwrap_or("@-"))?.to_string();
                let mut args: Vec<String> = vec![
                    "squash".into(),
                    format!("--from={from}"),
                    format!("--into={into}"),
                ];
                match &p.message {
                    Some(m) => args.push(format!("--message={m}")),
                    None => args.push("--use-destination-message".into()),
                }
                if let Some(paths) = p.paths.as_ref().filter(|p| !p.is_empty()) {
                    args.push("--".into());
                    args.extend(paths.iter().map(|x| paseo_jj::diff::path_fileset(x)));
                }
                write(ws, &args).await?;
                jw.change(&into).await
            }
        },
    );

    let v = vcs.clone();
    reg.method(
        "jj.change.split",
        MethodOpts::client("Split a change: `paths` stay in the change, the rest moves to a new change on top of it; returns both, newest first").permission(Permission::WorkspaceWrite),
        move |req, p: SplitParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let ws = &jw.ws;
                if p.paths.is_empty() {
                    return Err(ApiError::bad_request("paths is empty"));
                }
                let rev = revset(p.change_id.as_deref().unwrap_or("@"))?.to_string();
                let original = jw.change(&rev).await?;
                if original.parents.is_empty() {
                    return Err(ApiError::bad_request("the root change cannot be split"));
                }
                // jj keeps the change id on the first change; the rest is its
                // only child (descendants of the original move onto the rest).
                let id = original.change_id;
                let mut args: Vec<String> = vec![
                    "split".into(),
                    format!("--revision={rev}"),
                    format!("--message={}", p.message),
                    "--".into(),
                ];
                args.extend(p.paths.iter().map(|x| paseo_jj::diff::path_fileset(x)));
                write(ws, &args).await?;
                jw.log(&format!("{id} | {id}+"), 2, true).await
            }
        },
    );

    let v = vcs.clone();
    reg.method(
        "jj.change.abandon",
        MethodOpts::client("Abandon a change; its descendants move to its parent")
            .permission(Permission::WorkspaceWrite),
        move |req, p: AbandonParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let ws = &jw.ws;
                let rev = revset(&p.change_id)?.to_string();
                write(ws, &["abandon", "-r", &rev]).await?;
                Ok(paseo_core::Done::ok())
            }
        },
    );

    let v = vcs.clone();
    reg.method(
        "jj.change.rebase",
        MethodOpts::client("Rebase a source, a branch or a single change onto another revision (default: the working copy's branch onto trunk)").permission(Permission::WorkspaceWrite),
        move |req, p: RebaseParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let ws = &jw.ws;
                let onto = revset(p.onto.as_deref().unwrap_or("trunk()"))?.to_string();
                let mut args: Vec<String> = vec!["rebase".into()];
                match (&p.source, &p.branch, &p.revision) {
                    (Some(s), None, None) => args.push(format!("--source={}", revset(s)?)),
                    (None, Some(b), None) => args.push(format!("--branch={}", revset(b)?)),
                    (None, None, Some(r)) => args.push(format!("--revision={}", revset(r)?)),
                    (None, None, None) => args.push("--branch=@".into()),
                    _ => {
                        return Err(ApiError::bad_request(
                            "give one of source, branch or revision",
                        ));
                    }
                }
                args.push(format!("--onto={onto}"));
                // An explicit target can be on a different branch. Check the rewritten
                // commits in that case, without blaming pre-existing conflicts elsewhere.
                let scope = if p.source.is_some() || p.branch.is_some() || p.revision.is_some() {
                    let before = ws.op_log(1).await?.into_iter().next()
                        .ok_or_else(|| paseo_core::internal("jj op log printed no operation"))?;
                    format!("all() ~ at_operation({}, all())", before.id)
                } else {
                    "trunk()..@".to_owned()
                };
                write(ws, &args).await?;
                super::conflict::require_clean(ws, &scope, "Rebase completed with conflicts").await?;
                jw.change("@").await
            }
        },
    );

    let v = vcs.clone();
    reg.method(
        "jj.change.restore",
        MethodOpts::client("Restore files of a change from its parent (or from `from`): discards the working copy's edits by default").permission(Permission::WorkspaceWrite),
        move |req, p: RestoreParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let ws = &jw.ws;
                let rev = revset(p.change_id.as_deref().unwrap_or("@"))?.to_string();
                let from = match &p.from {
                    Some(f) => revset(f)?.to_string(),
                    None => format!("{rev}-"),
                };
                let mut args: Vec<String> = vec![
                    "restore".into(),
                    format!("--into={rev}"),
                    format!("--from={from}"),
                ];
                if let Some(paths) = p.paths.as_ref().filter(|p| !p.is_empty()) {
                    args.push("--".into());
                    args.extend(paths.iter().map(|x| paseo_jj::diff::path_fileset(x)));
                }
                write(ws, &args).await?;
                jw.change(&rev).await
            }
        },
    );

    let v = vcs.clone();
    reg.method(
        "jj.conflict.resolve",
        MethodOpts::client("Resolve a two-sided conflict in one file by taking one side; more than two sides is `bad_request`: resolve it in the editor").permission(Permission::WorkspaceWrite),
        move |req, p: ResolveParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let ws = &jw.ws;
                let rev = revset(&p.change_id)?.to_string();
                let view = conflict_view(ws, &rev, &p.path).await?;
                if view.sides.len() != 2 {
                    return Err(ApiError::bad_request(format!(
                        "{} is not a two-sided conflict; resolve it in an editor",
                        p.path
                    )));
                }
                let tool = match p.take {
                    Take::Ours => ":ours",
                    Take::Theirs => ":theirs",
                };
                write(
                    ws,
                    &[
                        "resolve".to_string(),
                        format!("--revision={rev}"),
                        format!("--tool={tool}"),
                        "--".into(),
                        paseo_jj::diff::path_fileset(&p.path),
                    ],
                )
                .await?;
                jw.change(&rev).await
            }
        },
    );
}

/// Attach conflict sides to the conflicted files of a diff of `rev` (the new side).
async fn decorate(ws: &Workspace, files: Vec<DiffFile>, rev: &str) -> ApiResult<Vec<JjDiffFile>> {
    let mut out = Vec::with_capacity(files.len());
    for file in files {
        let conflict = if file.conflicted {
            Some(conflict_view(ws, rev, &file.path).await?)
        } else {
            None
        };
        out.push(JjDiffFile { file, conflict });
    }
    Ok(out)
}
