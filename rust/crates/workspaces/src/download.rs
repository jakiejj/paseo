//! HTTP file download for clients that fetch a URL instead of reading
//! `file.download` chunks (Paseo's `/api/files/download?token=…`).
//!
//! `file.download_token` checks the caller and the path, then hands out a
//! random single-use token that lives in memory for five minutes. The GET
//! route takes no other auth: the token is the capability, like Paseo's.
//! The path is checked again when the token is spent, so a file swapped for
//! a symlink in between is still refused. A swap racing that check and the
//! open is refused too: see [`open_download`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paseo_core::Permission;
use paseo_core::ctx::ScopeWatch;
use paseo_core::{ApiError, ApiResult, MethodOpts, Registry, internal, lock};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::fileops::{lexical_entry, under_git};
use crate::{files, resolve_file_target};

pub const DOWNLOAD_PATH: &str = "/api/files/download";
pub const TOKEN_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TokenParams {
    /// Use a workspace id with a workspace-relative path, or cwd with an app path.
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// Relative to the workspace root.
    pub path: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct DownloadToken {
    pub token: String,
    /// Path and query to GET on this host's HTTP listener.
    pub url: String,
    /// Relative to the workspace root (symlinks resolved).
    pub path: String,
    pub file_name: String,
    pub mime_type: String,
    pub size: u64,
    /// ms since the epoch.
    pub expires_at: i64,
}

struct Grant {
    scope: ScopeWatch,
    root: PathBuf,
    rel: String,
    expires: Instant,
}

#[derive(Default)]
pub(crate) struct Tokens(Mutex<HashMap<String, Grant>>);

impl Tokens {
    fn issue(&self, root: PathBuf, rel: String, scope: ScopeWatch) -> String {
        let token = paseo_core::ids::secret(24);
        let now = Instant::now();
        let mut all = lock(&self.0);
        all.retain(|_, g| g.expires > now);
        all.insert(
            token.clone(),
            Grant {
                scope,
                root,
                rel,
                expires: now + TOKEN_TTL,
            },
        );
        token
    }

    /// The grant behind `token`, removing it: a token works once.
    fn consume(&self, token: &str) -> Option<Grant> {
        lock(&self.0)
            .remove(token)
            .filter(|g| g.expires > Instant::now() && !g.scope.invalidated())
    }
}

/// The real path of a downloadable file: inside the workspace (symlinks
/// resolved), not the root, not under `.git` before or after resolution, and
/// a regular file. Returns it with its path relative to the canonical root.
pub(crate) fn download_target(root: &Path, rel: &str) -> ApiResult<(PathBuf, String)> {
    let (canon_root, _) = lexical_entry(root, rel)?;
    let real = files::resolve(root, Some(rel))?;
    if under_git(&canon_root, &real) {
        return Err(ApiError::forbidden(".git is not downloadable"));
    }
    if !std::fs::metadata(&real)
        .map_err(|e| ApiError::from_io(&e))?
        .is_file()
    {
        return Err(ApiError::bad_request("not a file"));
    }
    let rel = files::rel_of(&canon_root, &real);
    Ok((real, rel))
}

/// Open the file `rel` names for download, refusing anything that escapes
/// the workspace or reaches `.git` between the check and the open. The final
/// component is opened without following symlinks; a directory on the way
/// swapped for a symlink is caught by resolving again after the open and
/// requiring the same path and the same file (device and inode).
pub(crate) fn open_download(root: &Path, rel: &str) -> ApiResult<(std::fs::File, u64, PathBuf)> {
    open_checked(root, rel, || {})
}

/// [`open_download`], running `between` after the check and before the open
/// (tests swap paths there).
fn open_checked(
    root: &Path,
    rel: &str,
    between: impl FnOnce(),
) -> ApiResult<(std::fs::File, u64, PathBuf)> {
    let (path, _) = download_target(root, rel)?;
    between();
    let file = open_nofollow(&path).map_err(|e| ApiError::from_io(&e))?;
    let meta = file.metadata().map_err(|e| ApiError::from_io(&e))?;
    if !meta.is_file() {
        return Err(ApiError::not_found("not a file"));
    }
    let moved = || ApiError::forbidden("file changed while opening");
    let (again, _) = download_target(root, rel)?;
    if again != path {
        return Err(moved());
    }
    let now = std::fs::metadata(&again).map_err(|e| ApiError::from_io(&e))?;
    if !same_file(&meta, &now) {
        return Err(moved());
    }
    Ok((file, meta.len(), path))
}

#[cfg(unix)]
fn open_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    use rustix::fs::{Mode, OFlags};
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok(std::fs::File::from(fd))
}

