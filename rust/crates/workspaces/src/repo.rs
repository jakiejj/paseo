use std::path::{Path, PathBuf};

use paseo_core::{ApiError, ApiResult};
use paseo_jj::{Jj, Lane, symbol};
use paseo_protocol::types::WorkspaceJjInfo;
use serde_json::json;

pub const CONVERT: &str = "jj git init --colocate";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Found {
    Main { root: PathBuf },
    Secondary { root: PathBuf, main: PathBuf },
    Git { root: PathBuf },
    Plain,
}

pub(crate) async fn find(dir: &Path) -> Found {
    for a in dir.ancestors() {
        let dot_jj = a.join(".jj");
        if dot_jj.is_dir() {
            let repo = dot_jj.join("repo");
            if repo.is_dir() {
                return Found::Main { root: a.into() };
            }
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
        let git_dir =
            a.join("HEAD").is_file() && a.join("objects").is_dir() && a.join("refs").is_dir();
        if git_dir || tokio::fs::symlink_metadata(a.join(".git")).await.is_ok() {
            return Found::Git { root: a.into() };
        }
    }
    Found::Plain
}

pub(crate) fn not_jj(root: &Path) -> ApiError {
    ApiError::failed_precondition(format!(
        "{} is a git repository without jj. Run `{CONVERT}` there, then open it again",
        root.display()
    ))
    .with_data(json!({ "path": root, "command": CONVERT }))
}

pub(crate) fn colocated(root: &Path) -> bool {
    std::fs::symlink_metadata(root.join(".git")).is_ok()
}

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

pub(crate) fn lists(known: &[(String, PathBuf)], name: &str, dir: &Path) -> bool {
    let root = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    known.iter().any(|(n, r)| n == name || *r == root)
}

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

pub(crate) async fn remote_url(jj: &Jj, root: &Path) -> Option<String> {
    let remotes = remote_list(jj, root).await;
    remotes
        .iter()
        .find(|(n, _)| n == "origin")
        .or_else(|| remotes.first())
        .map(|(_, u)| u.clone())
}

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

pub(crate) async fn forget(jj: &Jj, main: &Path, root: &Path, name: &str) -> ApiResult<()> {
    snapshot(jj, root).await;
    jj.write(main)
        .run(&["workspace", "forget", "--", name])
        .await
        .map(drop)
}

pub(crate) async fn snapshot(jj: &Jj, root: &Path) {
    if root.join(".jj").is_dir()
        && let Err(e) = jj.write(root).run(&["util", "snapshot"]).await
    {
        tracing::warn!(path = %root.display(), "snapshot before forget failed: {}", e.message);
    }
}

pub(crate) async fn restore_point(jj: &Jj, main: &Path, name: &str) -> Option<String> {
    restore_point_at(jj, main, name, None).await
}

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
    resolve(jj, main, &point).await.ok().map(|_| point)
}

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

pub(crate) async fn rename(jj: &Jj, root: &Path, new: &str) -> ApiResult<()> {
    jj.write(root)
        .run(&["workspace", "rename", "--", new])
        .await
        .map(drop)
}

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

pub(crate) async fn start(
    jj: &Jj,
    root: &Path,
    on: &str,
) -> ApiResult<(String, Option<(String, String)>)> {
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
