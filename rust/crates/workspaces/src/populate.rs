//! Workspace creation's file steps (docs/jj.md, "Workspace creation"):
//!
//! 1. **Add empty**: `jj workspace add --sparse-patterns empty`, which
//!    writes no files.
//! 2. **Populate**: clone the source workspace into the new one with the
//!    filesystem's copy-on-write call, ignored files included: a btrfs
//!    snapshot where it can ([`btrfs`]), else a per-file clone. Without one
//!    (another device, ext4, tmpfs) this step is skipped.
//! 3. **Adopt**: `jj sparse reset` (or `set`). jj keeps every file already
//!    on disk that matches, and writes the rest from the store.
//! 4. **Clean**: `jj restore`, which drops what the source had uncommitted.
//!    Ignored files stay. A fork or a move skips this to carry the work.
//!
//! [`add_workspace`] runs all four and reports what ran as a [`Populate`].

use super::nested;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use paseo_jj::{ApiResult, Jj};
use paseo_protocol::ApiError;
use paseo_protocol::types::{Populate, PopulateMethod};

/// What [`add_workspace`] creates.
#[derive(Debug, Clone, Copy)]
pub struct AddWorkspace<'a> {
    /// Root of the workspace whose files are cloned: the Main workspace, or
    /// the source agent's workspace for a fork.
    pub source: &'a Path,
    /// The new workspace's directory. It must not exist; its parent must.
    pub dest: &'a Path,
    /// The jj workspace name (`paseo-<slug>`).
    pub name: &'a str,
    /// Revset the new workspace starts on: its `@` is a new change on top.
    pub on: &'a str,
    /// `--colocate` (a git worktree too; needs git ≥ 2.42) or
    /// `--no-colocate`.
    pub colocate: bool,
    /// Sparse patterns (paths relative to the root). `None` is the whole
    /// tree. Only these paths are cloned.
    pub sparse: Option<&'a [String]>,
    /// gitignore-style patterns, relative to `source`, left out of the
    /// clone (`[workspaces] populate_exclude`).
    pub exclude: &'a [String],
    /// Run step 4. False carries the source's uncommitted work.
    pub clean: bool,
}

/// Create the jj workspace `spec.name` at `spec.dest`, filled from
/// `spec.source` by the cheapest method the filesystem offers.
pub async fn add_workspace(jj: &Jj, spec: &AddWorkspace<'_>) -> ApiResult<Populate> {
    add_with(jj, spec, PLATFORM).await
}