#[cfg(not(unix))]
fn open_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

#[cfg(unix)]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

/// No stable file identity off unix; the path re-check still applies.
#[cfg(not(unix))]
fn same_file(_: &std::fs::Metadata, _: &std::fs::Metadata) -> bool {
    true
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".into())
}

fn mime_type(path: &Path) -> String {
    mime_guess::from_path(path)
        .first_raw()
        .unwrap_or("application/octet-stream")
        .to_string()
}

/// `attachment` with an ASCII `filename` fallback and the exact name as
/// RFC 5987 `filename*`.
pub(crate) fn content_disposition(name: &str) -> String {
    let ascii: String = name
        .chars()
        .map(|c| {
            if (c.is_ascii_graphic() || c == ' ') && c != '"' && c != '\\' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut encoded = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&b) {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

async fn serve(
    State(tokens): State<Arc<Tokens>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(token) = q.get("token").map(|t| t.trim()).filter(|t| !t.is_empty()) else {
        return error(StatusCode::BAD_REQUEST, "Missing download token");
    };
    let Some(grant) = tokens.consume(token) else {
        return error(StatusCode::FORBIDDEN, "Invalid or expired token");
    };
    let opened = tokio::task::spawn_blocking(move || open_download(&grant.root, &grant.rel)).await;
    let (file, size, path) = match opened {
        Ok(Ok(v)) => v,
        Ok(Err(e)) if e.code == "forbidden" => return error(StatusCode::FORBIDDEN, &e.message),
        _ => return error(StatusCode::NOT_FOUND, "File not found"),
    };
    // Content-Length is promised: a file that grows meanwhile is cut there.
    let body = tokio::io::AsyncReadExt::take(tokio::fs::File::from_std(file), size);
    let stream = tokio_util::io::ReaderStream::new(body);
    let mut res = Body::from_stream(stream).into_response();
    let h = res.headers_mut();
    let mut set = |name: header::HeaderName, value: String| {
        if let Ok(v) = HeaderValue::from_str(&value) {
            h.insert(name, v);
        }
    };
    set(header::CONTENT_TYPE, mime_type(&path));
    set(header::CONTENT_LENGTH, size.to_string());
    set(
        header::CONTENT_DISPOSITION,
        content_disposition(&file_name(&path)),
    );
    set(header::CACHE_CONTROL, "no-store".into());
    set(header::X_CONTENT_TYPE_OPTIONS, "nosniff".into());
    res
}

pub(crate) fn register(reg: &mut Registry) {
    let tokens = Arc::new(Tokens::default());
    reg.http(
        axum::Router::new()
            .route(DOWNLOAD_PATH, get(serve))
            .with_state(tokens.clone()),
    );
    reg.method(
        "file.download_token",
        MethodOpts::client(
            "Single-use token (5 min) to GET a workspace file over HTTP at /api/files/download?token=…",
        ).permission(Permission::WorkspaceRead),
        move |req, p: TokenParams| {
            let tokens = tokens.clone();
            async move {
                let scope=req.ctx.watch_session_scope();
                let (w, path) = resolve_file_target(
                    &req.ctx,
                    &req.caller,
                    p.workspace_id.as_deref(),
                    p.cwd.as_deref(),
                    &p.path,
                )
                .await?;
                let root = PathBuf::from(&w.path);
                let r = root.clone();
                let (path, rel, size) = tokio::task::spawn_blocking(move || {
                    let (path, rel) = download_target(&r, &path)?;
                    let size = std::fs::metadata(&path).map_err(|e| ApiError::from_io(&e))?.len();
                    Ok::<_, ApiError>((path, rel, size))
                })
                .await
                .map_err(internal)??;
                let token = tokens.issue(root, rel.clone(),scope);
                Ok(DownloadToken {
                    url: format!("{DOWNLOAD_PATH}?token={token}"),
                    token,
                    path: rel,
                    file_name: file_name(&path),
                    mime_type: mime_type(&path),
                    size,
                    expires_at: paseo_core::ids::now_ms() + TOKEN_TTL.as_millis() as i64,
                })
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disposition_quotes_and_encodes() {
        assert_eq!(
            content_disposition("a b.txt"),
            "attachment; filename=\"a b.txt\"; filename*=UTF-8''a%20b.txt"
        );
        assert_eq!(
            content_disposition("é\"x.png"),
            "attachment; filename=\"__x.png\"; filename*=UTF-8''%C3%A9%22x.png"
        );
    }

    /// A workspace with `sub/f.txt` and, outside it, `outside/f.txt` and
    /// `outside/secret.txt`.
    #[cfg(unix)]
    fn swap_fixture() -> anyhow::Result<(tempfile::TempDir, PathBuf, PathBuf)> {
        let t = tempfile::tempdir()?;
        let (root, outside) = (t.path().join("ws"), t.path().join("outside"));
        std::fs::create_dir_all(root.join("sub"))?;
        std::fs::create_dir_all(&outside)?;
        std::fs::write(root.join("sub/f.txt"), "inside")?;
        std::fs::write(outside.join("f.txt"), "outside")?;
        std::fs::write(outside.join("secret.txt"), "secret")?;
        Ok((t, root, outside))
    }

    #[cfg(unix)]
    #[test]
    fn open_refuses_a_file_swapped_for_a_symlink_after_the_check() -> anyhow::Result<()> {
        let (_t, root, outside) = swap_fixture()?;
        let f = root.join("sub/f.txt");
        let res = open_checked(&root, "sub/f.txt", || {
            let _ = std::fs::remove_file(&f);
            let _ = std::os::unix::fs::symlink(outside.join("secret.txt"), &f);
        });
        assert!(res.is_err(), "opened the symlink's target");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn open_refuses_a_directory_swapped_for_a_symlink_after_the_check() -> anyhow::Result<()> {
        let (_t, root, outside) = swap_fixture()?;
        let res = open_checked(&root, "sub/f.txt", || {
            let _ = std::fs::rename(root.join("sub"), root.join("sub-moved"));
            let _ = std::os::unix::fs::symlink(&outside, root.join("sub"));
        });
        assert_eq!(res.err().map(|e| e.code).as_deref(), Some("forbidden"));
        Ok(())
    }

    /// The directory swapped out and back between the open and the re-check:
    /// the path checks out again, but the opened file is not the one there.
    #[cfg(unix)]
    #[test]
    fn open_refuses_a_file_that_is_not_the_one_rechecked() -> anyhow::Result<()> {
        let (_t, root, outside) = swap_fixture()?;
        let (sub, moved) = (root.join("sub"), root.join("sub-moved"));
        std::fs::rename(&sub, &moved)?;
        std::os::unix::fs::symlink(&outside, &sub)?;
        // Opened through the symlink, then the real directory comes back.
        let file = open_nofollow(&sub.join("f.txt"))?;
        std::fs::remove_file(&sub)?;
        std::fs::rename(&moved, &sub)?;
        let (again, _) = download_target(&root, "sub/f.txt")?;
        assert!(!same_file(&file.metadata()?, &std::fs::metadata(again)?));
        let (_, size, _) = open_download(&root, "sub/f.txt")?;
        assert_eq!(size, "inside".len() as u64);
        Ok(())
    }

    #[test]
    fn tokens_are_single_use_and_expire() {
        let t = Tokens::default();
        let a = t.issue("/r".into(), "a".into(), Default::default());
        assert!(t.consume(&a).is_some());
        assert!(t.consume(&a).is_none());
        let b = t.issue("/r".into(), "b".into(), Default::default());
        if let Some(g) = lock(&t.0).get_mut(&b) {
            g.expires = Instant::now();
        }
        assert!(t.consume(&b).is_none());
        assert!(t.consume("nope").is_none());
    }
}
