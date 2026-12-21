//! `jj.status`: what a workspace's working copy and stack look like, read
//! without a snapshot, plus the snapshot the topic takes first.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt;
use futures::future::BoxFuture;
use paseo_core::Permission;
use paseo_core::{ApiError, ApiResult, MethodOpts, Registry, SubEvent, internal};
use paseo_jj::model::{Bookmark, Change, FileStatus};
use paseo_jj::stale::checkout_op;
use paseo_jj::template::{DIFF_ENTRY, parse_diff_entries};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::watch;
use super::{Names, Vcs, WsParams, default_bookmark, jj_ws};

#[derive(Deserialize, JsonSchema)]
struct JjStatusParams {
    workspace_id: String,
    #[serde(default)]
    include_remotes: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
struct JjActionRemotes {
    fetch: bool,
    push: Vec<String>,
}

// Read local config once per menu opening. Never contact a remote or send URLs to the client.
async fn action_remotes(ws: &paseo_jj::Workspace) -> ApiResult<JjActionRemotes> {
    let remotes = crate::repo::remote_list(ws.jj(), ws.root()).await;
    let names: Vec<_> = remotes.into_iter().map(|(name, _)| name).collect();
    let default = if names.len() == 1 {
        names.clone()
    } else {
        names.iter().filter(|n| *n == "origin").cloned().collect()
    };
    let mut result = JjActionRemotes {
        fetch: !default.is_empty(),
        push: default,
    };
    if names.is_empty() {
        return Ok(result);
    }
    const GIT_CONFIG: &str = r#"if(name == "git.push" || name == "git.fetch", json({ "key" => name, "targets" => value }) ++ "\n")"#;
    let config = ws
        .read()
        .run(&["config", "list", "git", "-T", GIT_CONFIG])
        .await?;
    for line in config.lines() {
        let entry: Value = serde_json::from_str(line).map_err(internal)?;
        let targets = &entry["targets"];
        let patterns = targets
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(targets));
        let selected: Vec<_> = names
            .iter()
            .filter(|name| {
                patterns.iter().filter_map(Value::as_str).any(|pattern| {
                    if let Some(exact) = pattern.strip_prefix("exact:") {
                        return exact == name.as_str();
                    }
                    globset::Glob::new(pattern.strip_prefix("glob:").unwrap_or(pattern))
                        .is_ok_and(|glob| glob.compile_matcher().is_match(name))
                })
            })
            .cloned()
            .collect();
        if entry["key"] == "git.fetch" {
            result.fetch = !selected.is_empty();
        } else {
            result.push = selected;
        }
    }
    Ok(result)
}

