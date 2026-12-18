//! Nested checkouts can be ignored by the parent and invisible to Git after
//! worktree metadata is pruned. Never rely on Git's worktree list for deletion.
use super::*;
use paseo_protocol::types::PopulateMethod;
use std::fs;
use std::io::{self, Read};

#[derive(Serialize, JsonSchema)]
pub(super) struct Inspection {
    paths: Vec<String>,
}

pub(super) fn scan(root: &Path, start: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    if !root.try_exists()? {
        return Ok(paths);
    }
    if root.symlink_metadata()?.is_symlink() {
        return Err(io::Error::other("workspace root is a symbolic link"));
    }
    let mut pending = vec![start.to_owned()];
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
            paths.push(dir.strip_prefix(root).map_err(io::Error::other)?.to_owned());
        } else {
            pending.extend(children);
        }
    }
    paths.sort();
    Ok(paths)
}

// Compare the complete tree, including ignored files, empty directories and VCS state.
// A clean Git status or matching HEAD cannot establish that nothing would be lost.
fn identical(a: &Path, b: &Path) -> io::Result<bool> {
    let left = a.symlink_metadata()?;
    let right = b.symlink_metadata()?;
    if left.file_type() != right.file_type() || left.permissions() != right.permissions() {
        return Ok(false);
    }
    if left.is_symlink() {
        return Ok(fs::read_link(a)?.as_os_str() == fs::read_link(b)?.as_os_str());
    }
    if left.is_dir() {
        let names = |dir: &Path| -> io::Result<Vec<_>> {
            let mut entries = fs::read_dir(dir)?
                .map(|e| e.map(|e| e.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            entries.sort();
            Ok(entries)
        };
        let children = names(a)?;
        if children != names(b)? {
            return Ok(false);
        }
        for name in children {
            if !identical(&a.join(&name), &b.join(name))? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    if !left.is_file() || left.len() != right.len() {
        return Ok(false);
    }
    same_contents(a, b)
}

fn same_contents(a: &Path, b: &Path) -> io::Result<bool> {
    let (mut a, mut b) = (fs::File::open(a)?, fs::File::open(b)?);
    let (mut x, mut y) = ([0; 16384], [0; 16384]);
    loop {
        let n = a.read(&mut x)?;
        if n == 0 {
            return Ok(b.read(&mut y)? == 0);
        }
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
    }
}

fn inherited(root: &Path, main: &Path, rel: &Path, created_at: i64) -> io::Result<bool> {
    let copy = root.join(rel);
    // A checkout created after population belongs to the user, even if it matches today.
    let born = copy.symlink_metadata()?.created()?;
    if born
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis()
        > u128::try_from(created_at).map_err(io::Error::other)?
    {
        return Ok(false);
    }
    let original = main.join(rel);
    // A symlink in Main could point back into the directory about to be removed.
    if original.canonicalize()? != original || original.starts_with(root.canonicalize()?) {
        return Ok(false);
    }
    identical(&copy, &original)
}

pub(super) async fn inspect(ctx: &Ctx, w: &Workspace) -> ApiResult<Inspection> {
    inspect_for_archive(ctx, w, true).await
}

async fn inspect_for_archive(
    ctx: &Ctx,
    w: &Workspace,
    allow_inherited: bool,
) -> ApiResult<Inspection> {
    let root = PathBuf::from(&w.path);
    let main = if allow_inherited
        && w.kind == WorkspaceKind::Added
        && w.created_by_daemon
        && w.populate
            .as_ref()
            .is_some_and(|p| p.method != PopulateMethod::Checkout)
    {
        Some(PathBuf::from(
            store::project(ctx, &w.project_id).await?.path,
        ))
    } else {
        None
    };
    let created_at = w.created_at;
    let paths = tokio::task::spawn_blocking(move || -> io::Result<Vec<String>> {
        let mut paths = scan(&root, &root)?;
        if let Some(main) = main {
            paths.retain(|rel| !inherited(&root, &main, rel, created_at).unwrap_or(false));
        }
        Ok(paths
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect())
    })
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

pub(super) async fn guard(ctx: &Ctx, w: &Workspace, caller: &Caller) -> ApiResult<()> {
    if w.kind == WorkspaceKind::Added
        && w.created_by_daemon
        && let Some(path) = inspect_for_archive(ctx, w, !caller.is_agent())
            .await?
            .paths
            .first()
    {
        return Err(ApiError::conflict(format!(
            "Cannot remove {}. Review the nested checkout at {path} and move it outside the workspace before retrying.",
            w.path
        )));
    }
    Ok(())
}