/// [`add_workspace`] with the platform's clone call swapped, for tests.
pub(crate) async fn add_with(
    jj: &Jj,
    spec: &AddWorkspace<'_>,
    platform: Option<Cloner>,
) -> ApiResult<Populate> {
    let exclude = exclude_matcher(spec.source, spec.exclude)?;
    let dest = spec.dest.to_path_buf();
    let dest_s = dest.to_string_lossy().into_owned();
    let colocate = if spec.colocate {
        "--colocate"
    } else {
        "--no-colocate"
    };

    // 1. Add empty. jj snapshots the source here, under its lock.
    let t = Instant::now();
    jj.write(spec.source)
        .run(&[
            "workspace",
            "add",
            "--name",
            spec.name,
            "--revision",
            spec.on,
            "--sparse-patterns",
            "empty",
            colocate,
            "--",
            &dest_s,
        ])
        .await?;
    let add_ms = t.elapsed().as_millis();

    // 2. Populate.
    let t = Instant::now();
    let source = spec.source.to_path_buf();
    let roots: Option<Vec<PathBuf>> = spec.sparse.map(|s| s.iter().map(PathBuf::from).collect());
    let method = blocking(move || {
        let Some(platform) = platform else { return Ok(PopulateMethod::Checkout); };
        // Whole-tree clones cannot filter individual paths. Walk only the branches
        // leading to nested checkouts and still bulk-clone their clean siblings.
        let nested = match nested::scan(&source, &source) {
            Ok(paths) => paths,
            Err(e) => {
                tracing::warn!("cannot check source for nested checkouts, falling back to checkout: {e}");
                return Ok(PopulateMethod::Checkout);
            }
        };
        if let (Some(snapshot), None) = (platform.snapshot, &roots) && nested.is_empty() {
            match snapshot(&source, &dest, &exclude) {
                Ok(()) => return Ok(PopulateMethod::Snapshot),
                Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                    tracing::debug!(dest = %dest.display(), "no snapshot populate: {e}");
                }
                Err(e) => {
                    tracing::warn!(dest = %dest.display(), "snapshot populate failed, cloning per file: {e}");
                }
            }
        }
        let Some(cloner) = detect(platform, &source, &dest) else {
            return Ok(PopulateMethod::Checkout);
        };
        match fill(&cloner, &source, &dest, roots.as_deref(), &exclude, &nested) {
            Ok(()) => Ok(cloner.method),
            Err(e) => {
                tracing::warn!(dest = %dest.display(), method = ?cloner.method, "populate failed, falling back to checkout: {e}");
                clear(&dest)?;
                Ok(PopulateMethod::Checkout)
            }
        }
    })
    .await?;
    let fill_ms = t.elapsed().as_millis();

    // 3. Adopt: jj keeps the matching files on disk (warning that it
    // skipped them) and writes the rest.
    let t = Instant::now();
    // The new workspace holds no work yet, so bringing it up to date cannot lose anything. Another
    // workspace's operation can leave it stale before this call; the Main workspace is never touched.
    jj.write(spec.dest)
        .run(&["workspace", "update-stale"])
        .await?;
    let mut args = vec!["sparse".to_string()];
    match spec.sparse {
        None => args.push("reset".into()),
        Some(paths) => {
            args.extend(["set".into(), "--clear".into()]);
            for p in paths {
                args.extend(["--add".into(), p.clone()]);
            }
        }
    }
    jj.write(spec.dest).run(&args).await?;
    let adopt_ms = t.elapsed().as_millis();

    // 4. Clean: `@` is the new empty change, so this restores it to `on`.
    let t = Instant::now();
    if spec.clean {
        jj.write(spec.dest).run(&["restore"]).await?;
    }
    let clean_ms = t.elapsed().as_millis();

    tracing::info!(
        dest = %spec.dest.display(), ?method, add_ms, fill_ms, adopt_ms, clean_ms,
        "workspace populated"
    );
    Ok(Populate {
        method,
        ms: u64::try_from(fill_ms + adopt_ms).unwrap_or(u64::MAX),
    })
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> ApiResult<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ApiError::internal(format!("populate task: {e}")))?
        .map_err(|e| ApiError::from_io(&e))
}

fn exclude_matcher(source: &Path, patterns: &[String]) -> ApiResult<Gitignore> {
    let mut b = GitignoreBuilder::new(source);
    for p in patterns {
        b.add_line(None, p).map_err(|e| {
            ApiError::bad_request(format!("bad populate_exclude pattern {p:?}: {e}"))
        })?;
    }
    b.build()
        .map_err(|e| ApiError::bad_request(format!("bad populate_exclude: {e}")))
}

// ---------------------------------------------------------------- cloning

/// One platform's copy-on-write calls.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Cloner {
    pub method: PopulateMethod,
    /// Clone one regular file to a path that doesn't exist yet.
    pub file: fn(&Path, &Path) -> io::Result<()>,
    /// Clone a whole directory tree in one call, where the platform can.
    pub tree: Option<fn(&Path, &Path) -> io::Result<()>>,
    /// Fill a new workspace (`source`, `dest`, `exclude`) by filesystem
    /// snapshot, tried before the per-file walk when there are no sparse
    /// paths. `Unsupported` means this pair can't, and leaves `dest` as is.
    pub snapshot: Option<SnapshotFn>,
}

/// [`Cloner::snapshot`]: `(source, dest, exclude)`.
pub(crate) type SnapshotFn = fn(&Path, &Path, &Gitignore) -> io::Result<()>;

