//! `project.clone` and its `clone` progress topic. Git clones into a hidden
//! staging directory next to the target (`git clone --progress`: jj's clone
//! prints no parseable progress), jj colocates it (`jj git init --colocate`)
//! and the result is renamed into place, so the target never holds a
//! half-cloned repo or one without jj. A failed, timed-out or
//! cancelled clone (the call's future is dropped) kills git's whole process
//! group and deletes the staging directory.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use paseo_core::Permission;
use paseo_core::{
    ApiError, ApiResult, Ctx, MethodOpts, Registry, SubEvent, Subscription, internal, lock,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::sync::watch;

use crate::git::{self, Lane};
use crate::{CloneParams, Opened, WorkspacesConfig, open_project};

pub const TOPIC: &str = "clone";
/// Stderr kept for the error message.
const STDERR_TAIL: usize = 8 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CloneProgress {
    /// `pending` (subscribed before the call), `running`, `done` or `failed`.
    pub state: String,
    /// Git's current phase: `Receiving objects`, `Resolving deltas`, ...
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl CloneProgress {
    fn state(state: &str) -> Self {
        Self {
            state: state.into(),
            ..Self::default()
        }
    }

    fn finished(&self) -> bool {
        self.state == "done" || self.state == "failed"
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CloneTopicParams {
    /// The `clone_id` passed to `project.clone`.
    pub clone_id: String,
}

/// The add-project flow's native clone request. Keep URL and target selection
/// here so the app sends one request with the shared caller's inputs.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GithubCloneParams {
    pub repo: String,
    pub target_directory: String,
    #[serde(default)]
    pub clone_protocol: Option<GithubCloneProtocol>,
    pub request_id: String,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum GithubCloneProtocol {
    Https,
    Ssh,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GithubCloneProject {
    pub project_id: String,
    pub project_key: String,
    pub project_display_name: String,
    pub project_root_path: String,
    pub project_kind: GithubProjectKind,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum GithubProjectKind {
    Git,
    Directory,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GithubCloneResult {
    pub request_id: String,
    pub repo: String,
    pub checkout_path: String,
    pub project: GithubCloneProject,
    pub error: Option<String>,
}

// Keep the existing RPC error code and git diagnostics for older callers. The app
// can recover the resolved destination without parsing git's localized stderr.
fn github_clone_failure(
    mut error: ApiError,
    request_id: &str,
    repo: &str,
    path: Option<&str>,
) -> ApiError {
    let data = error.data.get_or_insert_with(|| serde_json::json!({}));
    if let Some(fields) = data.as_object_mut() {
        fields.insert(
            "cloneFailure".into(),
            serde_json::json!({
                "requestId": request_id,
                "repo": redact_userinfo(repo),
                "checkoutPath": path,
                "project": null,
                "error": redact_userinfo(&error.message),
            }),
        );
    }
    error
}

struct NormalizedCloneRepo {
    url: String,
    display: String,
    name: String,
}

/// Whether `name` can be a checkout folder on this host (`windows` picks the
/// rule set). A full remote URL checks out into its last path segment, which
/// the forge mints: GitLab and Gitea allow `+`, `~` and non-ASCII where GitHub
/// does not, so only what the filesystem refuses is rejected, as in TS.
fn valid_checkout_dir_name(name: &str, windows: bool) -> bool {
    if matches!(name, "" | "." | "..")
        || name
            .chars()
            .any(|c| c == '/' || c == '\\' || c.is_control())
    {
        return false;
    }
    if !windows {
        return true;
    }
    // Windows forbids these characters, strips trailing dots and spaces, and
    // reserves device names with or without an extension.
    if name.contains(['<', '>', ':', '"', '|', '?', '*']) || name.ends_with(['.', ' ']) {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let reserved = matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
        || ((stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.len() == 4
            && matches!(stem.as_bytes()[3], b'1'..=b'9'));
    !reserved
}

fn valid_checkout_name(name: &str) -> bool {
    valid_checkout_dir_name(name, cfg!(windows))
}

fn valid_repo_segment(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// Mirrors `normalizeCloneRepository` in the shared TS daemon. Complete git
/// remotes retain their URL for cloning, while their public label omits user
/// info and credentials. Shorthand is GitHub-only and needs an explicit scheme.
fn normalize_github_clone_repo(
    repo: &str,
    protocol: Option<GithubCloneProtocol>,
) -> ApiResult<NormalizedCloneRepo> {
    let repo = repo.trim();
    if repo.is_empty() {
        return Err(ApiError::bad_request("repository is required"));
    }

    let invalid =
        || ApiError::bad_request("Repository must use owner/repo format or a git remote URL");
    let complete = if repo.contains("://") {
        let url = url::Url::parse(repo).map_err(|_| invalid())?;
        let host = url.host_str().ok_or_else(invalid)?;
        if !matches!(url.scheme(), "http" | "https" | "ssh")
            || !(host.starts_with('[') || valid_remote_host(host))
        {
            return Err(invalid());
        }
        Some(
            percent_encoding::percent_decode_str(url.path())
                .decode_utf8()
                .map_err(|_| invalid())?
                .into_owned(),
        )
    } else if let Some((user, remote)) = repo.split_once('@') {
        let (host, path) = remote.split_once(':').ok_or_else(invalid)?;
        if user.is_empty() || !valid_remote_host(host) {
            return Err(invalid());
        }
        Some(path.to_owned())
    } else {
        None
    };

    if let Some(path) = complete {
        let path = path.trim().trim_matches('/');
        let display = path.strip_suffix(".git").unwrap_or(path);
        let name = display.rsplit('/').next().unwrap_or_default();
        if !valid_checkout_name(name) {
            return Err(ApiError::bad_request(
                "Repository name contains invalid characters",
            ));
        }
        return Ok(NormalizedCloneRepo {
            url: repo.to_string(),
            display: display.to_string(),
            name: name.to_string(),
        });
    }

    let mut segments = repo.split('/');
    let owner = segments.next().unwrap_or_default();
    let raw_name = segments.next().unwrap_or_default();
    if owner.is_empty() || raw_name.is_empty() || segments.next().is_some() {
        return Err(ApiError::bad_request(
            "Repository must use owner/repo format or a git remote URL",
        ));
    }
    let name = raw_name.strip_suffix(".git").unwrap_or(raw_name);
    if !valid_repo_segment(owner) || !valid_repo_segment(name) {
        return Err(ApiError::bad_request(
            "Repository contains invalid characters",
        ));
    }
    let protocol = protocol.ok_or_else(|| {
        ApiError::bad_request("Clone protocol is required for owner/repo repository names")
    })?;
    let url = match protocol {
        GithubCloneProtocol::Ssh => format!("git@github.com:{owner}/{name}.git"),
        GithubCloneProtocol::Https => format!("https://github.com/{owner}/{name}.git"),
    };
    Ok(NormalizedCloneRepo {
        url,
        display: format!("{owner}/{name}"),
        name: name.to_string(),
    })
}

fn valid_remote_host(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    host.as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && host
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        && host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

fn validate_clone_id(id: &str) -> ApiResult<()> {
    if id.trim().is_empty() || id.len() > 128 || id.chars().any(char::is_control) {
        return Err(ApiError::bad_request("requestId is required"));
    }
    Ok(())
}

fn github_clone_dir(target_directory: &str, name: &str) -> ApiResult<String> {
    let parent = target_directory.trim();
    if parent.is_empty() {
        return Err(ApiError::bad_request("target directory is required"));
    }
    let trimmed_parent = parent.trim_end_matches(['/', '\\']);
    let parent = if trimmed_parent.is_empty() && parent.starts_with('/') {
        Path::new("/")
    } else {
        Path::new(trimmed_parent)
    };
    if !valid_checkout_name(name) {
        return Err(ApiError::bad_request(
            "Repository name contains invalid characters",
        ));
    }
    let parent =
        std::path::absolute(crate::expand_home(parent)).map_err(|e| ApiError::from_io(&e))?;
    Ok(parent.join(name).to_string_lossy().into_owned())
}

struct Entry {
    tx: watch::Sender<CloneProgress>,
    subs: usize,
    running: bool,
}

/// Progress channels by `clone_id`. An entry lives while a clone runs or a
/// subscriber holds it.
#[derive(Default)]
pub(crate) struct Clones {
    active: Mutex<HashMap<String, Entry>>,
}

impl Clones {
    fn entry<'a>(m: &'a mut HashMap<String, Entry>, id: &str) -> &'a mut Entry {
        m.entry(id.to_string()).or_insert_with(|| Entry {
            tx: watch::channel(CloneProgress::state("pending")).0,
            subs: 0,
            running: false,
        })
    }

    /// Claim `id` for a clone; `conflict` if one already runs under it.
    pub(crate) fn start(self: &Arc<Self>, id: &str) -> ApiResult<RunGuard> {
        let mut m = lock(&self.active);
        let e = Self::entry(&mut m, id);
        if e.running {
            return Err(ApiError::conflict(format!("clone {id} is already running")));
        }
        e.running = true;
        e.tx.send_replace(CloneProgress::state("running"));
        Ok(RunGuard {
            clones: self.clone(),
            id: id.to_string(),
            tx: e.tx.clone(),
        })
    }

    fn subscribe(self: &Arc<Self>, id: &str) -> (watch::Receiver<CloneProgress>, SubGuard) {
        let mut m = lock(&self.active);
        let e = Self::entry(&mut m, id);
        e.subs += 1;
        (
            e.tx.subscribe(),
            SubGuard {
                clones: self.clone(),
                id: id.to_string(),
            },
        )
    }

    fn release(&self, id: &str, sub: bool) {
        let mut m = lock(&self.active);
        if let Some(e) = m.get_mut(id) {
            if sub {
                e.subs = e.subs.saturating_sub(1);
            } else {
                e.running = false;
            }
            if e.subs == 0 && !e.running {
                m.remove(id);
            }
        }
    }
}

/// Publishes progress for one clone; marks it `failed` if dropped unfinished
/// (the call was cancelled).
pub(crate) struct RunGuard {
    clones: Arc<Clones>,
    id: String,
    tx: watch::Sender<CloneProgress>,
}

impl RunGuard {
    pub(crate) fn update(&self, f: impl FnOnce(&mut CloneProgress)) {
        self.tx.send_if_modified(|p| {
            let before = p.clone();
            f(p);
            *p != before
        });
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        self.tx.send_if_modified(|p| {
            if p.finished() {
                return false;
            }
            *p = CloneProgress {
                error: Some("cancelled".into()),
                ..CloneProgress::state("failed")
            };
            true
        });
        self.clones.release(&self.id, false);
    }
}

struct SubGuard {
    clones: Arc<Clones>,
    id: String,
}

impl Drop for SubGuard {
    fn drop(&mut self) {
        self.clones.release(&self.id, true);
    }
}

/// Owns the staging directory until it is renamed into place. Dropped while
/// armed, it kills git's process group (clone spawns `git-remote-*` and
/// `index-pack`, which would keep writing) and deletes the directory.
struct Staging {
    path: PathBuf,
    pgid: Option<u32>,
    armed: bool,
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", "--", &format!("-{pgid}")])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
        let path = std::mem::take(&mut self.path);
        // Killed processes may still be exiting; retry until the tree stays gone.
        std::thread::spawn(move || {
            for _ in 0..20 {
                match std::fs::remove_dir_all(&path) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    _ => return,
                }
            }
            tracing::warn!("could not remove clone staging dir {}", path.display());
        });
    }
}

/// `scheme://user:token@host/...` -> `scheme://***@host/...` for every URL in
/// `s`, so logs never carry clone credentials (git errors echo the URL).
pub(crate) fn redact_userinfo(s: &str) -> String {
    crate::git::redact(s)
}

/// `owner/repo.git`, `git@host:owner/repo`, `https://host/owner/repo/` -> `repo`.
pub(crate) fn repo_name(url: &str) -> Option<String> {
    let last = url
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\', ':'])
        .next()?;
    let name = last.strip_suffix(".git").unwrap_or(last);
    (!name.is_empty() && name != "." && name != "..").then(|| name.to_string())
}

fn non_empty(dir: &Path) -> bool {
    dir.exists()
        && std::fs::read_dir(dir)
            .map(|mut d| d.next().is_some())
            .unwrap_or(true)
}

fn target_exists(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir).is_ok()
}

/// `(phase, percent, current, total)`.
pub type Progress = (String, Option<u32>, Option<u64>, Option<u64>);

/// One `--progress` line: `Receiving objects:  45% (450/1000), 1.2 MiB | ...`,
/// `remote: Counting objects: 100% (5/5), done.`, `remote: Enumerating objects: 5, done.`
pub fn parse_progress(line: &str) -> Option<Progress> {
    let line = line.trim();
    let line = line.strip_prefix("remote:").map_or(line, str::trim_start);
    let (phase, rest) = line.split_once(':')?;
    if phase.is_empty() || !phase.chars().all(|c| c.is_ascii_alphabetic() || c == ' ') {
        return None;
    }
    let rest = rest.trim_start();
    let num = |s: &str| -> Option<u64> {
        let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
        s[..end].parse().ok()
    };
    let (percent, current, total) = match rest.split_once('%') {
        Some((pct, after)) => {
            let pct = pct.trim().parse::<u32>().ok()?;
            let (cur, tot) = after
                .split_once('(')
                .and_then(|(_, r)| r.split_once(')'))
                .and_then(|(inner, _)| inner.split_once('/'))
                .map(|(a, b)| (num(a), num(b)))
                .unwrap_or((None, None));
            (Some(pct.min(100)), cur, tot)
        }
        None => (None, Some(num(rest)?), None),
    };
    Some((phase.to_string(), percent, current, total))
}

async fn clone_project(
    ctx: &Ctx,
    cfg: &WorkspacesConfig,
    clones: &Arc<Clones>,
    p: CloneParams,
    reject_existing_empty: bool,
) -> ApiResult<Opened> {
    if p.url.starts_with('-') {
        return Err(ApiError::bad_request("invalid url"));
    }
    let run = match p.clone_id.as_deref() {
        Some(id) => Some(clones.start(id)?),
        None => None,
    };
    let url = redact_userinfo(&p.url);
    tracing::info!(url = %url, clone_id = ?p.clone_id, dir = ?p.dir, "project clone started");
    let started = std::time::Instant::now();
    let res = clone_into_with_policy(
        ctx,
        cfg,
        &p,
        run.as_ref(),
        git::NETWORK_TIMEOUT,
        reject_existing_empty,
    )
    .await;
    match &res {
        Ok(o) => tracing::info!(
            url = %url,
            project_id = %o.project.id,
            path = %o.project.path,
            ms = started.elapsed().as_millis() as u64,
            "project clone done"
        ),
        Err(e) => {
            tracing::warn!(url = %url, "project clone failed: {}", redact_userinfo(&e.message))
        }
    }
    if let Some(run) = &run {
        // The last phase stays: a subscriber that only sees the end still
        // learns how far git got.
        run.update(|s| match &res {
            Ok(_) => s.state = "done".into(),
            Err(e) => {
                s.state = "failed".into();
                s.error = Some(e.message.clone());
            }
        });
    }
    res
}

/// Where a clone lands: `dir` (a leading `~` is `$HOME`), else
/// `<clone_root>/<repo name>`.
pub(crate) fn target_dir(cfg: &WorkspacesConfig, p: &CloneParams) -> ApiResult<PathBuf> {
    if let Some(d) = &p.dir {
        return Ok(crate::expand_home(Path::new(d)));
    }
    let name = repo_name(&p.url)
        .ok_or_else(|| ApiError::bad_request("cannot derive a directory from the url"))?;
    let root = cfg
        .clone_root
        .as_deref()
        .map(crate::expand_home)
        .or_else(|| dirs::home_dir().map(|h| h.join("code")));
    Ok(root
        .ok_or_else(|| ApiError::bad_request("no home directory; pass dir"))?
        .join(name))
}

/// `timeout` bounds the whole `git clone` (tests shorten it).
pub(crate) async fn clone_into(
    ctx: &Ctx,
    cfg: &WorkspacesConfig,
    p: &CloneParams,
    run: Option<&RunGuard>,
    timeout: std::time::Duration,
) -> ApiResult<Opened> {
    clone_into_with_policy(ctx, cfg, p, run, timeout, false).await
}

async fn clone_into_with_policy(
    ctx: &Ctx,
    cfg: &WorkspacesConfig,
    p: &CloneParams,
    run: Option<&RunGuard>,
    timeout: std::time::Duration,
    reject_existing_empty: bool,
) -> ApiResult<Opened> {
    let dir = target_dir(cfg, p)?;
    // Before the download: a clone jj can't open is no use.
    let jj = crate::vcs::host_jj().await?;
    let exists = || ApiError::conflict(format!("{} already exists", dir.display()));
    if non_empty(&dir) || (reject_existing_empty && target_exists(&dir)) {
        return Err(exists());
    }
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return Err(ApiError::bad_request("invalid dir"));
    };
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|e| ApiError::from_io(&e))?;
    let mut staging = Staging {
        path: parent.join(format!(
            ".{}.paseo-clone-{}",
            name.to_string_lossy(),
            paseo_core::ids::secret(4)
        )),
        pgid: None,
        armed: true,
    };
    let staging_s = staging.path.to_string_lossy().into_owned();
    let args = ["clone", "--progress", "--", &p.url, &staging_s];

    let _slot = Lane::Network.permit().await?;
    let mut cmd = git::command(parent, &args);
    cmd.stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| ApiError::unavailable(format!("cannot run git: {e}")))?;
    staging.pgid = child.id();
    let mut stderr = child.stderr.take();

    let work = async {
        let mut tail: Vec<u8> = vec![];
        let mut line: Vec<u8> = vec![];
        let mut buf = [0u8; 4096];
        while let Some(err) = stderr.as_mut() {
            let n = err
                .read(&mut buf)
                .await
                .map_err(|e| ApiError::from_io(&e))?;
            if n == 0 {
                break;
            }
            tail.extend_from_slice(&buf[..n]);
            if tail.len() > 2 * STDERR_TAIL {
                tail.drain(..tail.len() - STDERR_TAIL);
            }
            for &b in &buf[..n] {
                if b == b'\r' || b == b'\n' {
                    if let (Some(run), Some((phase, percent, current, total))) =
                        (run, parse_progress(&String::from_utf8_lossy(&line)))
                    {
                        run.update(|s| {
                            s.phase = Some(phase);
                            s.percent = percent;
                            s.current = current;
                            s.total = total;
                        });
                    }
                    line.clear();
                } else if line.len() < 1024 {
                    line.push(b);
                }
            }
        }
        let status = child.wait().await.map_err(internal)?;
        ApiResult::Ok((status, tail))
    };
    let (status, tail) = tokio::time::timeout(timeout, work)
        .await
        .map_err(|_| git::git_error(&args, None, "timed out"))??;
    // The leader exited; its group may still hold stragglers until cleanup.
    if !status.success() {
        let text = String::from_utf8_lossy(&tail);
        // Progress lines are noise in an error; keep git's messages.
        let msg: Vec<&str> = text
            .split(['\r', '\n'])
            .filter(|l| !l.trim().is_empty() && parse_progress(l).is_none())
            .collect();
        return Err(git::git_error(&args, status.code(), msg.join("\n").trim()));
    }
    staging.pgid = None;
    // jj records the workspace root; it follows the rename on its next command.
    jj.git_init(&staging.path, true).await?;
    publish_clone(&staging.path, &dir, reject_existing_empty)?;
    staging.armed = false;
    open_project(ctx, &dir.to_string_lossy()).await
}

/// Strict callers must not replace a destination created after the preflight.
/// The kernel arbitrates publication; an existence check cannot reserve a path.
fn publish_clone(staging: &Path, dir: &Path, reject_existing_empty: bool) -> ApiResult<()> {
    let exists = || ApiError::conflict(format!("{} already exists", dir.display()));
    let result = if reject_existing_empty {
        #[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
        return Err(ApiError::unsupported(
            "atomic clone publication is unavailable on this platform",
        ));
        #[cfg(any(target_vendor = "apple", target_os = "linux"))]
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            staging,
            rustix::fs::CWD,
            dir,
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(std::io::Error::from)
    } else {
        // Legacy clones may replace an empty target directory.
        if non_empty(dir) {
            return Err(exists());
        }
        if dir.exists() {
            let _ = std::fs::remove_dir(dir);
        }
        std::fs::rename(staging, dir)
    };
    result.map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists || target_exists(dir) {
            exists()
        } else {
            internal(e)
        }
    })
}

/// `clones` is shared with `workspace.move`, which reports on the same topic.
pub(crate) fn register(reg: &mut Registry, cfg: Arc<WorkspacesConfig>, clones: Arc<Clones>) {
    #[cfg(any(target_vendor = "apple", target_os = "linux"))]
    reg.capability("project_clone_github");
    let github_cfg = cfg.clone();
    let github_clones = clones.clone();
    reg.method(
        "project.clone.github",
        MethodOpts::client("Clone a GitHub repository and open it as a project")
            .permission(Permission::WorkspaceManage),
        move |req, p: GithubCloneParams| {
            let (cfg, clones) = (github_cfg.clone(), github_clones.clone());
            async move {
                validate_clone_id(&p.request_id)?;
                let normalized = normalize_github_clone_repo(&p.repo, p.clone_protocol)
                    .map_err(|e| github_clone_failure(e, &p.request_id, p.repo.trim(), None))?;
                let checkout =
                    github_clone_dir(&p.target_directory, &normalized.name).map_err(|e| {
                        github_clone_failure(e, &p.request_id, &normalized.display, None)
                    })?;
                let params = CloneParams {
                    url: normalized.url,
                    dir: Some(checkout.clone()),
                    clone_id: Some(p.request_id.clone()),
                };
                let opened = clone_project(&req.ctx, &cfg, &clones, params, true)
                    .await
                    .map_err(|e| {
                        github_clone_failure(e, &p.request_id, &normalized.display, Some(&checkout))
                    })?;
                let project = opened.project;
                let name = repo_name(&project.path).unwrap_or_else(|| project.name.clone());
                let project_id = project.id.clone();
                Ok(GithubCloneResult {
                    request_id: p.request_id,
                    repo: normalized.display,
                    checkout_path: project.path.clone(),
                    project: GithubCloneProject {
                        project_id: project_id.clone(),
                        project_key: project
                            .root_commit
                            .map(|root| format!("root:{root}"))
                            .or(project.key)
                            .unwrap_or(project_id),
                        project_display_name: if project.name.is_empty() {
                            name
                        } else {
                            project.name
                        },
                        project_root_path: project.path,
                        project_kind: if project.jj.is_some() {
                            GithubProjectKind::Git
                        } else {
                            GithubProjectKind::Directory
                        },
                    },
                    error: None,
                })
            }
        },
    );
    let c = clones.clone();
    reg.method(
        "project.clone",
        MethodOpts::client(
            "git clone a URL (into ~/code/<repo> by default), colocate jj and open it; progress on the `clone` topic",
        ).permission(Permission::WorkspaceManage),
        move |req, p: CloneParams| {
            let (cfg, clones) = (cfg.clone(), c.clone());
            async move { clone_project(&req.ctx, &cfg, &clones, p, false).await }
        },
    );
    reg.topic::<CloneTopicParams, _, _>(
        TOPIC,
        MethodOpts::client("Progress of a `project.clone` started with this `clone_id`")
            .permission(Permission::WorkspaceManage),
        move |req| {
            let clones = clones.clone();
            async move {
                let p: CloneTopicParams = serde_json::from_value(req.params)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                let (mut rx, guard) = clones.subscribe(&p.clone_id);
                let first = rx.borrow_and_update().clone();
                let snapshot = serde_json::to_value(&first).map_err(internal)?;
                let done = first.finished();
                let events = futures::stream::unfold(
                    (rx, guard, done, 0u64),
                    |(mut rx, guard, done, seq)| async move {
                        if done || rx.changed().await.is_err() {
                            return None;
                        }
                        let v = rx.borrow_and_update().clone();
                        let done = v.finished();
                        let delta = serde_json::to_value(&v).ok()?;
                        let seq = seq + 1;
                        Some((SubEvent::Delta { seq, delta }, (rx, guard, done, seq)))
                    },
                )
                .boxed();
                Ok(Subscription {
                    snapshot: Some(snapshot),
                    seq: 0,
                    binary: false,
                    watch: None,
                    events,
                })
            }
        },
    );
    reg.topic_events::<CloneProgress, CloneProgress>(TOPIC);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_publication_preserves_a_destination_created_after_preflight() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let staging = tmp.path().join("staging");
        let target = tmp.path().join("repo");
        std::fs::create_dir(&staging)?;
        std::fs::write(staging.join("clone.txt"), "cloned")?;
        assert!(!target_exists(&target));
        // Another process wins the destination after preflight but before publish.
        std::fs::create_dir(&target)?;
        let error =
            publish_clone(&staging, &target, true).expect_err("must not replace the winner");
        assert_eq!(error.code, paseo_protocol::code::CONFLICT);
        assert!(target.is_dir());
        assert_eq!(std::fs::read_dir(&target)?.count(), 0);
        assert!(staging.join("clone.txt").exists());

        // The legacy operation retains its empty-directory replacement policy.
        publish_clone(&staging, &target, false)?;
        assert!(target.join("clone.txt").exists());
        assert!(!staging.exists());

        let fresh = tmp.path().join("fresh");
        publish_clone(&target, &fresh, true)?;
        assert!(fresh.join("clone.txt").exists());
        assert!(!target.exists());
        Ok(())
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args([
                "-c",
                "init.defaultBranch=main",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .output();
        assert!(
            out.as_ref().is_ok_and(|o| o.status.success()),
            "git {args:?}: {out:?}"
        );
    }

    /// `project.clone` waits for a network-lane slot: with every slot held it
    /// stays pending, and it clones once one is released.
    #[tokio::test]
    async fn clone_waits_for_a_network_slot() -> anyhow::Result<()> {
        use std::time::Duration;
        let tmp = tempfile::tempdir()?;
        let config = paseo_core::config::Config {
            home: tmp.path().join("home"),
            ..Default::default()
        };
        let ctx = Ctx::with_db(config, paseo_core::db::Db::open_in_memory()?)?;
        let mut reg = ctx.new_registry();
        crate::init(&ctx, &mut reg).await?;
        ctx.install_registry(reg);

        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src)?;
        std::fs::write(src.join("a.txt"), "one\n")?;
        git(&src, &["init", "-q"]);
        git(&src, &["add", "-A"]);
        git(&src, &["commit", "-qm", "init"]);
        let bare = tmp.path().join("remote.git");
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                "--bare",
                &src.to_string_lossy(),
                &bare.to_string_lossy(),
            ],
        );
        let target = tmp.path().join("copy");

        // Other tests in this binary share the lane; wait for their slots.
        let mut held = vec![];
        for _ in 0..git::LANE_SLOTS[Lane::Network as usize] {
            held.push(
                tokio::time::timeout(Duration::from_secs(60), Lane::Network.permit()).await??,
            );
        }
        let client = paseo_core::Caller::client("test");
        let params = serde_json::json!({"url": bare, "dir": target});
        let mut call = Box::pin(ctx.call_local(client, "project.clone", params, None, None));
        assert!(
            tokio::time::timeout(Duration::from_millis(500), &mut call)
                .await
                .is_err(),
            "clone ran without a network slot"
        );
        assert!(!target.exists());
        let staging = std::fs::read_dir(tmp.path())?
            .filter_map(Result::ok)
            .any(|d| d.file_name().to_string_lossy().contains("paseo-clone"));
        assert!(!staging, "git started before a slot was free");

        drop(held);
        let r = tokio::time::timeout(Duration::from_secs(60), call).await??;
        assert_eq!(r["project"]["name"], serde_json::json!("copy"));
        assert!(target.join("a.txt").exists());
        Ok(())
    }

    #[test]
    fn parses_progress_lines() {
        assert_eq!(
            parse_progress("Receiving objects:  45% (450/1000), 1.20 MiB | 2.00 MiB/s"),
            Some(("Receiving objects".into(), Some(45), Some(450), Some(1000)))
        );
        assert_eq!(
            parse_progress("remote: Counting objects: 100% (5/5), done."),
            Some(("Counting objects".into(), Some(100), Some(5), Some(5)))
        );
        assert_eq!(
            parse_progress("remote: Enumerating objects: 5, done."),
            Some(("Enumerating objects".into(), None, Some(5), None))
        );
        assert_eq!(parse_progress("Cloning into '/tmp/x'..."), None);
        assert_eq!(parse_progress("fatal: repository 'x' does not exist"), None);
        assert_eq!(parse_progress(""), None);
    }

    #[test]
    fn redacts_clone_credentials() {
        assert_eq!(
            redact_userinfo("fatal: https://u:tok@github.com/o/r.git failed"),
            "fatal: https://***@github.com/o/r.git failed"
        );
        assert_eq!(redact_userinfo("git@github.com:o/r"), "git@github.com:o/r");
    }

    #[test]
    fn checkout_directory_names_follow_the_host_filesystem() {
        for name in [
            "my-app",
            "weird+name",
            "group.sub",
            "~user-project",
            "héllo-世界",
        ] {
            assert!(valid_checkout_dir_name(name, false), "{name}");
        }
        for name in ["", ".", "..", "team/name", "team\\name", "nul\u{0}name"] {
            assert!(!valid_checkout_dir_name(name, false), "{name:?}");
        }
        for name in ["my-app", "weird+name", "héllo"] {
            assert!(valid_checkout_dir_name(name, true), "{name}");
        }
        for name in [
            "my-app.",
            "my-app ",
            "CON",
            "con.txt",
            "COM1",
            "file:name",
            "a*b",
        ] {
            assert!(!valid_checkout_dir_name(name, true), "{name}");
        }
    }

    #[test]
    fn repo_names() {
        assert_eq!(repo_name("https://h/o/r.git/").as_deref(), Some("r"));
        assert_eq!(repo_name("git@h:o/r").as_deref(), Some("r"));
        assert_eq!(repo_name("https://h/o/.."), None);
    }

    #[test]
    fn github_clone_inputs_match_shared_callers() -> anyhow::Result<()> {
        assert!(normalize_github_clone_repo("owner/repo", None).is_err());
        let https = normalize_github_clone_repo("owner/repo.git", Some(GithubCloneProtocol::Https))
            .expect("valid HTTPS shorthand");
        assert_eq!(https.url, "https://github.com/owner/repo.git");
        assert_eq!(https.display, "owner/repo");
        let ssh = normalize_github_clone_repo("owner/repo.git", Some(GithubCloneProtocol::Ssh))
            .expect("valid SSH shorthand");
        assert_eq!(ssh.url, "git@github.com:owner/repo.git");
        let remote = normalize_github_clone_repo("https://user:secret@git.example/o/r.git/", None)
            .expect("valid remote URL");
        assert_eq!(remote.url, "https://user:secret@git.example/o/r.git/");
        assert_eq!(remote.display, "o/r");
        assert_eq!(remote.name, "r");
        let escaped = normalize_github_clone_repo("https://git.example/o%2Fr.git", None)
            .expect("valid percent-encoded remote path");
        assert_eq!(escaped.display, "o/r");
        assert_eq!(escaped.name, "r");
        assert!(normalize_github_clone_repo("https://git.example:99999/o/r", None).is_err());
        let scp =
            normalize_github_clone_repo("git@github.com:o/r.git", None).expect("valid scp remote");
        assert_eq!(scp.display, "o/r");
        assert!(
            normalize_github_clone_repo("owner/../repo", Some(GithubCloneProtocol::Https)).is_err()
        );
        assert_eq!(
            github_clone_dir("/tmp/repos///", "repo").expect("valid target directory"),
            "/tmp/repos/repo"
        );
        assert_eq!(
            github_clone_dir("/", "repo").expect("root target is valid"),
            "/repo"
        );
        assert!(github_clone_dir("/tmp", "..").is_err());
        assert!(github_clone_dir("/tmp", "../escape").is_err());
        assert!(github_clone_dir(" ", "repo").is_err());
        assert_eq!(
            github_clone_dir("~/repos/", "repo")?,
            crate::expand_home(Path::new("~/repos/repo")).to_string_lossy()
        );
        // A full URL's name only has to be a directory name (upstream #13010).
        for (url, name) in [
            ("https://git.example/o/bad%20name", "bad name"),
            ("http://127.0.0.1:8080/weird+name.git", "weird+name"),
            (
                "https://git.example/g/h%C3%A9llo-%E4%B8%96%E7%95%8C.git",
                "héllo-世界",
            ),
            ("git@git.example:g/~user-project.git", "~user-project"),
            ("git@git.example:g/group.sub", "group.sub"),
        ] {
            assert_eq!(normalize_github_clone_repo(url, None)?.name, name, "{url}");
            assert!(github_clone_dir("/tmp", name).is_ok(), "{name}");
        }
        for url in [
            "git@127.0.0.1:team/..",
            "https://git.example/o/a%5Cb",
            "https://git.example/o/a%00b",
        ] {
            assert_eq!(
                normalize_github_clone_repo(url, None)
                    .err()
                    .map(|e| e.message),
                Some("Repository name contains invalid characters".to_string()),
                "{url}"
            );
        }
        // Shorthand builds a GitHub URL, so it keeps GitHub's character class.
        assert!(
            normalize_github_clone_repo("owner/weird+name", Some(GithubCloneProtocol::Https))
                .is_err()
        );
        for id in ["", "   ", "bad\nrequest", &"x".repeat(129)] {
            assert!(validate_clone_id(id).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn github_clone_returns_shared_payload_and_allows_retry_after_conflict()
    -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let config = paseo_core::config::Config {
            home: tmp.path().join("home"),
            ..Default::default()
        };
        let ctx = Ctx::with_db(config, paseo_core::db::Db::open_in_memory()?)?;
        let mut reg = ctx.new_registry();
        crate::init(&ctx, &mut reg).await?;
        ctx.install_registry(reg);

        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src)?;
        std::fs::write(src.join("a.txt"), "one\n")?;
        git(&src, &["init", "-q"]);
        git(&src, &["add", "-A"]);
        git(&src, &["commit", "-qm", "init"]);
        let bare = tmp.path().join("repo.git");
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                "--bare",
                &src.to_string_lossy(),
                &bare.to_string_lossy(),
            ],
        );
        git(&bare, &["update-server-info"]);

        async fn serve_repo(
            axum::extract::State(repo): axum::extract::State<PathBuf>,
            axum::extract::Path(path): axum::extract::Path<String>,
        ) -> impl axum::response::IntoResponse {
            let Some(relative) = path.strip_prefix("owner/repo.git/") else {
                return (axum::http::StatusCode::NOT_FOUND, Vec::new());
            };
            if std::path::Path::new(relative)
                .components()
                .any(|component| !matches!(component, std::path::Component::Normal(_)))
            {
                return (axum::http::StatusCode::NOT_FOUND, Vec::new());
            }
            match tokio::fs::read(repo.join(relative)).await {
                Ok(bytes) => (axum::http::StatusCode::OK, bytes),
                Err(_) => (axum::http::StatusCode::NOT_FOUND, Vec::new()),
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let app = axum::Router::new()
            .route("/{*path}", axum::routing::get(serve_repo))
            .with_state(bare);
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let parent = tmp.path().join("projects");
        let target = parent.join("repo");
        std::fs::create_dir_all(&target)?;

        let caller = paseo_core::Caller::client("test");
        let params = serde_json::json!({
            "repo": format!("http://{address}/owner/repo.git"),
            "targetDirectory": format!("{}///", parent.display()),
            "requestId": "retry-1"
        });
        let first = ctx
            .call_local(
                caller.clone(),
                "project.clone.github",
                params.clone(),
                None,
                None,
            )
            .await;
        let error = first.expect_err("existing empty target must be rejected");
        assert_eq!(error.code, paseo_protocol::code::CONFLICT);
        assert!(target.is_dir());
        let failure = &error.data.expect("clone failure")["cloneFailure"];
        assert_eq!(failure["requestId"], "retry-1");
        assert_eq!(failure["repo"], "owner/repo");
        assert_eq!(failure["checkoutPath"], target.to_string_lossy().as_ref());
        assert_eq!(failure["project"], serde_json::Value::Null);
        assert_eq!(failure["error"], error.message);

        std::fs::remove_dir(&target)?;
        let mut missing = params.clone();
        missing["repo"] =
            serde_json::json!(format!("http://user:secret@{address}/missing/repo.git"));
        let rejected = ctx
            .call_local(caller.clone(), "project.clone.github", missing, None, None)
            .await
            .expect_err("missing repository");
        assert!(!serde_json::to_string(&rejected)?.contains("secret"));
        assert!(!target.exists());
        assert!(std::fs::read_dir(&parent)?.next().is_none());
        let retry = ctx
            .call_local(caller, "project.clone.github", params, None, None)
            .await?;
        assert_eq!(retry["requestId"], "retry-1");
        assert_eq!(retry["repo"], "owner/repo");
        let canonical_target = target.canonicalize()?;
        assert_eq!(
            retry["checkoutPath"],
            canonical_target.to_string_lossy().as_ref()
        );
        assert_eq!(
            retry["project"]["projectRootPath"],
            canonical_target.to_string_lossy().as_ref()
        );
        assert_eq!(retry["project"]["projectKind"], "git");
        assert_eq!(retry["project"]["projectDisplayName"], "repo");
        assert!(retry["project"]["projectKey"].as_str().is_some());
        assert!(target.join("a.txt").exists());

        let service = ctx
            .services
            .get::<dyn paseo_core::services::WorkspaceService>()
            .expect("workspaces service");
        let subdirectory = target.join("subdir");
        std::fs::create_dir(&subdirectory)?;
        let workspace = service
            .find_for_dir(&subdirectory.to_string_lossy())
            .await?;
        assert_eq!(
            workspace.project_id,
            retry["project"]["projectId"]
                .as_str()
                .expect("response project id is a string")
        );

        server.abort();
        Ok(())
    }
}
