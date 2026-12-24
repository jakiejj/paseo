//! Explorer edits and file watching (spec 3.9): `fs.entry.create`,
//! `fs.entry.rename`, `fs.entry.duplicate`, `fs.entry.delete` and the
//! `fs.file` topic.
//!
//! An existing entry is addressed by its canonical parent plus its own name, so
//! a symlink is renamed, copied or deleted as a link and never followed out of
//! the workspace. New paths go through [`fileops::resolve_target`]. The root
//! itself and anything under `.git` are refused.

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::StreamExt;
use notify::{RecursiveMode, Watcher};
use paseo_core::Permission;
use paseo_core::{
    ApiError, ApiResult, Done, MethodOpts, Registry, Req, SubEvent, Subscription, channel_events,
    internal,
};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::fileops::{self, create_parent, fs_lock};
use crate::files::{self, Entry};
use crate::{FileRoot, check_daemon_state, daemon_state, resolve_file_target};

pub const FILE_TOPIC: &str = "fs.file";
const DEBOUNCE: Duration = Duration::from_millis(100);

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateParams {
    /// If set, path names the parent directory.
    #[serde(default)]
    pub name: Option<String>,
    /// Use a workspace id with a workspace-relative path, or cwd with an app path.
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// Relative to the workspace root; missing parent directories are created.
    pub path: String,
    /// `file` (empty) or `dir`.
    pub kind: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RenameParams {
    /// Use a workspace id with a workspace-relative path, or cwd with an app path.
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    pub path: String,
    /// New path relative to the workspace root (may move it); must not exist.
    pub to: Option<String>,
    /// Rename within the same directory.
    pub name: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DuplicateParams {
    /// Use a workspace id with a workspace-relative path, or cwd with an app path.
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    pub path: String,
    /// Default: `<name> copy[ N].<ext>` next to the original.
    #[serde(default)]
    pub to: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PathParams {
    /// Use a workspace id with a workspace-relative path, or cwd with an app path.
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    pub path: String,
}

// ---------------------------------------------------------------- paths

/// An entry that exists: (canonical root, canonical parent + own name).
pub(crate) fn existing(root: &Path, rel: &str) -> ApiResult<(PathBuf, PathBuf)> {
    let (root, lexical) = fileops::lexical_entry(root, rel)?;
    let (Some(parent), Some(name)) = (lexical.parent(), lexical.file_name()) else {
        return Err(ApiError::bad_request("path must name an entry"));
    };
    let parent =
        std::fs::canonicalize(parent).map_err(|e| ApiError::not_found(format!("{rel}: {e}")))?;
    if !parent.starts_with(&root) {
        return Err(ApiError::forbidden("path is outside the workspace"));
    }
    let path = parent.join(name);
    // The parent may reach `.git` through a symlink (`gitlink/hooks`).
    if fileops::under_git(&root, &path) {
        return Err(ApiError::forbidden(".git is not editable"));
    }
    std::fs::symlink_metadata(&path).map_err(|e| ApiError::not_found(format!("{rel}: {e}")))?;
    Ok((root, path))
}

/// A path that must not exist yet: `conflict` when it does.
fn fresh(root: &Path, rel: &str) -> ApiResult<(PathBuf, PathBuf)> {
    match existing(root, rel) {
        Ok(_) => return Err(ApiError::conflict(format!("{rel} already exists"))),
        Err(e) if e.code == paseo_protocol::code::NOT_FOUND => {}
        Err(e) => return Err(e),
    }
    fileops::resolve_target(root, rel)
}

fn exists_err(e: std::io::Error, root: &Path, p: &Path) -> ApiError {
    let mut err = ApiError::from_io(&e);
    if e.kind() == std::io::ErrorKind::AlreadyExists {
        err.message = format!("{} already exists", files::rel_of(root, p));
    }
    err
}

// ---------------------------------------------------------------- operations

pub fn create(root: &Path, rel: &str, kind: &str) -> ApiResult<Entry> {
    if kind != "file" && kind != "dir" {
        return Err(ApiError::bad_request("kind must be `file` or `dir`"));
    }
    let (root, target) = fresh(root, rel)?;
    let held = fs_lock();
    create_parent(&target)?;
    let res = if kind == "dir" {
        std::fs::create_dir(&target)
    } else {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map(drop)
    };
    drop(held);
    res.map_err(|e| exists_err(e, &root, &target))?;
    files::entry_of(&root, &target)
}

/// A directory cannot go inside itself.
fn check_not_inside(src: &Path, dst: &Path) -> ApiResult<()> {
    if dst.starts_with(src) && std::fs::symlink_metadata(src).is_ok_and(|m| m.is_dir()) {
        return Err(ApiError::bad_request("a directory cannot go inside itself"));
    }
    Ok(())
}

pub fn rename(root: &Path, rel: &str, to: &str) -> ApiResult<Entry> {
    let (root, src) = existing(root, rel)?;
    let (_, dst) = fresh(&root, to)?;
    check_not_inside(&src, &dst)?;
    {
        let _held = fs_lock();
        create_parent(&dst)?;
        std::fs::rename(&src, &dst).map_err(|e| ApiError::from_io(&e))?;
    }
    files::entry_of(&root, &dst)
}

/// `a.txt` → `a copy.txt`, then `a copy 2.txt`, … next to the original.
fn copy_name(src: &Path, n: u32) -> String {
    let is_dir = std::fs::symlink_metadata(src).is_ok_and(|m| m.is_dir());
    let name = src
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (stem, ext) = match (is_dir, name.rfind('.')) {
        (false, Some(i)) if i > 0 => (&name[..i], &name[i..]),
        _ => (name.as_str(), ""),
    };
    let suffix = if n == 1 {
        " copy".to_string()
    } else {
        format!(" copy {n}")
    };
    format!("{stem}{suffix}{ext}")
}

/// Copy files, directories and symlinks (as links) from `src` to `dst`.
fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(src)?;
    if meta.is_symlink() {
        std::os::unix::fs::symlink(std::fs::read_link(src)?, dst)
    } else if meta.is_dir() {
        std::fs::create_dir(dst)?;
        for e in std::fs::read_dir(src)? {
            let e = e?;
            copy_tree(&e.path(), &dst.join(e.file_name()))?;
        }
        Ok(())
    } else {
        if std::fs::symlink_metadata(dst).is_ok() {
            return Err(std::io::ErrorKind::AlreadyExists.into());
        }
        std::fs::copy(src, dst).map(drop)
    }
}

pub fn duplicate(root: &Path, rel: &str, to: Option<&str>) -> ApiResult<Entry> {
    let (root, src) = existing(root, rel)?;
    let dst = match to {
        Some(to) => fresh(&root, to)?.1,
        None => {
            let parent = src.parent().unwrap_or(&root).to_path_buf();
            (1..1000)
                .map(|n| parent.join(copy_name(&src, n)))
                .find(|p| std::fs::symlink_metadata(p).is_err())
                .ok_or_else(|| ApiError::conflict("too many copies"))?
        }
    };
    check_not_inside(&src, &dst)?;
    let held = fs_lock();
    create_parent(&dst)?;
    let copied = copy_tree(&src, &dst);
    drop(held);
    if let Err(e) = copied {
        // Leave nothing half-copied behind.
        if std::fs::symlink_metadata(&dst).is_ok_and(|m| m.is_dir()) {
            let _ = std::fs::remove_dir_all(&dst);
        } else {
            let _ = std::fs::remove_file(&dst);
        }
        return Err(exists_err(e, &root, &dst));
    }
    files::entry_of(&root, &dst)
}

pub fn delete(root: &Path, rel: &str) -> ApiResult<()> {
    let (_, path) = existing(root, rel)?;
    let meta = std::fs::symlink_metadata(&path).map_err(|e| ApiError::from_io(&e))?;
    if meta.is_dir() {
        std::fs::remove_dir_all(&path).map_err(|e| ApiError::from_io(&e))
    } else {
        std::fs::remove_file(&path).map_err(|e| ApiError::from_io(&e))
    }
}

// ---------------------------------------------------------------- fs.file topic

/// What tells one version of a file from the next. mtime is coarse (Linux
/// stamps it at timer-tick granularity), so a same-size rewrite within a tick
/// would look unchanged; an atomic write (temp file + rename) still shows up
/// as a new inode.
type Stamp = Option<(i64, u64, u64)>;

fn stamp(p: &Path) -> Stamp {
    let m = std::fs::metadata(p).ok()?;
    #[cfg(unix)]
    let ino = std::os::unix::fs::MetadataExt::ino(&m);
    #[cfg(not(unix))]
    let ino = 0;
    Some((files::mtime_ms(&m), m.len(), ino))
}

/// A file's watch, armed: its parent directory is watched, and `last` was
/// stamped after that and before the snapshot was read. A change after the
/// snapshot therefore always produces an event and differs from `last`.
struct ArmedWatch {
    _watcher: notify::RecommendedWatcher,
    events: mpsc::UnboundedReceiver<()>,
    last: Stamp,
}

/// Watch `path`'s parent directory. Must happen before the snapshot is read:
/// a write landing before the watch exists produces no event at all.
fn arm(path: &Path) -> ApiResult<ArmedWatch> {
    let (etx, events) = mpsc::unbounded_channel::<()>();
    let target = path.to_path_buf();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res
            && !matches!(ev.kind, notify::EventKind::Access(_))
            && ev.paths.iter().any(|p| p == &target)
        {
            let _ = etx.send(());
        }
    })
    .map_err(internal)?;
    let parent = path
        .parent()
        .ok_or_else(|| ApiError::bad_request("not a file"))?;
    watcher
        .watch(parent, RecursiveMode::NonRecursive)
        .map_err(internal)?;
    Ok(ArmedWatch {
        _watcher: watcher,
        events,
        last: stamp(path),
    })
}

