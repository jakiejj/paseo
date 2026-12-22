//! File write, upload and download (spec 3.9) and directory suggestions
//! (spec 3.10, in `suggest`).
//!
//! Writes land atomically: bytes go to a temp file next to the target, then a
//! rename (or a hard link when `overwrite` is false, so an existing file is
//! never clobbered). Targets resolve under the canonical workspace root, and
//! the nearest existing ancestor is canonicalized too, so a symlinked
//! directory cannot carry a write outside the workspace.
//!
//! Uploads without a workspace (attachments) are staged under
//! `$PASEO_RS_HOME/uploads/<upload id>/<file name>` and removed after a day.

mod search_fs;
mod suggest;

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use paseo_core::Permission;
use paseo_core::fsutil::temp_path;
use paseo_core::{ApiError, ApiResult, MethodOpts, Registry, internal, lock};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::download::open_download;
use crate::{files, resolve_file_target};

/// `file.write` takes the whole file in one JSON message.
pub const WRITE_CAP: u64 = files::READ_CAP;
pub const UPLOAD_CAP: u64 = 512 * 1024 * 1024;
pub const CHUNK_CAP: u64 = 4 * 1024 * 1024;
/// An upload that sends nothing for this long fails.
const UPLOAD_IDLE: Duration = Duration::from_secs(60);
/// Finished uploads nobody asked about are forgotten after this.
const UPLOAD_KEEP: Duration = Duration::from_secs(600);
/// Staged attachments are removed this long after they land.
pub const STAGED_KEEP: Duration = Duration::from_secs(24 * 3600);
/// How often the daemon looks for expired staged uploads.
const STAGED_SWEEP_EVERY: Duration = Duration::from_secs(3600);
/// Longest staged file name, in bytes (most file systems allow 255).
const MAX_FILE_NAME_BYTES: usize = 200;

