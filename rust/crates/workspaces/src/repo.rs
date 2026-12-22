//! What a directory is (a jj repo, a secondary jj workspace, git without jj,
//! or nothing), and the jj workspace commands projects and workspaces run.

use std::path::{Path, PathBuf};

use paseo_core::{ApiError, ApiResult};
use paseo_jj::{Jj, Lane, symbol};
use paseo_protocol::types::WorkspaceJjInfo;
use serde_json::json;

/// The command that converts a git repo; `project.open` names it.
pub const CONVERT: &str = "jj git init --colocate";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Found {
    /// `root` holds the repo (`.jj/repo` is a directory): jj's main workspace.
    Main { root: PathBuf },
    /// `root` is a secondary jj workspace of the repo whose main workspace
    /// is at `main`.
    Secondary { root: PathBuf, main: PathBuf },
    /// A git repo without jj, at `root`.
    Git { root: PathBuf },
    /// No version control.
    Plain,
}

/// Classify `dir` (canonical) by its nearest ancestor holding `.jj` or
/// `.git`. Filesystem only: no jj needed.
pub(crate) async fn find(dir: &Path) -> Found {
    for a in dir.ancestors() {
        let dot_jj = a.join(".jj");
        if dot_jj.is_dir() {
            let repo = dot_jj.join("repo");
            if repo.is_dir() {
                return Found::Main { root: a.into() };
            }
            // A secondary workspace: `.jj/repo` holds the path of the main
            // workspace's `.jj/repo`, relative to this `.jj`.
            if let Ok(target) = tokio::fs::read_to_string(&repo).await
                && let Ok(repo) = tokio::fs::canonicalize(dot_jj.join(target.trim())).await
                && let Some(main) = repo.parent().and_then(Path::parent)
            {
                return Found::Secondary {
                    root: a.into(),
                    main: main.into(),
                };
            }
            return Found::Plain;
        }
        // A work tree, or a git dir itself (`.git`, a bare repo).
        let git_dir =
            a.join("HEAD").is_file() && a.join("objects").is_dir() && a.join("refs").is_dir();
        if git_dir || tokio::fs::symlink_metadata(a.join(".git")).await.is_ok() {
            return Found::Git { root: a.into() };
        }
    }
    Found::Plain
}

/// `project.open`'s refusal of a git repo without jj.
pub(crate) fn not_jj(root: &Path) -> ApiError {
    ApiError::failed_precondition(format!(
        "{} is a git repository without jj. Run `{CONVERT}` there, then open it again",
        root.display()
    ))
    .with_data(json!({ "path": root, "command": CONVERT }))
}

/// A `.git` (directory or worktree file) next to `.jj`.
pub(crate) fn colocated(root: &Path) -> bool {
    std::fs::symlink_metadata(root.join(".git")).is_ok()
}

/// jj's workspaces of the repo at `root`: `(name, root)`, roots canonical.
pub(crate) async fn workspaces(jj: &Jj, root: &Path) -> ApiResult<Vec<(String, PathBuf)>> {
    let out = jj
        .read(root)
        .lane(Lane::Normal)
        .run(&[
            "workspace",
            "list",
            "--template",
            r#"name ++ "\t" ++ self.root() ++ "\n""#,
        ])
        .await?;
    let mut all = vec![];
    for line in out.lines() {
        let Some((name, path)) = line.split_once('\t') else {
            continue;
        };
        let path = PathBuf::from(path);
        let path = tokio::fs::canonicalize(&path).await.unwrap_or(path);
        all.push((name.to_string(), path));
    }
    Ok(all)
}

/// Whether `known` ([`workspaces`]) still has jj workspace `name`, or any
/// workspace at `dir`. The root catches a rename that hasn't reached Paseo's
/// record yet.
pub(crate) fn lists(known: &[(String, PathBuf)], name: &str, dir: &Path) -> bool {
    let root = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    known.iter().any(|(n, r)| n == name || *r == root)
}

/// The jj workspace whose root is `root` (canonical).
pub(crate) async fn workspace_at(jj: &Jj, root: &Path) -> ApiResult<WorkspaceJjInfo> {
    let name = workspaces(jj, root)
        .await?
        .into_iter()
        .find(|(_, r)| r == root)
        .map(|(n, _)| n)
        .ok_or_else(|| {
            ApiError::failed_precondition(format!(
                "jj has no workspace recorded at {}; run `jj workspace update-stale` there",
                root.display()
            ))
        })?;
    Ok(WorkspaceJjInfo {
        name,
        colocated: colocated(root),
    })
}