/// Send the file's new content after each change (debounced). Deleted or
/// unreadable: `closed` and done.
async fn watch_file(
    path: PathBuf,
    root: PathBuf,
    rel: String,
    armed: ArmedWatch,
    tx: mpsc::Sender<SubEvent>,
) {
    let ArmedWatch {
        _watcher,
        events: mut erx,
        mut last,
    } = armed;
    let mut seq = 0u64;
    loop {
        tokio::select! {
            _ = tx.closed() => return,
            ev = erx.recv() => if ev.is_none() { return },
        }
        tokio::time::sleep(DEBOUNCE).await;
        while erx.try_recv().is_ok() {}
        let now = stamp(&path);
        if now.is_none() {
            let gone = ApiError::not_found(format!("{rel} was deleted"));
            let _ = tx.send(SubEvent::Closed(gone)).await;
            return;
        }
        if now == last {
            continue;
        }
        last = now;
        let (root, rel2) = (root.clone(), rel.clone());
        let read = tokio::task::spawn_blocking(move || files::read(&root, &rel2))
            .await
            .map_err(internal)
            .and_then(|r| r);
        let ev = match read.and_then(|c| serde_json::to_value(c).map_err(internal)) {
            Ok(delta) => {
                seq += 1;
                SubEvent::Delta { seq, delta }
            }
            Err(e) => {
                let _ = tx.send(SubEvent::Closed(e)).await;
                return;
            }
        };
        if tx.send(ev).await.is_err() {
            return;
        }
    }
}