#[cfg(target_os = "macos")]
pub(crate) const PLATFORM: Option<Cloner> = Some(Cloner {
    method: PopulateMethod::Clonefile,
    file: reflink,
    tree: Some(reflink),
    snapshot: None,
});

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) const PLATFORM: Option<Cloner> = Some(Cloner {
    method: PopulateMethod::Ficlone,
    file: reflink,
    tree: None,
    #[cfg(target_os = "linux")]
    snapshot: Some(btrfs::populate),
    #[cfg(not(target_os = "linux"))]
    snapshot: None,
});

#[cfg(windows)]
pub(crate) const PLATFORM: Option<Cloner> = Some(Cloner {
    method: PopulateMethod::Refs,
    file: reflink,
    tree: None,
    snapshot: None,
});

#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "android",
    windows
)))]
pub(crate) const PLATFORM: Option<Cloner> = None;

/// One copy-on-write clone, never a byte copy: `clonefile(2)` on macOS
/// (files, or a whole directory tree in one call; modes and timestamps
/// come along), `FICLONE` on Linux, `FSCTL_DUPLICATE_EXTENTS_TO_FILE` on
/// Windows.
pub(crate) fn reflink(src: &Path, dst: &Path) -> io::Result<()> {
    reflink_copy::reflink(src, dst)
}

/// The cloner to use from `source` into `dest`, or `None` for `checkout`.
/// Different devices never clone. Otherwise the clone call is probed once
/// per device next to `dest`: filesystem names lie (XFS without reflink,
/// ZFS with block cloning off), the call doesn't.
pub(crate) fn detect(cloner: Cloner, source: &Path, dest: &Path) -> Option<Cloner> {
    static PROBED: Mutex<Option<HashMap<u64, bool>>> = Mutex::new(None);

    let probe_dir = dest.parent().unwrap_or(dest);
    let (src_dev, dst_dev) = (device(source), device(probe_dir));
    if src_dev.is_some() && src_dev != dst_dev {
        return None;
    }
    let Some(dev) = dst_dev else {
        return probe(cloner, probe_dir).then_some(cloner);
    };
    let cached = PROBED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_or_insert_default()
        .get(&dev)
        .copied();
    let ok = cached.unwrap_or_else(|| {
        let ok = probe(cloner, probe_dir);
        tracing::info!(dev, method = ?cloner.method, ok, "probed copy-on-write");
        PROBED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_default()
            .insert(dev, ok);
        ok
    });
    ok.then_some(cloner)
}

#[cfg(unix)]
fn device(p: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).ok().map(|m| m.dev())
}

#[cfg(not(unix))]
fn device(_: &Path) -> Option<u64> {
    None
}