/// The remote a project is keyed by: `origin`, else the first remote. Raw
/// URL (may carry credentials: never store or log it unredacted).
pub(crate) async fn remote_url(jj: &Jj, root: &Path) -> Option<String> {
    let remotes = remote_list(jj, root).await;
    remotes
        .iter()
        .find(|(n, _)| n == "origin")
        .or_else(|| remotes.first())
        .map(|(_, u)| u.clone())
}

/// Every `(name, url)` of `jj git remote list`, in jj's order.
pub(crate) async fn remote_list(jj: &Jj, root: &Path) -> Vec<(String, String)> {
    let Ok(out) = jj.read(root).run(&["git", "remote", "list"]).await else {
        return vec![];
    };
    out.lines()
        .filter_map(|l| l.trim().split_once(' '))
        .map(|(n, u)| (n.to_string(), u.trim().to_string()))
        .filter(|(_, u)| !u.is_empty())
        .collect()
}

/// Record the files in `root` into its `@`, then make jj forget the
/// workspace `name`. Its changes stay in the repo; jj abandons only an empty
/// `@`. For a colocated workspace jj removes the git worktree too. A
/// workspace jj doesn't know is not an error.
pub(crate) async fn forget(jj: &Jj, main: &Path, root: &Path, name: &str) -> ApiResult<()> {
    snapshot(jj, root).await;
    jj.write(main)
        .run(&["workspace", "forget", "--", name])
        .await
        .map(drop)
}

/// Record the files in workspace `root` into its `@`: edits nobody snapshotted yet would go
/// with the directory. Nothing to do once its `.jj` is gone.
pub(crate) async fn snapshot(jj: &Jj, root: &Path) {
    if root.join(".jj").is_dir()
        && let Err(e) = jj.write(root).run(&["util", "snapshot"]).await
    {
        tracing::warn!(path = %root.display(), "snapshot before forget failed: {}", e.message);
    }
}

/// The change workspace `name` can be recreated on once [`forget`] has run: its `@`, or `@`'s
/// parent when `@` is empty and undescribed, because forget abandons such an `@` and its change
/// id then names nothing (an empty merge keeps its commit id, which jj still resolves). `None`
/// when jj no longer knows the workspace.
pub(crate) async fn restore_point(jj: &Jj, main: &Path, name: &str) -> Option<String> {
    restore_point_at(jj, main, name, None).await
}

/// [`restore_point`] for a workspace jj has already forgotten, read at the operation just
/// before the newest `forget workspace` that named it. For archives made before the daemon
/// recorded the change. `None` when the op log has no such forget, or the change it names is
/// gone now.
pub(crate) async fn forgotten_restore_point(jj: &Jj, main: &Path, name: &str) -> Option<String> {
    let ops = jj
        .read(main)
        .run(&[
            "op",
            "log",
            "--no-graph",
            "-T",
            r#"id ++ "\t" ++ description ++ "\n""#,
        ])
        .await
        .inspect_err(|e| tracing::warn!(name, "op log: {}", e.message))
        .ok()?;
    let op = ops.lines().find_map(|line| {
        let (id, description) = line.split_once('\t')?;
        forgets(description, name).then_some(id)
    })?;
    let point = restore_point_at(jj, main, name, Some(&format!("{op}-"))).await?;
    // Still there now: a change abandoned since then names nothing.
    resolve(jj, main, &point).await.ok().map(|_| point)
}

/// Whether op description `description` is jj forgetting workspace `name`: `forget workspace
/// <name>`, or `forget workspaces <a>, <b>` for several (jj 0.48).
fn forgets(description: &str, name: &str) -> bool {
    let names = description
        .strip_prefix("forget workspaces ")
        .or_else(|| description.strip_prefix("forget workspace "));
    names.is_some_and(|names| names.split(", ").any(|n| n == name))
}

#[cfg(test)]
mod forget_tests {
    use super::forgets;