// ---------------------------------------------------------------- registration

fn child_path(parent: &Path, name: &str) -> ApiResult<String> {
    if name.is_empty()
        || matches!(name, "." | "..")
        || name.contains(['/', '\\', '\0'])
        || !matches!(
            Path::new(name).components().next(),
            Some(std::path::Component::Normal(_))
        )
    {
        return Err(ApiError::bad_request("expected one entry name"));
    }
    Ok(parent.join(name).to_string_lossy().into_owned())
}

/// `name` in directory `dir` under `root`, refused when it is daemon state.
async fn named_target(req: &Req, root: &FileRoot, dir: &Path, name: &str) -> ApiResult<String> {
    let path = child_path(dir, name)?;
    check_daemon_state(&req.ctx, &req.caller, Path::new(&root.path), &path).await?;
    Ok(path)
}

// A recursive operation on a parent would also move, copy or erase daemon state.
async fn check_tree(req: &Req, root: &FileRoot, path: &str) -> ApiResult<()> {
    let state = daemon_state(&req.ctx, &req.caller).await?;
    let entry = files::normalize(&Path::new(&root.path).join(path));
    let refused = tokio::task::spawn_blocking(move || {
        // A symlink is moved, copied or deleted as a link, even a broken one.
        !entry.is_symlink() && state.refuses_tree(&daemon_state::identity(&entry))
    });
    if refused.await.map_err(internal)? {
        return Err(ApiError::forbidden("directory contains daemon state"));
    }
    Ok(())
}