// ---------------------------------------------------------------- params

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteParams {
    /// Use a workspace id with a workspace-relative path, or cwd with an app path.
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// Relative to the workspace root.
    pub path: String,
    /// UTF-8 content; exactly one of `text` and `base64`.
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub base64: Option<String>,
    /// Replace an existing file (default true).
    #[serde(default)]
    pub overwrite: Option<bool>,
    /// Write only if the file's current mtime (ms, as in `file.list`) is
    /// this; otherwise `conflict` and the file is left alone. A missing file
    /// never matches.
    #[serde(default)]
    pub if_mtime: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Written {
    /// Modification time in milliseconds, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<i64>,
    /// Relative to the workspace root; absolute for a staged upload.
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UploadParams {
    /// Omit both workspace_id and cwd to stage the file outside any workspace (attachments): it lands
    /// in `$PASEO_RS_HOME/uploads/<upload>/<name>` and is removed after 24 h.
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// Relative to the workspace root; without either selector, the file name
    /// (its last component, sanitized).
    pub path: String,
    /// Exact byte count the client will send; a short or long upload fails.
    pub size: u64,
    /// Replace an existing file (default false). Workspace uploads only.
    #[serde(default)]
    pub overwrite: Option<bool>,
    /// As in `file.write`, checked when the upload lands. Workspace uploads only.
    #[serde(default)]
    pub if_mtime: Option<i64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct UploadStarted {
    pub upload: String,
    /// Upload channel: send binary frames on it, the last with the END flag.
    pub channel: u16,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FinishParams {
    pub upload: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DownloadParams {
    /// Use a workspace id with a workspace-relative path, or cwd with an app path.
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    pub path: String,
    #[serde(default)]
    pub offset: Option<u64>,
    /// Default and maximum 4 MiB.
    #[serde(default)]
    pub length: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Chunk {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// Modification time in milliseconds, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<i64>,
    pub base64: String,
    pub offset: u64,
    /// Total file size.
    pub size: u64,
    /// True when this chunk reaches the end of the file.
    pub eof: bool,
}

// ---------------------------------------------------------------- paths

/// True when `path` (under `root`) is `.git` or `.jj`, or inside one. Callers
/// check the lexical path and again once symlinks are resolved.
/// Case-insensitive: on macOS and Windows `.GIT/hooks` is `.git/hooks`.
pub(crate) fn under_git(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .any(|c| {
            matches!(c, Component::Normal(n)
                if n.eq_ignore_ascii_case(".git") || n.eq_ignore_ascii_case(".jj"))
        })
}

/// `rel` joined to the canonical root (see [`files::lexical`]), refusing the
/// root itself and anything under `.git`.
pub(crate) fn lexical_entry(root: &Path, rel: &str) -> ApiResult<(PathBuf, PathBuf)> {
    let (root, lexical) = files::lexical(root, Some(rel))?;
    if lexical == root {
        return Err(ApiError::bad_request(
            "path must name an entry, not the workspace root",
        ));
    }
    if under_git(&root, &lexical) {
        return Err(ApiError::forbidden(".git is not editable"));
    }
    Ok((root, lexical))
}

/// Where a write to `rel` lands: the real path of an existing file (symlinks
/// inside the workspace are followed), or the canonical nearest existing
/// ancestor plus the missing components. Rejects escapes, the root itself,
/// directories and anything under `.git`.
pub(crate) fn resolve_target(root: &Path, rel: &str) -> ApiResult<(PathBuf, PathBuf)> {
    if rel.is_empty() || rel.ends_with('/') {
        return Err(ApiError::bad_request("path must name a file"));
    }
    let (root, lexical) = lexical_entry(root, rel)?;
    let outside = || ApiError::forbidden("path is outside the workspace");
    // Nearest ancestor that exists (a dangling symlink counts and then fails to canonicalize).
    let mut existing = lexical.clone();
    let mut missing: Vec<std::ffi::OsString> = vec![];
    while std::fs::symlink_metadata(&existing).is_err() {
        let Some(name) = existing.file_name() else {
            return Err(outside());
        };
        missing.push(name.to_owned());
        if !existing.pop() {
            return Err(outside());
        }
    }
    let real = std::fs::canonicalize(&existing)
        .map_err(|e| ApiError::bad_request(format!("{rel}: {e}")))?;
    if !real.starts_with(&root) {
        return Err(outside());
    }
    // Again on the resolved path: a symlink such as `gitlink -> .git` hides
    // `.git` from the text of `gitlink/hooks/pre-commit`.
    if under_git(&root, &real) {
        return Err(ApiError::forbidden(".git is not editable"));
    }
    if missing.is_empty() {
        if real.is_dir() {
            return Err(ApiError::bad_request(format!("{rel} is a directory")));
        }
        return Ok((root, real));
    }
    if !real.is_dir() {
        return Err(ApiError::bad_request(format!(
            "{} is not a directory",
            files::rel_of(&root, &real)
        )));
    }
    let mut out = real;
    out.extend(missing.iter().rev());
    Ok((root, out))
}

/// Serializes this daemon's writes where they touch shared state: making
/// parent directories through creating the temp file, the mtime check and
/// the rename, and the cleanup of a failed write. A failed write removes only
/// the empty directories it made; holding this from `mkdir` until the temp
/// file sits in the directory means another write's cleanup cannot remove a
/// directory this one is about to use. Other processes can still slip in
/// between the mtime check and the rename; the window is one `stat` long.
static FS_LOCK: Mutex<()> = Mutex::new(());

/// Hold [`FS_LOCK`] while making a parent directory and the entry that
/// fills it (`file.create`, rename, duplicate).
pub(crate) fn fs_lock() -> std::sync::MutexGuard<'static, ()> {
    lock(&FS_LOCK)
}

/// [`commit`], first checking that the target's mtime is still `if_mtime`.
/// Hold [`FS_LOCK`].
fn commit_checked(
    tmp: &Path,
    target: &Path,
    overwrite: bool,
    if_mtime: Option<i64>,
) -> ApiResult<i64> {
    if let Some(want) = if_mtime {
        let current = std::fs::metadata(target)
            .ok()
            .map(|m| (files::mtime_ms(&m), m.len()));
        if current.map(|c| c.0) != Some(want) {
            let data = match current {
                Some((mtime, size)) => serde_json::json!({ "mtime": mtime, "size": size }),
                None => serde_json::json!({ "missing": true }),
            };
            return Err(
                ApiError::conflict("the file changed since it was read (if_mtime)").with_data(data),
            );
        }
    }
    // A later writer may replace the path as soon as commit returns.
    let mtime = files::mtime_ms(&std::fs::metadata(tmp).map_err(|e| ApiError::from_io(&e))?);
    commit(tmp, target, overwrite)?;
    Ok(mtime)
}

/// Move a finished temp file into place. Without `overwrite` an existing
/// target is a `conflict` and stays untouched.
pub(crate) fn commit(tmp: &Path, target: &Path, overwrite: bool) -> ApiResult<()> {
    if overwrite {
        if let Ok(meta) = std::fs::metadata(target) {
            let _ = std::fs::set_permissions(tmp, meta.permissions());
        }
        std::fs::rename(tmp, target).map_err(|e| ApiError::from_io(&e))
    } else {
        let linked = std::fs::hard_link(tmp, target);
        let _ = std::fs::remove_file(tmp);
        match linked {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(already_exists()),
            Err(e) => Err(ApiError::from_io(&e)),
        }
    }
}

fn already_exists() -> ApiError {
    ApiError::conflict("file already exists (pass overwrite: true to replace it)")
}

/// [`create_parent`], returning the directories it made, outermost first,
/// so a failed write can remove them again ([`remove_created`]). `target`
/// is canonical up to its missing components, so these paths are real paths.
/// Hold [`FS_LOCK`].
pub(crate) fn make_parent(target: &Path) -> ApiResult<Vec<PathBuf>> {
    let mut missing = vec![];
    let mut dir = target.parent();
    while let Some(d) = dir {
        if std::fs::symlink_metadata(d).is_ok() {
            break;
        }
        missing.push(d.to_path_buf());
        dir = d.parent();
    }
    missing.reverse();
    create_parent(target)?;
    Ok(missing)
}

/// Remove the directories [`make_parent`] made, innermost first; any that
/// gained other entries meanwhile stay. One whose path no longer resolves to
/// itself (a directory on the way was moved or swapped for a symlink) stays
/// too: removing it would follow the swap, possibly out of the workspace.
/// Hold [`FS_LOCK`].
pub(crate) fn remove_created(created: &[PathBuf]) {
    for d in created.iter().rev() {
        if std::fs::canonicalize(d).ok().as_deref() == Some(d.as_path()) {
            let _ = std::fs::remove_dir(d);
        }
    }
}

pub(crate) fn create_parent(target: &Path) -> ApiResult<()> {
    match target.parent() {
        Some(p) => std::fs::create_dir_all(p).map_err(|e| ApiError::from_io(&e)),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------- write

pub fn write(
    root: &Path,
    rel: &str,
    bytes: &[u8],
    overwrite: bool,
    if_mtime: Option<i64>,
) -> ApiResult<Written> {
    if bytes.len() as u64 > WRITE_CAP {
        return Err(ApiError::bad_request(format!(
            "content is {} bytes; the limit is {WRITE_CAP} (use file.upload)",
            bytes.len()
        )));
    }
    // `if_mtime` names an existing file, so it implies replacing it.
    let overwrite = overwrite || if_mtime.is_some();
    let (root, target) = resolve_target(root, rel)?;
    if !overwrite && std::fs::symlink_metadata(&target).is_ok() {
        return Err(already_exists());
    }
    let _held = lock(&FS_LOCK);
    let created = make_parent(&target)?;
    let tmp = temp_path(&target);
    let res = std::fs::write(&tmp, bytes)
        .map_err(internal)
        .and_then(|()| commit_checked(&tmp, &target, overwrite, if_mtime));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
        remove_created(&created);
    }
    Ok(Written {
        mtime: Some(res?),
        path: files::rel_of(&root, &target),
        size: bytes.len() as u64,
    })
}

fn decode_content(p: &WriteParams) -> ApiResult<Vec<u8>> {
    match (&p.text, &p.base64) {
        (Some(t), None) => Ok(t.as_bytes().to_vec()),
        (None, Some(b)) => B64
            .decode(b.as_bytes())
            .map_err(|e| ApiError::bad_request(format!("base64: {e}"))),
        _ => Err(ApiError::bad_request(
            "pass exactly one of `text` and `base64`",
        )),
    }
}

// ---------------------------------------------------------------- upload

/// Where an upload lands, made ready before any byte arrives.
struct Slot {
    root: PathBuf,
    target: PathBuf,
    /// The real directory checked at the start; it must still be the
    /// target's directory when the upload lands.
    landing: PathBuf,
    temp: UploadTemp,
    /// Directories made for the upload, removed again if it fails.
    created: Vec<PathBuf>,
}

/// Make `target`'s missing directories and the upload's temp file in one
/// hold of [`FS_LOCK`], so no other write's cleanup removes a directory in
/// between (the temp keeps it non-empty from then on).
fn prepare_upload(root: PathBuf, target: PathBuf) -> ApiResult<(Slot, std::fs::File)> {
    let _held = lock(&FS_LOCK);
    let created = make_parent(&target)?;
    let made = landing_dir(&root, &target).and_then(|landing| {
        let (temp, file) = UploadTemp::create(&landing, &target)?;
        Ok((landing, temp, file))
    });
    match made {
        Ok((landing, temp, file)) => Ok((
            Slot {
                root,
                target,
                landing,
                temp,
                created,
            },
            file,
        )),
        Err(e) => {
            remove_created(&created);
            Err(e)
        }
    }
}

/// Write exactly `size` bytes from `rx` to the slot's temp file, then move it
/// into place. The receiver closing (END flag or a dropped connection) ends
/// the upload; anything but `size` bytes fails and leaves no file behind,
/// nor the directories the upload made.
async fn receive<B: AsRef<[u8]>>(
    mut rx: mpsc::Receiver<B>,
    slot: Slot,
    file: std::fs::File,
    size: u64,
    overwrite: bool,
    if_mtime: Option<i64>,
) -> ApiResult<Written> {
    let received = receive_body(&mut rx, tokio::fs::File::from_std(file), size).await;
    tokio::task::spawn_blocking(move || {
        let _held = lock(&FS_LOCK);
        let res = received.and_then(|()| {
            // The body took minutes: a directory on the way may have been
            // swapped for a symlink out of the workspace since the start.
            if landing_dir(&slot.root, &slot.target)? != slot.landing {
                return Err(ApiError::forbidden(
                    "the upload's directory moved while it was being received",
                ));
            }
            commit_checked(&slot.temp.path, &slot.target, overwrite, if_mtime)
        });
        if res.is_err() {
            slot.temp.remove();
            remove_created(&slot.created);
        }
        Ok(Written {
            mtime: Some(res?),
            path: files::rel_of(&slot.root, &slot.target),
            size,
        })
    })
    .await
    .map_err(internal)?
}

/// The real directory `target` lands in, refused unless it is inside `root`
/// and outside `.git`.
fn landing_dir(root: &Path, target: &Path) -> ApiResult<PathBuf> {
    let outside = || ApiError::forbidden("path is outside the workspace");
    let parent = target.parent().ok_or_else(outside)?;
    let root = std::fs::canonicalize(root).map_err(|e| ApiError::from_io(&e))?;
    let real = std::fs::canonicalize(parent).map_err(|e| ApiError::from_io(&e))?;
    if !real.starts_with(&root) {
        return Err(outside());
    }
    if under_git(&root, &real) {
        return Err(ApiError::forbidden(".git is not editable"));
    }
    Ok(real)
}

/// An upload's temp file. On unix it is created and removed through a handle
/// on the directory checked at the start, so a directory renamed (or swapped
/// for a symlink) mid-upload neither redirects the temp nor strands it in
/// the moved-away directory.
struct UploadTemp {
    /// The lexical sibling of the target; the commit renames this path.
    path: PathBuf,
    #[cfg(unix)]
    dir: std::os::fd::OwnedFd,
}

impl UploadTemp {
    fn create(landing: &Path, target: &Path) -> ApiResult<(Self, std::fs::File)> {
        let path = temp_path(target);
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags};
            let io = |e: rustix::io::Errno| ApiError::from_io(&e.into());
            let name = path
                .file_name()
                .ok_or_else(|| internal("temp has no name"))?;
            let dir = rustix::fs::open(
                landing,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(io)?;
            let fd = rustix::fs::openat(
                &dir,
                name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_bits_truncate(0o666),
            )
            .map_err(io)?;
            Ok((Self { path, dir }, std::fs::File::from(fd)))
        }
        #[cfg(not(unix))]
        {
            let _ = landing;
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(internal)?;
            Ok((Self { path }, file))
        }
    }

    /// Remove the temp wherever its directory is now.
    fn remove(&self) {
        #[cfg(unix)]
        if let Some(name) = self.path.file_name() {
            let _ = rustix::fs::unlinkat(&self.dir, name, rustix::fs::AtFlags::empty());
        }
        #[cfg(not(unix))]
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Write exactly `size` bytes from `rx` to `file` and sync it.
async fn receive_body<B: AsRef<[u8]>>(
    rx: &mut mpsc::Receiver<B>,
    mut file: tokio::fs::File,
    size: u64,
) -> ApiResult<()> {
    let mut written = 0u64;
    loop {
        let chunk = match tokio::time::timeout(UPLOAD_IDLE, rx.recv()).await {
            Ok(Some(c)) => c,
            Ok(None) => break,
            Err(_) => return Err(ApiError::bad_request("upload stalled")),
        };
        let chunk = chunk.as_ref();
        written += chunk.len() as u64;
        if written > size {
            return Err(ApiError::bad_request(format!(
                "upload is longer than the declared {size} bytes"
            )));
        }
        file.write_all(chunk)
            .await
            .map_err(|e| ApiError::from_io(&e))?;
    }
    if written != size {
        return Err(ApiError::bad_request(format!(
            "upload ended after {written} of {size} bytes"
        )));
    }
    file.sync_all().await.map_err(internal)
}

struct Upload {
    started: Instant,
    task: JoinHandle<ApiResult<Written>>,
}

#[derive(Default)]
struct Uploads(Mutex<HashMap<String, Upload>>);

// ---------------------------------------------------------------- staged uploads

/// Where staged uploads live: `$PASEO_RS_HOME/uploads`.
pub(crate) fn staging_root(home: &Path) -> PathBuf {
    home.join("uploads")
}

/// A client's file name as a single safe path component, like Paseo's
/// `sanitizeFileName`: last component only, control characters and
/// `\/:*?"<>|` replaced, at most [`MAX_FILE_NAME_BYTES`] (extension kept).
pub(crate) fn sanitize_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let clean: String = base
        .chars()
        .map(|c| {
            if c.is_control() || "\\/:*?\"<>|".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let clean = clean.trim();
    if clean.is_empty() || clean == "." || clean == ".." {
        return "upload".into();
    }
    if clean.len() <= MAX_FILE_NAME_BYTES {
        return clean.into();
    }
    let ext = Path::new(clean)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .filter(|e| e.len() < MAX_FILE_NAME_BYTES / 2)
        .unwrap_or_default();
    let mut stem = String::new();
    for c in clean[..clean.len() - ext.len()].chars() {
        if stem.len() + c.len_utf8() + ext.len() > MAX_FILE_NAME_BYTES {
            break;
        }
        stem.push(c);
    }
    stem + &ext
}

/// Remove staged upload dirs (`upl_*`) last modified more than `keep` ago.
/// Returns how many went.
pub(crate) fn sweep_staged(root: &Path, keep: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut removed = 0;
    for e in entries.flatten() {
        if !e.file_name().to_string_lossy().starts_with("upl_") {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(e.path()) else {
            continue;
        };
        let old = meta
            .modified()
            .ok()
            .and_then(|m| m.elapsed().ok())
            .is_some_and(|age| age > keep);
        if meta.is_dir() && old && std::fs::remove_dir_all(e.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Sweep expired staged uploads now and every hour until the daemon stops.
pub(crate) fn spawn_staged_sweeper(ctx: &paseo_core::Ctx) {
    let root = staging_root(&ctx.config.home);
    let cancel = ctx.cancel.clone();
    tokio::spawn(async move {
        loop {
            let r = root.clone();
            let _ = tokio::task::spawn_blocking(move || sweep_staged(&r, STAGED_KEEP)).await;
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(STAGED_SWEEP_EVERY) => {}
            }
        }
    });
}

/// Receive a staged upload into its slot (rooted at the upload's own dir);
/// on failure the whole dir goes. The result's `path` is absolute, for
/// agents to read.
async fn receive_staged<B: AsRef<[u8]>>(
    rx: mpsc::Receiver<B>,
    slot: Slot,
    file: std::fs::File,
    size: u64,
) -> ApiResult<Written> {
    let (dir, target) = (slot.root.clone(), slot.target.clone());
    let res = receive(rx, slot, file, size, false, None).await;
    if res.is_err() {
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
    res.map(|w| Written {
        mtime: None,
        path: target.to_string_lossy().into_owned(),
        size: w.size,
    })
}

// ---------------------------------------------------------------- download

/// A chunk of a downloadable file; the path rules are the download-token
/// route's ([`crate::download::download_target`]), so `.git/**` is refused.
pub fn read_chunk(root: &Path, rel: &str, offset: u64, length: u64) -> ApiResult<Chunk> {
    let (mut f, size, _) = open_download(root, rel)?;
    if offset > size {
        return Err(ApiError::bad_request(format!(
            "offset {offset} is past the end ({size} bytes)"
        )));
    }
    let want = length.clamp(1, CHUNK_CAP).min(size - offset);
    f.seek(SeekFrom::Start(offset)).map_err(internal)?;
    let mut buf = Vec::with_capacity(want as usize);
    let meta = f.metadata().map_err(internal)?;
    let mtime = files::mtime_ms(&meta);
    let revision = files::revision(&meta);
    (&mut f)
        .take(want)
        .read_to_end(&mut buf)
        .map_err(internal)?;
    if files::revision(&f.metadata().map_err(internal)?) != revision {
        return Err(ApiError::bad_request("file changed while reading"));
    }
    Ok(Chunk {
        revision: Some(revision),
        mtime: Some(mtime),
        eof: offset + buf.len() as u64 >= size,
        base64: B64.encode(&buf),
        offset,
        size,
    })
}

// ---------------------------------------------------------------- registration

pub(crate) fn register(reg: &mut Registry) {
    reg.method(
        "file.write",
        MethodOpts::agent(
            "Write a file in a workspace atomically (max 5 MiB; creates parent dirs; if_mtime makes it conditional)",
        ).permission(Permission::WorkspaceWrite),
        |req, p: WriteParams| async move {
            let (w, path) = resolve_file_target(
                &req.ctx,
                &req.caller,
                p.workspace_id.as_deref(),
                p.cwd.as_deref(),
                &p.path,
            )
            .await?;
            let bytes = decode_content(&p)?;
            let overwrite = p.overwrite.unwrap_or(true);
            tokio::task::spawn_blocking(move || {
                write(Path::new(&w.path), &path, &bytes, overwrite, p.if_mtime)
            })
            .await
            .map_err(internal)?
        },
    );

    let uploads = Arc::new(Uploads::default());
    let up = uploads.clone();
    reg.method(
        "file.upload",
        MethodOpts::client(
            "Start a file upload (into a workspace, or staged for attachments without workspace_id); stream bytes on the returned channel",
        ).permission(Permission::WorkspaceWrite),
        move |req, p: UploadParams| {
            let up = up.clone();
            async move {
                let conn = req.conn.clone().ok_or_else(|| {
                    ApiError::bad_request("file.upload needs a WebSocket connection to this host")
                })?;
                if p.size > UPLOAD_CAP {
                    return Err(ApiError::bad_request(format!(
                        "file is {} bytes; the limit is {UPLOAD_CAP}",
                        p.size
                    )));
                }
                let id = paseo_core::ids::new_id("upl");
                let task = if p.workspace_id.is_some() || p.cwd.is_some() {
                    let (w, rel) = resolve_file_target(
                        &req.ctx,
                        &req.caller,
                        p.workspace_id.as_deref(),
                        p.cwd.as_deref(),
                        &p.path,
                    )
                    .await?;
                    // `if_mtime` names an existing file, so it implies replacing it.
                    let overwrite = p.overwrite.unwrap_or(false) || p.if_mtime.is_some();

                    let (slot, file) = tokio::task::spawn_blocking(move || {
                        let (root, target) = resolve_target(Path::new(&w.path), &rel)?;
                        if !overwrite && std::fs::symlink_metadata(&target).is_ok() {
                            return Err(already_exists());
                        }
                        prepare_upload(root, target)
                    })
                    .await
                    .map_err(internal)??;
                    let (channel, rx) = conn.open_upload();
                    let task = tokio::spawn(receive(
                        rx, slot, file, p.size, overwrite, p.if_mtime,
                    ));
                    (channel, task)
                } else {
                    let staging = staging_root(&req.ctx.config.home);
                    let dir = staging.join(&id);
                    let target = dir.join(sanitize_file_name(&p.path));
                    let (slot, file) = tokio::task::spawn_blocking(move || {
                        sweep_staged(&staging, STAGED_KEEP);
                        std::fs::create_dir_all(&dir).map_err(internal)?;
                        prepare_upload(dir.clone(), target).inspect_err(|_| {
                            let _ = std::fs::remove_dir_all(&dir);
                        })
                    })
                    .await
                    .map_err(internal)??;
                    let (channel, rx) = conn.open_upload();
                    (channel, tokio::spawn(receive_staged(rx, slot, file, p.size)))
                };
                let (channel, task) = task;
                let mut all = lock(&up.0);
                all.retain(|_, u| !(u.task.is_finished() && u.started.elapsed() > UPLOAD_KEEP));
                all.insert(
                    id.clone(),
                    Upload {
                        started: Instant::now(),
                        task,
                    },
                );
                Ok(UploadStarted {
                    upload: id,
                    channel,
                })
            }
        },
    );

    let up = uploads;
    reg.method(
        "file.upload.finish",
        MethodOpts::client("Wait for an upload to land; fails if it was short, long or stalled")
            .permission(Permission::WorkspaceWrite),
        move |_req, p: FinishParams| {
            let up = up.clone();
            async move {
                let u = lock(&up.0)
                    .remove(&p.upload)
                    .ok_or_else(|| ApiError::not_found(format!("upload {}", p.upload)))?;
                u.task.await.map_err(internal)?
            }
        },
    );

    reg.method(
        "file.download",
        MethodOpts::client("Read a chunk of a file as base64 (max 4 MiB per call)")
            .permission(Permission::WorkspaceRead),
        |req, p: DownloadParams| async move {
            let (w, path) = resolve_file_target(
                &req.ctx,
                &req.caller,
                p.workspace_id.as_deref(),
                p.cwd.as_deref(),
                &p.path,
            )
            .await?;
            tokio::task::spawn_blocking(move || {
                read_chunk(
                    Path::new(&w.path),
                    &path,
                    p.offset.unwrap_or(0),
                    p.length.unwrap_or(CHUNK_CAP),
                )
            })
            .await
            .map_err(internal)?
        },
    );

    suggest::register(reg);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_are_one_safe_component() {
        assert_eq!(sanitize_file_name("../../a/b.png"), "b.png");
        assert_eq!(sanitize_file_name("C:\\Users\\x\\shot.png"), "shot.png");
        assert_eq!(sanitize_file_name("a:b*?\"<>|\n.txt"), "a_b_______.txt");
        for empty in ["", "  ", ".", "..", "dir/"] {
            assert_eq!(sanitize_file_name(empty), "upload", "{empty:?}");
        }
        let long = format!("{}.tar.gz", "é".repeat(300));
        let short = sanitize_file_name(&long);
        assert!(short.len() <= MAX_FILE_NAME_BYTES, "{}", short.len());
        assert!(short.ends_with("é.gz"), "{short}");
    }

    #[test]
    fn sweep_removes_only_old_upload_dirs() -> std::io::Result<()> {
        let t = tempfile::tempdir()?;
        let old = t.path().join("upl_old");
        let new = t.path().join("upl_new");
        let other = t.path().join("keep_me");
        // A prompt image the timeline names (agents `prompt_images`) is history.
        let prompt_image = t.path().join("upload_old");
        for d in [&old, &new, &other, &prompt_image] {
            std::fs::create_dir_all(d)?;
            std::fs::write(d.join("f"), "x")?;
        }
        let day_ago = std::time::SystemTime::now() - Duration::from_secs(25 * 3600);
        for d in [&old, &other, &prompt_image] {
            std::fs::File::open(d)?.set_modified(day_ago)?;
        }
        assert_eq!(sweep_staged(t.path(), STAGED_KEEP), 1);
        assert!(!old.exists());
        assert!(new.exists());
        assert!(other.exists());
        assert!(prompt_image.exists());
        assert_eq!(sweep_staged(&t.path().join("missing"), STAGED_KEEP), 0);
        Ok(())
    }
}