    #[test]
    fn a_forget_op_names_the_workspace() {
        assert!(forgets(
            "forget workspace paseo-sleepy-owl",
            "paseo-sleepy-owl"
        ));
        assert!(forgets("forget workspaces paseo-a, paseo-b", "paseo-b"));
        assert!(!forgets("forget workspace paseo-a2", "paseo-a"));
        assert!(!forgets("add workspace 'paseo-a'", "paseo-a"));
        assert!(!forgets("snapshot working copy", "paseo-a"));
    }
}

async fn restore_point_at(jj: &Jj, main: &Path, name: &str, op: Option<&str>) -> Option<String> {
    let template = r#"change_id ++ "\t" ++ commit_id ++ "\t" ++ if(empty && description == "", "discard", "keep") ++ "\t" ++ parents.map(|c| c.change_id()).join(" ")"#;
    let revset = format!("\"{name}\"@");
    let mut args = vec!["log", "--no-graph", "-r", &revset, "-T", template];
    if let Some(op) = op {
        args.extend(["--at-op", op]);
    }
    let out = jj
        .read(main)
        .run(&args)
        .await
        .inspect_err(|e| tracing::warn!(name, "working copy of jj workspace: {}", e.message))
        .ok()?;
    let mut f = out.trim().split('\t');
    let (change, commit, fate, parents) = (f.next()?, f.next()?, f.next()?, f.next()?);
    let parents: Vec<&str> = parents.split_whitespace().collect();
    let point = match (fate, parents.as_slice()) {
        ("keep", _) => change,
        (_, [parent]) => parent,
        _ => commit,
    };
    (!point.is_empty()).then(|| point.to_string())
}

/// `jj workspace rename`, run in the workspace itself.
pub(crate) async fn rename(jj: &Jj, root: &Path, new: &str) -> ApiResult<()> {
    jj.write(root)
        .run(&["workspace", "rename", "--", new])
        .await
        .map(drop)
}

/// Local bookmark names of the repo at `root`.
pub(crate) async fn bookmark_names(jj: &Jj, root: &Path) -> ApiResult<Vec<String>> {
    let out = jj
        .read(root)
        .run(&["bookmark", "list", "--template", r#"json(name) ++ "\n""#])
        .await?;
    let mut names: Vec<String> = out
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .map_err(paseo_core::internal)?;
    names.dedup();
    Ok(names)
}

/// What `on` of a create names: the revset, and the remote bookmark it is. A bookmark's name
/// (a local one first, as TS) or `name@remote` is that bookmark, whatever its characters mean in
/// a revset; anything else is a revset. `(name)` forces the revset.
pub(crate) async fn start(
    jj: &Jj,
    root: &Path,
    on: &str,
) -> ApiResult<(String, Option<(String, String)>)> {
    // One plain symbol means the same quoted or not.
    let word = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "_/".contains(c))
    };
    if on.split(['.', '-']).all(word) {
        return Ok((on.to_string(), None));
    }
    let bookmarks = paseo_jj::Workspace::new(jj.clone(), root, "default")
        .bookmarks()
        .await?;
    if bookmarks
        .iter()
        .any(|b| b.name == on && (b.change_id.is_some() || b.conflict))
    {
        return Ok((symbol::quote(on), None));
    }
    for b in bookmarks {
        let Some(remote) = on.strip_prefix(&b.name).and_then(|r| r.strip_prefix('@')) else {
            continue;
        };
        if b.remotes.iter().any(|r| r.remote == remote) {
            let revset = symbol::quote_remote(&b.name, remote);
            return Ok((revset, Some((b.name, remote.to_string()))));
        }
    }
    Ok((on.to_string(), None))
}

/// The commit id `revset` resolves to; `bad_request` unless it names
/// exactly one commit.
pub(crate) async fn resolve(jj: &Jj, root: &Path, revset: &str) -> ApiResult<String> {
    let out = jj
        .read(root)
        .run(&[
            "log",
            "--no-graph",
            "--revisions",
            revset,
            "--limit",
            "2",
            "--template",
            r#"commit_id ++ "\n""#,
        ])
        .await
        .map_err(|e| ApiError::bad_request(format!("on: {}", e.message)))?;
    let ids: Vec<&str> = out.lines().filter(|l| !l.is_empty()).collect();
    match ids.as_slice() {
        [one] => Ok(one.to_string()),
        [] => Err(ApiError::bad_request(format!(
            "on: {revset} names no change"
        ))),
        _ => Err(ApiError::bad_request(format!(
            "on: {revset} names more than one change"
        ))),
    }
}
