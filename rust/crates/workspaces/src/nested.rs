//! Nested checkouts can be ignored by the parent and invisible to Git after
//! worktree metadata is pruned. Never rely on Git's worktree list for deletion.
use super::*;

#[derive(Serialize, JsonSchema)]
pub(super) struct Inspection {
    paths: Vec<String>,
}

fn scan(root: &Path) -> std::io::Result<Vec<String>> {
    let mut paths = Vec::new();
    if !root.try_exists()? {
        return Ok(paths);
    }
    if root.symlink_metadata()?.is_symlink() {
        return Err(std::io::Error::other("workspace root is a symbolic link"));
    }
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        let mut children = Vec::new();
        let mut checkout = false;
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == ".git" || name == ".jj" {
                if dir != root {
                    checkout = true;
                    break;
                }
                continue;
            }
            if entry.file_type()?.is_dir() {
                children.push(entry.path());
            }
        }
        if checkout
            || (dir != root
                && dir
                    .parent()
                    .is_some_and(|p| p.ends_with(".claude/worktrees")))
        {
            paths.push(
                dir.strip_prefix(root)
                    .map_err(std::io::Error::other)?
                    .to_string_lossy()
                    .into_owned(),
            );
        } else {
            pending.extend(children);
        }
    }
    paths.sort();
    Ok(paths)
}

pub(super) async fn inspect(w: &Workspace) -> ApiResult<Inspection> {
    let root = PathBuf::from(&w.path);
    let paths = tokio::task::spawn_blocking(move || scan(&root))
        .await
        .map_err(internal)?
        .map_err(|err| {
            ApiError::conflict(format!(
                "Could not check {} for nested checkouts ({err}). Check access and retry.",
                w.path
            ))
        })?;
    Ok(Inspection { paths })
}

pub(super) async fn guard(w: &Workspace) -> ApiResult<()> {
    if w.kind == WorkspaceKind::Added
        && w.created_by_daemon
        && let Some(path) = inspect(w).await?.paths.first()
    {
        return Err(ApiError::conflict(format!(
            "Cannot remove {}. Review the nested checkout at {path} and move it outside the workspace before retrying.",
            w.path
        )));
    }
    Ok(())
}