/// Most changes `WorkspaceJj.stack` lists.
pub const STACK_LIMIT: usize = 100;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceJj {
    /// Local Git destinations at subscription time, only when include_remotes is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    action_remotes: Option<JjActionRemotes>,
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
    /// Destination of jj.git.push when no bookmark is supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_bookmark: Option<String>,
    /// The workspace's own bookmark, once it exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bookmark: Option<Bookmark>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JjFile {
    pub path: String,
    /// Live agents claiming this path or its pre-rename path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub claimed_by: Vec<String>,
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
    let push_bookmark = Some(bookmark.to_owned());
    let bookmark = bookmarks.into_iter().find(|b| b.name == bookmark);
    Ok(WorkspaceJj {
        action_remotes: None,
        workspace_id: workspace_id.to_string(),
        op_id,
        working_copy,
        stack,
        trunk,
        files,
        conflicts,
        stale,
        divergent,
        push_bookmark,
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
    let claims = live_claims(ws.root());
    Ok(parse_diff_entries(&out)?
        .into_iter()
        .map(|e| JjFile {
            claimed_by: owners(&claims, &e.path, e.old_path.as_deref()),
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

/// Run a jj write. If another operation left the working copy stale, bring
/// it up to date without losing edits ([`recover`]) and run the write again.
pub async fn write<S: AsRef<str>>(ws: &paseo_jj::Workspace, args: &[S]) -> ApiResult<String> {
    match ws.write().run(args).await {
        Err(e) if is_stale_error(&e) => {
            recover(ws).await?;
            ws.write().run(args).await
        }
        other => other,
    }
}

/// Record files on disk into `@`, recovering a stale working copy first.
pub async fn snapshot(ws: &paseo_jj::Workspace) -> ApiResult<()> {
    match ws.snapshot().await {
        Err(e) if is_stale_error(&e) => {
            recover(ws).await?;
            ws.snapshot().await
        }
        other => other,
    }
}

/// Bring a stale working copy up to date and squash the edits update-stale
/// strands in a divergent copy back into `@` ([`paseo_jj::stale`]).
pub async fn recover(ws: &paseo_jj::Workspace) -> ApiResult<()> {
    use paseo_jj::stale::{self, Outcome};
    let log = |revset: String, template: &'static str| async move {
        ws.read()
            .run(&[
                "log".to_string(),
                "--no-graph".into(),
                "-r".into(),
                revset,
                "-T".into(),
                template.into(),
            ])
            .await
    };
    let since = checkout_op(ws.root()).unwrap_or_default();
    let ops = ws
        .read()
        .run(&[
            "op",
            "log",
            "--no-graph",
            "-n",
            stale::OP_LIMIT,
            "-T",
            stale::OP_LINES,
        ])
        .await
        .unwrap_or_default();
    let change = log("@".into(), "change_id").await?;
    let copies = stale::copies_revset(change.trim());
    let before = log(copies.clone(), stale::COMMIT_LINES).await?;
    ws.write().run(&["workspace", "update-stale"]).await?;
    let current = log("@".into(), "commit_id").await?;
    let after = log(copies, stale::COMMIT_LINES).await?;
    let new = stale::new_copies(&before, &after, current.trim());
    let outcome = match new.as_slice() {
        [] => Outcome::Updated,
        [copy] => {
            ws.write().run(&stale::squash_args(copy)).await?;
            let conflict = log("@".into(), "conflict").await?;
            Outcome::Kept {
                conflicted: conflict.trim() == "true",
            }
        }
        _ => Outcome::Ambiguous(new),
    };
    tracing::info!(
        root = %ws.root().display(),
        "{}",
        stale::report(&stale::ops_since(&ops, &since), &outcome)
    );
    Ok(())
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
        ).permission(Permission::WorkspaceRead)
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
    reg.topic::<JjStatusParams, _, _>(
        watch::TOPIC,
        MethodOpts::client(
            "A workspace's jj status: snapshot first, then the full status after every operation that touches the repo",
        ).permission(Permission::WorkspaceRead),
        move |req| {
            let v = v.clone();
            async move {
                let p: JjStatusParams = serde_json::from_value(req.params)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let (w, ws) = (&jw.w, &jw.ws);
                let bookmark = default_bookmark(w);
                let remotes = if p.include_remotes {
                    Some(serde_json::to_value(action_remotes(ws).await?).map_err(internal)?)
                } else {
                    None
                };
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
                if let (Some(status), Some(config)) = (&mut sub.snapshot, &remotes) {
                    status["action_remotes"] = config.clone();
                }
                sub.events = sub
                    .events
                    .map(move |mut e| {
                        let _keep = &guard;
                        if let (SubEvent::Delta {delta, ..}, Some(config)) = (&mut e, &remotes) {
                            delta["action_remotes"] = config.clone();
                        }
                        e
                    })
                    .boxed();
                Ok(sub)
            }
        },
    );
    reg.topic_events::<WorkspaceJj, WorkspaceJj>(watch::TOPIC);
}

// The shim replaces this file atomically. Missing or unreadable advisory
// metadata must never prevent inspecting or committing the working copy.
pub(super) const TEAM_FILE: &str = "paseo-team.json";

fn live_claims(root: &Path) -> BTreeMap<PathBuf, String> {
    #[derive(Deserialize)]
    struct Team {
        claims: BTreeMap<PathBuf, String>,
    }
    let Some(mut team) = std::fs::read(root.join(".jj").join(TEAM_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Team>(&bytes).ok())
    else {
        return BTreeMap::new();
    };
    let live = paseo_jj::agents::read_agents(root);
    team.claims.retain(|_, owner| live.contains(owner));
    team.claims
}

fn owners(claims: &BTreeMap<PathBuf, String>, path: &str, old: Option<&str>) -> Vec<String> {
    let mut ids = Vec::new();
    for name in std::iter::once(path).chain(old) {
        for parent in Path::new(name).ancestors() {
            if let Some(id) = claims.get(parent)
                && !ids.contains(id)
            {
                ids.push(id.clone());
            }
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_claims_follow_directories_and_renames() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join(".jj")).unwrap();
        assert!(live_claims(root).is_empty());
        paseo_jj::agents::write_agents(root, &["a".into(), "b".into()]).unwrap();
        std::fs::write(
            root.join(".jj").join(TEAM_FILE),
            r#"{"claims":{"src":"a","src/new":"a","old":"b","gone":"inactive"}}"#,
        )
        .unwrap();
        let claims = live_claims(root);
        assert_eq!(owners(&claims, "src/new", Some("old")), ["a", "b"]);
        assert_eq!(owners(&claims, "src/sub/file", None), ["a"]);
        assert!(owners(&claims, "src2/file", None).is_empty());
        assert!(owners(&claims, "gone", None).is_empty());
        paseo_jj::agents::write_agents(root, &[]).unwrap();
        assert!(live_claims(root).is_empty());
    }
}