/// Clone a scratch file in `dir`; true when the clone call works there.
pub(crate) fn probe(cloner: Cloner, dir: &Path) -> bool {
    static N: AtomicU64 = AtomicU64::new(0);
    let scratch = dir.join(format!(
        ".paseo-probe-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let run = || -> io::Result<()> {
        std::fs::create_dir(&scratch)?;
        let a = scratch.join("a");
        std::fs::write(&a, b"paseo populate probe")?;
        (cloner.file)(&a, &scratch.join("b"))
    };
    let ok = run().is_ok();
    let _ = std::fs::remove_dir_all(&scratch);
    ok
}

/// Clone `source` into `dest`: the top-level entries, or the `sparse`
/// paths, minus `.jj`, `.git` and `exclude`.
pub(crate) fn fill(
    cloner: &Cloner,
    source: &Path,
    dest: &Path,
    sparse: Option<&[PathBuf]>,
    exclude: &Gitignore,
    nested: &[PathBuf],
) -> io::Result<()> {
    let roots: Vec<PathBuf> = match sparse {
        Some(paths) => paths.to_vec(),
        None => std::fs::read_dir(source)?
            .map(|e| e.map(|e| PathBuf::from(e.file_name())))
            .collect::<io::Result<_>>()?,
    };
    for rel in roots {
        if matches!(rel.to_str(), Some(".jj" | ".git" | "" | ".")) {
            continue;
        }
        if nested.iter().any(|path| rel.starts_with(path)) {
            continue;
        }
        let src = source.join(&rel);
        if std::fs::symlink_metadata(&src).is_err() {
            continue; // a sparse path the source doesn't have
        }
        if exclude
            .matched_path_or_any_parents(&rel, src.is_dir())
            .is_ignore()
        {
            continue;
        }
        let dst = dest.join(&rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        copy_entry(cloner, &src, &dst, &rel, exclude, nested)?;
    }
    Ok(())
}

fn copy_entry(
    cloner: &Cloner,
    src: &Path,
    dst: &Path,
    rel: &Path,
    exclude: &Gitignore,
    nested: &[PathBuf],
) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(src)?;
    let kind = meta.file_type();
    if kind.is_dir() {
        if nested.iter().any(|path| path == rel) {
            return Ok(());
        }
        if let Some(tree) = cloner.tree
            && exclude.is_empty()
            && !nested.iter().any(|path| path.starts_with(rel))
        {
            return tree(src, dst);
        }
        std::fs::create_dir(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            let rel = rel.join(entry.file_name());
            let is_dir = entry.file_type()?.is_dir();
            if exclude.matched(&rel, is_dir).is_ignore() {
                continue;
            }
            copy_entry(
                cloner,
                &entry.path(),
                &dst.join(entry.file_name()),
                &rel,
                exclude,
                nested,
            )?;
        }
        std::fs::set_permissions(dst, meta.permissions())
    } else if kind.is_file() {
        (cloner.file)(src, dst)?;
        std::fs::set_permissions(dst, meta.permissions())
    } else if kind.is_symlink() {
        symlink(&std::fs::read_link(src)?, src, dst)
    } else {
        Ok(()) // sockets, fifos and devices aren't workspace content
    }
}

#[cfg(unix)]
fn symlink(target: &Path, _src: &Path, dst: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, dst)
}

#[cfg(windows)]
fn symlink(target: &Path, src: &Path, dst: &Path) -> io::Result<()> {
    if std::fs::metadata(src).is_ok_and(|m| m.is_dir()) {
        std::os::windows::fs::symlink_dir(target, dst)
    } else {
        std::os::windows::fs::symlink_file(target, dst)
    }
}

#[cfg(not(any(unix, windows)))]
fn symlink(_: &Path, _: &Path, _: &Path) -> io::Result<()> {
    Ok(())
}

/// Undo a partial populate: remove everything in `dest` but `.jj` and
/// `.git`, which step 1 made.
fn clear(dest: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(dest)? {
        let entry = entry?;
        if matches!(entry.file_name().to_str(), Some(".jj" | ".git")) {
            continue;
        }
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        } else {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Clone `rel` (a file or folder under `source`) into `dest` with the
/// platform's copy-on-write call, for the workspace caches step. `Ok(None)`
/// when this pair has no copy-on-write: the caller skips, it never byte-copies.
/// `dest/rel` must not exist yet.
pub(crate) fn clone_into(
    platform: Option<Cloner>,
    source: &Path,
    dest: &Path,
    rel: &Path,
) -> io::Result<Option<PopulateMethod>> {
    let Some(cloner) = platform.and_then(|c| detect(c, source, dest)) else {
        return Ok(None);
    };
    let src = source.join(rel);
    if src.symlink_metadata()?.is_dir() && !nested::scan(source, &src)?.is_empty() {
        return Err(io::Error::other("cache contains a nested checkout"));
    }
    fill(
        &cloner,
        source,
        dest,
        Some(&[rel.to_path_buf()]),
        &Gitignore::empty(),
        &[],
    )?;
    Ok(Some(cloner.method))
}

#[cfg(target_os = "linux")]
mod btrfs;

#[cfg(test)]
mod tests;