pub(crate) fn register(reg: &mut Registry) {
    reg.method(
        "fs.entry.create",
        MethodOpts::agent("Create an empty file or a directory; existing paths are `conflict`")
            .permission(Permission::WorkspaceWrite),
        |req, p: CreateParams| async move {
            let (w, path) = resolve_file_target(
                &req.ctx,
                &req.caller,
                p.workspace_id.as_deref(),
                p.cwd.as_deref(),
                &p.path,
            )
            .await?;
            let path = if let Some(name) = p.name {
                named_target(&req, &w, Path::new(&path), &name).await?
            } else {
                path
            };
            tokio::task::spawn_blocking(move || create(Path::new(&w.path), &path, &p.kind))
                .await
                .map_err(internal)?
        },
    );
    reg.method(
        "fs.entry.rename",
        MethodOpts::agent("Rename or move a file or directory; an existing `to` is `conflict`")
            .permission(Permission::WorkspaceWrite),
        |req, p: RenameParams| async move {
            let (w, path) = resolve_file_target(
                &req.ctx,
                &req.caller,
                p.workspace_id.as_deref(),
                p.cwd.as_deref(),
                &p.path,
            )
            .await?;
            let to = match (p.name, p.to) {
                (Some(name), None) => {
                    let dir = Path::new(&path).parent().unwrap_or(Path::new(""));
                    named_target(&req, &w, dir, &name).await?
                }
                (None, Some(to)) => {
                    let (dest, rel) = resolve_file_target(
                        &req.ctx,
                        &req.caller,
                        p.workspace_id.as_deref(),
                        p.cwd.as_deref(),
                        &to,
                    )
                    .await?;
                    if dest != w {
                        return Err(ApiError::forbidden("cross-workspace rename"));
                    }
                    rel
                }
                _ => return Err(ApiError::bad_request("specify exactly one of name or to")),
            };
            check_tree(&req, &w, &path).await?;
            tokio::task::spawn_blocking(move || rename(Path::new(&w.path), &path, &to))
                .await
                .map_err(internal)?
        },
    );
    reg.method(
        "fs.entry.duplicate",
        MethodOpts::agent("Copy a file or directory (symlinks stay links)")
            .permission(Permission::WorkspaceWrite),
        |req, p: DuplicateParams| async move {
            let (w, path) = resolve_file_target(
                &req.ctx,
                &req.caller,
                p.workspace_id.as_deref(),
                p.cwd.as_deref(),
                &p.path,
            )
            .await?;
            let to = if let Some(to) = p.to {
                let (dest, rel) = resolve_file_target(
                    &req.ctx,
                    &req.caller,
                    p.workspace_id.as_deref(),
                    p.cwd.as_deref(),
                    &to,
                )
                .await?;
                if dest != w {
                    return Err(ApiError::forbidden("cross-workspace copy"));
                }
                Some(rel)
            } else {
                None
            };
            check_tree(&req, &w, &path).await?;
            tokio::task::spawn_blocking(move || duplicate(Path::new(&w.path), &path, to.as_deref()))
                .await
                .map_err(internal)?
        },
    );
    reg.method(
        "fs.entry.delete",
        MethodOpts::agent("Delete a file, symlink or directory (recursively)")
            .permission(Permission::WorkspaceWrite),
        |req, p: PathParams| async move {
            let (w, path) = resolve_file_target(
                &req.ctx,
                &req.caller,
                p.workspace_id.as_deref(),
                p.cwd.as_deref(),
                &p.path,
            )
            .await?;
            check_tree(&req, &w, &path).await?;
            tokio::task::spawn_blocking(move || delete(Path::new(&w.path), &path))
                .await
                .map_err(internal)??;
            Ok(Done::ok())
        },
    );
    reg.topic::<PathParams, _, _>(
        FILE_TOPIC,
        MethodOpts::agent("A file's content: snapshot = file.read result, delta = new content")
            .permission(Permission::WorkspaceRead),
        |req| async move {
            let p: PathParams = serde_json::from_value(req.params)
                .map_err(|e| ApiError::bad_request(e.to_string()))?;
            let (w, path) = resolve_file_target(
                &req.ctx,
                &req.caller,
                p.workspace_id.as_deref(),
                p.cwd.as_deref(),
                &p.path,
            )
            .await?;
            let root = PathBuf::from(&w.path);
            let rel = path;
            let (path, armed, snap) = {
                let (root, rel) = (root.clone(), rel.clone());
                tokio::task::spawn_blocking(move || {
                    let path = files::resolve(&root, Some(&rel))?;
                    // Armed before the snapshot is read and before the
                    // subscription is returned, so no write is missed.
                    let armed = arm(&path)?;
                    let snap = files::read(&root, &rel)?;
                    ApiResult::Ok((path, armed, snap))
                })
                .await
                .map_err(internal)??
            };
            let (tx, rx) = mpsc::channel(16);
            tokio::spawn(watch_file(path, root, rel, armed, tx));
            let cancel = req.ctx.cancel.clone();
            let events = channel_events(rx).take_until(async move { cancel.cancelled().await });
            Ok(Subscription {
                snapshot: Some(serde_json::to_value(snap).map_err(internal)?),
                seq: 0,
                binary: false,
                watch: None,
                events: events.boxed(),
            })
        },
    );
    reg.topic_events::<files::FileContent, files::FileContent>(FILE_TOPIC);
}
