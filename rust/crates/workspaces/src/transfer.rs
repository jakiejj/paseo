//! `workspace.move` (V2-SPEC V8): move a workspace's branch, and optionally
//! its uncommitted changes, to another host in the cluster. No shared remote
//! needs the branch: the commits travel as a `git bundle`.
//!
//! 1. The source snapshots the working tree (`snapshot_worktree`)
//!    to `refs/paseo/move/<move id>` when asked to carry uncommitted work, and
//!    writes a bundle of the branch (and that ref) relative to the project's
//!    default branch.
//! 2. It calls `workspace.move.receive` on the target, which pulls the bundle
//!    back over the cluster route through the binary topic
//!    `workspace.move.bundle` (64 KiB frames; a broken-off transfer resumes
//!    at the byte it reached). A target that lacks the default branch's
//!    commits gets a full bundle instead.
//! 3. The target finds the project by its normalized remote (cloning it when
//!    it has none), fetches the bundle, adds a worktree on the branch and
//!    lays the snapshot over it as uncommitted changes. Progress goes to the
//!    `clone` topic under `clone_id`.
//!
//! Agents stay where they are, unless the move asks for `agents: "handoff"`
//! (V3-SPEC W10): then a running agent in the workspace refuses the move up
//! front, and after the move each agent is handed off (`agent.handoff`, seed
//! mode `full`) to the same provider and model in the new workspace.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use futures::StreamExt;
use paseo_core::ids::new_id;
use paseo_core::{
    ApiError, ApiResult, Caller, Ctx, MethodOpts, Registry, SubEvent, Subscription, internal, lock,
};
use paseo_protocol::types::{Agent, AgentStatus, Project, Workspace};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::clone::{self, Clones, RunGuard};
use crate::{CloneParams, CreateParams, WorkspacesConfig, git, remote, store};

const BUNDLE_TOPIC: &str = "workspace.move.bundle";
const RECEIVE: &str = "workspace.move.receive";
const MOVE_REF: &str = "refs/paseo/move";
const CHUNK: usize = 64 * 1024;
/// Resubscribes after a broken-off transfer before giving up.
const MAX_RESUMES: usize = 5;

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct MoveParams {
    /// Workspace id on this host, or `<host>/<id>` (then routed to that host).
    pub workspace: String,
    /// Host id or name to move it to.
    pub to_host: String,
    /// Carry uncommitted changes (tracked and untracked, not ignored).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carry_uncommitted: Option<bool>,
    /// Archive the source workspace once the target has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_source: Option<bool>,
    /// Progress on the target's `clone` topic under this id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clone_id: Option<String>,
    /// Where the target clones the project when it has none with this
    /// remote; default as `project.clone`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// What happens to the workspace's agents; default `stay`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<MoveAgents>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MoveAgents {
    /// They stay on the source host.
    #[default]
    Stay,
    /// Each is handed off to the same provider and model in the moved
    /// workspace (seed mode `full`); a running agent refuses the move.
    Handoff,
}

/// One agent `agents: "handoff"` handed off (or failed to).
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct HandedOff {
    /// The source agent (archived once handed off).
    pub id: String,
    /// The new agent on the target host, `<host>/<id>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Why the handoff failed; the source agent stays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Moved {
    /// The target host's id.
    pub host: String,
    /// The target's project (found by remote, or cloned).
    pub project: Project,
    /// The new workspace on the target.
    pub workspace: Workspace,
    /// The target had no project with this remote and cloned one.
    pub cloned: bool,
    /// Uncommitted changes were carried over.
    pub carried: bool,
    pub source_archived: bool,
    /// With `agents: "handoff"`: each agent of the source workspace.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<HandedOff>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ReceiveParams {
    pub source_host: String,
    pub move_id: String,
    /// Raw remote URL, for cloning.
    pub remote_url: String,
    /// Normalized remote, for finding the project.
    pub remote: String,
    pub branch: String,
    pub title: String,
    #[serde(default)]
    pub base: Option<String>,
    /// The bundle carries `refs/paseo/move/<move id>` with the working tree.
    pub snapshot: bool,
    #[serde(default)]
    pub clone_id: Option<String>,
    #[serde(default)]
    pub dir: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Received {
    pub host: String,
    pub project: Project,
    pub workspace: Workspace,
    pub cloned: bool,
    pub carried: bool,
}

/// The `workspace.move.bundle` snapshot. The bundle follows as bytes on the
/// subscription's binary channel, then one [`BundleDone`] delta.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct BundleSnapshot {
    /// Bundle size in bytes.
    pub size: u64,
    /// Whether it holds the whole branch history.
    pub full: bool,
}

/// The only JSON delta of `workspace.move.bundle`, after the last byte.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct BundleDone {
    /// Always `true`.
    pub done: bool,
    pub size: u64,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BundleParams {
    pub move_id: String,
    /// The whole branch history instead of only what the default branch lacks.
    #[serde(default)]
    pub full: bool,
    /// Byte to start at (resuming a broken-off transfer).
    #[serde(default)]
    pub offset: u64,
}

// ---------------------------------------------------------------- source

/// One move in flight on the source host.
struct Outgoing {
    repo: PathBuf,
    branch: String,
    snap_ref: Option<String>,
    /// Excluded from a thin bundle (`^base`).
    base: Option<String>,
    dir: PathBuf,
    /// `full` -> (file, whether it really is full).
    built: tokio::sync::Mutex<HashMap<bool, (PathBuf, bool)>>,
}

impl Outgoing {
    /// The bundle file, written on first use. A thin bundle that would be
    /// empty (the branch is on the default branch) is a full one.
    async fn bundle(&self, full: bool) -> ApiResult<(PathBuf, bool)> {
        let mut built = self.built.lock().await;
        if let Some(b) = built.get(&full) {
            return Ok(b.clone());
        }
        let head = format!("refs/heads/{}", self.branch);
        let mut refs = vec![head];
        refs.extend(self.snap_ref.clone());
        let res = match (&self.base, full) {
            (Some(base), false) => {
                let thin = self.dir.join("thin.bundle");
                let mut r = refs.clone();
                r.push(format!("^{base}"));
                match self.create(&thin, &r).await {
                    Ok(()) => (thin, false),
                    Err(e) => {
                        tracing::debug!("thin move bundle: {}; sending full", e.message);
                        let f = self.dir.join("full.bundle");
                        self.create(&f, &refs).await?;
                        (f, true)
                    }
                }
            }
            _ => {
                let f = self.dir.join("full.bundle");
                self.create(&f, &refs).await?;
                (f, true)
            }
        };
        built.insert(full, res.clone());
        if res.1 {
            built.insert(true, res.clone());
        }
        Ok(res)
    }

    async fn create(&self, file: &Path, revs: &[String]) -> ApiResult<()> {
        let file_s = file.to_string_lossy().into_owned();
        let mut args = vec!["bundle", "create", file_s.as_str()];
        args.extend(revs.iter().map(String::as_str));
        git::git(&self.repo).network().run(&args).await.map(drop)
    }
}

#[derive(Default)]
struct Moves {
    out: Mutex<HashMap<String, Arc<Outgoing>>>,
}

/// Removes a move's entry, its bundle files and its snapshot ref on drop
/// (success, failure or a cancelled call).
struct OutGuard {
    moves: Arc<Moves>,
    id: String,
    out: Arc<Outgoing>,
}

impl Drop for OutGuard {
    fn drop(&mut self) {
        lock(&self.moves.out).remove(&self.id);
        let (repo, snap, dir) = (
            self.out.repo.clone(),
            self.out.snap_ref.clone(),
            self.out.dir.clone(),
        );
        std::thread::spawn(move || {
            if let Some(r) = snap {
                let _ = delete_ref(&repo, &r);
            }
            let _ = std::fs::remove_dir_all(dir);
        });
    }
}

/// Blocking `git update-ref -d` for drop guards (which run on any thread).
fn delete_ref(repo: &Path, r: &str) -> std::io::Result<std::process::Output> {
    std::process::Command::new("git")
        .args(["update-ref", "-d", r])
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .output()
}

/// The ref a thin bundle leaves out: `origin/HEAD`, else `origin/main`,
/// `origin/master`, `main`, `master`; `None` sends the whole history.
async fn default_branch(repo: &Path) -> Option<String> {
    if let Ok(s) = git::git(repo)
        .ok_codes(&[0])
        .run(&["symbolic-ref", "-q", "refs/remotes/origin/HEAD"])
        .await
        && !s.trim().is_empty()
    {
        return Some(s.trim().to_string());
    }
    for r in [
        "refs/remotes/origin/main",
        "refs/remotes/origin/master",
        "refs/heads/main",
        "refs/heads/master",
    ] {
        if verify(repo, r).await.is_some() {
            return Some(r.to_string());
        }
    }
    None
}

/// The commit `rev` names, if any.
async fn verify(repo: &Path, rev: &str) -> Option<String> {
    git::git(repo)
        .run(&["rev-parse", "-q", "--verify", &format!("{rev}^{{commit}}")])
        .await
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

async fn move_workspace(
    ctx: &Ctx,
    moves: &Arc<Moves>,
    caller: &Caller,
    p: MoveParams,
) -> ApiResult<Moved> {
    let id = match p.workspace.split_once('/') {
        Some((host, id)) if !ctx.is_local_host(Some(host)) => {
            let mut params = serde_json::to_value(&p).map_err(internal)?;
            params["workspace"] = json!(id);
            let v = ctx
                .call(caller, Some(host), "workspace.move", params)
                .await?;
            return serde_json::from_value(v).map_err(internal);
        }
        Some((_, id)) => id.to_string(),
        None => p.workspace.clone(),
    };
    let to_host = ctx.resolve_host(&p.to_host);
    if ctx.is_local_host(Some(&to_host)) {
        return Err(ApiError::bad_request(
            "the workspace is already on this host",
        ));
    }
    let w = store::workspace(ctx, &id).await?;
    if w.archived {
        return Err(ApiError::bad_request("the workspace is archived"));
    }
    let project = store::project(ctx, &w.project_id).await?;
    if !project.git {
        return Err(ApiError::bad_request("only git workspaces can move"));
    }
    let repo = PathBuf::from(&project.path);
    let dir = PathBuf::from(&w.path);
    let branch = git::current_branch(&dir).await.ok_or_else(|| {
        ApiError::bad_request("the workspace has a detached HEAD; check out a branch first")
    })?;
    let remote_url = remote::url(&repo).await.ok_or_else(|| {
        ApiError::bad_request(
            "the project has no git remote; the target host finds or clones the project by it",
        )
    })?;
    let remote_key = remote::normalize(&remote_url)
        .ok_or_else(|| ApiError::bad_request("the project's remote URL is empty"))?;
    let handoff = p.agents.unwrap_or_default() == MoveAgents::Handoff;
    let agents = if handoff {
        agents_to_hand_off(ctx, caller, &id).await?
    } else {
        vec![]
    };

    let move_id = new_id("mov");
    let snap_ref = if p.carry_uncommitted.unwrap_or(false) {
        let status = git::git(&dir)
            .run(&["status", "--porcelain", "--untracked-files=all"])
            .await?;
        if status.trim().is_empty() {
            None
        } else {
            let commit = snapshot_worktree(&dir, &format!("paseo move {move_id}")).await?;
            let r = format!("{MOVE_REF}/{move_id}");
            git::git(&repo).run(&["update-ref", &r, &commit]).await?;
            Some(r)
        }
    } else {
        None
    };
    let tmp = ctx.config.home.join("moves").join(format!("out-{move_id}"));
    let out = Arc::new(Outgoing {
        repo: repo.clone(),
        branch: branch.clone(),
        snap_ref,
        base: default_branch(&repo).await,
        dir: tmp.clone(),
        built: Default::default(),
    });
    lock(&moves.out).insert(move_id.clone(), out.clone());
    let guard = OutGuard {
        moves: moves.clone(),
        id: move_id.clone(),
        out: out.clone(),
    };
    tokio::fs::create_dir_all(&tmp)
        .await
        .map_err(|e| ApiError::from_io(&e))?;
    // Built before the target is involved, so a git failure here stops early.
    out.bundle(false).await?;

    tracing::info!(workspace_id = %id, move_id = %move_id, to_host = %p.to_host, branch = %branch, carry = out.snap_ref.is_some(), "workspace move started");
    let params = ReceiveParams {
        source_host: ctx.host_id.clone(),
        move_id: move_id.clone(),
        remote_url,
        remote: remote_key,
        branch,
        title: w.title.clone(),
        base: w.base.clone(),
        snapshot: out.snap_ref.is_some(),
        clone_id: p.clone_id.clone(),
        dir: p.dir.clone(),
    };
    let res = ctx
        .call(
            &Caller::Internal,
            Some(&to_host),
            RECEIVE,
            serde_json::to_value(&params).map_err(internal)?,
        )
        .await;
    drop(guard);
    let r: Received = match res {
        Ok(v) => serde_json::from_value(v).map_err(internal)?,
        Err(e) => {
            tracing::warn!(workspace_id = %id, move_id = %move_id, "workspace move failed: {}", git::redact(&e.message));
            return Err(e);
        }
    };
    tracing::info!(workspace_id = %id, move_id = %move_id, to_host = %r.host, target_workspace = %r.workspace.id, "workspace moved");
    let mut handed = Vec::with_capacity(agents.len());
    for a in &agents {
        handed.push(hand_off(ctx, caller, a, &r.host, &r.workspace.id).await);
    }
    let mut source_archived = false;
    if p.archive_source.unwrap_or(false) {
        match crate::archive_workspace(ctx, &id).await {
            Ok(_) => source_archived = true,
            // The move itself succeeded; the source just stays.
            Err(e) => {
                tracing::warn!(workspace_id = %id, "archive after move failed: {}", e.message)
            }
        }
    }
    Ok(Moved {
        host: r.host,
        project: r.project,
        workspace: r.workspace,
        cloned: r.cloned,
        carried: r.carried,
        source_archived,
        agents: handed,
    })
}

/// The workspace's unarchived agents, all idle; a running one refuses the
/// move with a list of them, before anything is bundled.
async fn agents_to_hand_off(
    ctx: &Ctx,
    caller: &Caller,
    workspace_id: &str,
) -> ApiResult<Vec<Agent>> {
    let v = ctx
        .call(
            caller,
            None,
            "agent.list",
            json!({"workspace_id": workspace_id, "archived": false}),
        )
        .await?;
    let agents: Vec<Agent> = serde_json::from_value(v).map_err(internal)?;
    let busy: Vec<String> = agents
        .iter()
        .filter(|a| {
            matches!(
                a.status,
                AgentStatus::Starting | AgentStatus::Running | AgentStatus::Blocked
            )
        })
        .map(|a| format!("{} ({}, {})", a.title, a.id, status_str(a.status)))
        .collect();
    if !busy.is_empty() {
        return Err(ApiError::conflict(format!(
            "agents are running in the workspace; wait for them to finish or cancel them, then move: {}",
            busy.join(", ")
        )));
    }
    Ok(agents)
}

fn status_str(s: AgentStatus) -> &'static str {
    match s {
        AgentStatus::Starting => "starting",
        AgentStatus::Idle => "idle",
        AgentStatus::Running => "running",
        AgentStatus::Blocked => "waiting for a permission",
        AgentStatus::Error => "error",
        AgentStatus::Closed => "closed",
    }
}

/// `agent.handoff` of `a` to `workspace_id` on `host`: same provider and
/// model, the whole transcript. A failure is reported, not raised: the
/// workspace already moved.
async fn hand_off(
    ctx: &Ctx,
    caller: &Caller,
    a: &Agent,
    host: &str,
    workspace_id: &str,
) -> HandedOff {
    let params = json!({
        "id": a.id,
        "to": {"host": host, "workspace_id": workspace_id},
        "mode": "full",
    });
    match ctx.call(caller, None, "agent.handoff", params).await {
        Ok(v) => {
            let to = v["id"].as_str().map(|id| format!("{host}/{id}"));
            tracing::info!(agent = %a.id, to = ?to, "agent handed off with its workspace");
            HandedOff {
                id: a.id.clone(),
                to,
                error: None,
            }
        }
        Err(e) => {
            tracing::warn!(agent = %a.id, "handoff after move failed: {}", e.message);
            HandedOff {
                id: a.id.clone(),
                to: None,
                error: Some(e.message),
            }
        }
    }
}

async fn bundle_sub(moves: &Moves, p: BundleParams) -> ApiResult<Subscription> {
    check_move_id(&p.move_id)?;
    let out = lock(&moves.out)
        .get(&p.move_id)
        .cloned()
        .ok_or_else(|| ApiError::not_found("no such move in progress"))?;
    let (path, full) = out.bundle(p.full).await?;
    let mut f = tokio::fs::File::open(&path)
        .await
        .map_err(|e| ApiError::from_io(&e))?;
    let size = f.metadata().await.map_err(|e| ApiError::from_io(&e))?.len();
    if p.offset > size {
        return Err(ApiError::bad_request(
            "offset is past the end of the bundle",
        ));
    }
    f.seek(std::io::SeekFrom::Start(p.offset))
        .await
        .map_err(|e| ApiError::from_io(&e))?;
    // The `done` delta follows the last byte on the same connection, so it
    // arrives after them.
    let events = futures::stream::unfold(Some((f, out)), move |st| async move {
        let (mut f, out) = st?;
        let mut buf = vec![0u8; CHUNK];
        match f.read(&mut buf).await {
            Ok(0) => Some((
                SubEvent::Delta {
                    seq: 1,
                    delta: serde_json::to_value(BundleDone { done: true, size })
                        .unwrap_or_default(),
                },
                None,
            )),
            Ok(n) => {
                buf.truncate(n);
                Some((SubEvent::Bytes(Bytes::from(buf)), Some((f, out))))
            }
            Err(e) => Some((SubEvent::Closed(ApiError::from_io(&e)), None)),
        }
    })
    .boxed();
    Ok(Subscription {
        snapshot: Some(serde_json::to_value(BundleSnapshot { size, full }).map_err(internal)?),
        seq: 0,
        binary: true,
        watch: None,
        events,
    })
}

// ---------------------------------------------------------------- target

fn progress(run: Option<&RunGuard>, phase: &str, current: Option<u64>, total: Option<u64>) {
    if let Some(run) = run {
        run.update(|s| {
            s.phase = Some(phase.into());
            s.current = current;
            s.total = total;
            s.percent = match (current, total) {
                (Some(c), Some(t)) if t > 0 => Some(((c * 100) / t).min(100) as u32),
                _ => None,
            };
        });
    }
}

/// Download the bundle into `file`; returns whether it is a full one.
async fn pull(
    ctx: &Ctx,
    p: &ReceiveParams,
    full: bool,
    file: &Path,
    run: Option<&RunGuard>,
) -> ApiResult<bool> {
    let mut out = tokio::fs::File::create(file)
        .await
        .map_err(|e| ApiError::from_io(&e))?;
    let mut have: u64 = 0;
    let mut resumes = 0;
    loop {
        let params = json!({"move_id": p.move_id, "full": full, "offset": have});
        let sub = ctx
            .subscribe(
                &Caller::Internal,
                Some(&p.source_host),
                BUNDLE_TOPIC,
                params,
                None,
            )
            .await?;
        let snap = sub.snapshot.unwrap_or_default();
        let size = snap["size"].as_u64().unwrap_or(0);
        let is_full = snap["full"].as_bool().unwrap_or(full);
        let mut events = sub.events;
        let mut done = false;
        while let Some(ev) = events.next().await {
            match ev {
                SubEvent::Bytes(b) => {
                    out.write_all(&b).await.map_err(|e| ApiError::from_io(&e))?;
                    have += b.len() as u64;
                    progress(run, "Receiving bundle", Some(have), Some(size));
                }
                SubEvent::Delta { delta, .. } if delta["done"] == json!(true) => {
                    done = true;
                    break;
                }
                SubEvent::Delta { .. } => {}
                SubEvent::Resync => break,
                SubEvent::Closed(e) if e.code == paseo_protocol::code::UNAVAILABLE => break,
                SubEvent::Closed(e) => return Err(e),
            }
        }
        if done {
            out.flush().await.map_err(|e| ApiError::from_io(&e))?;
            if have != size {
                return Err(ApiError::internal(format!(
                    "bundle transfer ended at {have} of {size} bytes"
                )));
            }
            return Ok(is_full);
        }
        resumes += 1;
        if resumes > MAX_RESUMES {
            return Err(ApiError::unavailable(format!(
                "the bundle transfer from {} kept breaking off",
                p.source_host
            )));
        }
        tracing::debug!(move_id = %p.move_id, have, "bundle transfer broke off; resuming");
    }
}

/// Deletes the target's temporary refs and bundle dir on drop.
struct InGuard {
    repo: Option<PathBuf>,
    refs: Vec<String>,
    dir: PathBuf,
}

impl Drop for InGuard {
    fn drop(&mut self) {
        let (repo, refs, dir) = (
            self.repo.take(),
            std::mem::take(&mut self.refs),
            self.dir.clone(),
        );
        std::thread::spawn(move || {
            if let Some(repo) = repo {
                for r in refs {
                    let _ = delete_ref(&repo, &r);
                }
            }
            let _ = std::fs::remove_dir_all(dir);
        });
    }
}

/// The branch the moved work lands on: `wanted` when it is free or
/// fast-forwards to `sha` without being checked out anywhere, else a new
/// `wanted-N`. Creates or updates the branch ref.
async fn land_branch(repo: &Path, wanted: &str, sha: &str) -> ApiResult<String> {
    let held = git::worktrees(repo)
        .await?
        .iter()
        .any(|w| w.usable() && w.branch.as_deref() == Some(wanted));
    let head = format!("refs/heads/{wanted}");
    if let Some(old) = verify(repo, &head).await {
        if old == sha && !held {
            return Ok(wanted.into());
        }
        let ff = git::git(repo)
            .ok_codes(&[0, 1])
            .output(&["merge-base", "--is-ancestor", &old, sha])
            .await?
            .status
            .success();
        if ff && !held {
            git::git(repo)
                .run(&["update-ref", &head, sha, &old])
                .await?;
            return Ok(wanted.into());
        }
        let name = crate::unique_branch(repo, wanted).await?;
        git::git(repo)
            .run(&["update-ref", &format!("refs/heads/{name}"), sha, ""])
            .await?;
        return Ok(name);
    }
    git::git(repo).run(&["update-ref", &head, sha, ""]).await?;
    Ok(wanted.into())
}

async fn receive(
    ctx: &Ctx,
    cfg: &WorkspacesConfig,
    clones: &Arc<Clones>,
    p: ReceiveParams,
) -> ApiResult<Received> {
    if ctx.is_local_host(Some(&p.source_host)) {
        return Err(ApiError::bad_request(
            "the workspace is already on this host",
        ));
    }
    check_move_id(&p.move_id)?;
    check_branch(&ctx.config.home, &p.branch).await?;
    let run = match p.clone_id.as_deref() {
        Some(id) => Some(clones.start(id)?),
        None => None,
    };
    let res = receive_inner(ctx, cfg, &p, run.as_ref()).await;
    if let Some(run) = &run {
        run.update(|s| match &res {
            Ok(_) => s.state = "done".into(),
            Err(e) => {
                s.state = "failed".into();
                s.error = Some(git::redact(&e.message));
            }
        });
    }
    res
}

/// A move id as `new_id("mov")` makes it: it names a directory under
/// `<home>/moves` and refs, so nothing else gets through.
fn check_move_id(id: &str) -> ApiResult<()> {
    let ok = id.strip_prefix("mov_").is_some_and(|hex| {
        hex.len() == 16 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    });
    if ok {
        Ok(())
    } else {
        Err(ApiError::bad_request(format!("bad move id {id:?}")))
    }
}

/// A branch name git accepts (`git check-ref-format --branch`), taken
/// verbatim: no `@{-N}` shorthand, and nothing a refspec would split on.
async fn check_branch(home: &Path, branch: &str) -> ApiResult<()> {
    let bad = || ApiError::bad_request(format!("bad branch name {branch:?}"));
    if branch.is_empty() || branch.starts_with('-') || branch.contains(':') || branch.contains("@{")
    {
        return Err(bad());
    }
    let out = git::git(home)
        .ok_codes(&[0, 1, 128])
        .output(&["check-ref-format", "--branch", branch])
        .await?;
    if out.status.success() && String::from_utf8_lossy(&out.stdout).trim_end() == branch {
        Ok(())
    } else {
        Err(bad())
    }
}

async fn receive_inner(
    ctx: &Ctx,
    cfg: &WorkspacesConfig,
    p: &ReceiveParams,
    run: Option<&RunGuard>,
) -> ApiResult<Received> {
    progress(run, "Finding project", None, None);
    let found = store::projects_by_remote(ctx, &p.remote)
        .await?
        .into_iter()
        .find(|pr| pr.git && Path::new(&pr.path).is_dir());
    let (project, cloned) = match found {
        Some(pr) => (pr, false),
        None => {
            tracing::info!(remote = %p.remote, "workspace move: no project with this remote, cloning");
            let cp = CloneParams {
                url: p.remote_url.clone(),
                dir: p.dir.clone(),
                clone_id: None,
            };
            let opened = clone::clone_into(ctx, cfg, &cp, run, git::NETWORK_TIMEOUT).await?;
            (opened.project, true)
        }
    };
    let repo = PathBuf::from(&project.path);
    let tmp = ctx
        .config
        .home
        .join("moves")
        .join(format!("in-{}", p.move_id));
    let head_ref = format!("{MOVE_REF}/{}/head", p.move_id);
    let snap_ref = format!("{MOVE_REF}/{}/snapshot", p.move_id);
    let _guard = InGuard {
        repo: Some(repo.clone()),
        refs: vec![head_ref.clone(), snap_ref.clone()],
        dir: tmp.clone(),
    };
    tokio::fs::create_dir_all(&tmp)
        .await
        .map_err(|e| ApiError::from_io(&e))?;
    let file = tmp.join("move.bundle");
    let file_s = file.to_string_lossy().into_owned();

    let full = pull(ctx, p, false, &file, run).await?;
    let verified = git::git(&repo).run(&["bundle", "verify", &file_s]).await;
    if verified.is_err() && !full {
        // This clone lacks default-branch commits the thin bundle left out.
        tracing::info!(move_id = %p.move_id, "thin bundle needs commits this clone lacks; fetching the full one");
        pull(ctx, p, true, &file, run).await?;
        git::git(&repo).run(&["bundle", "verify", &file_s]).await?;
    } else {
        verified?;
    }

    progress(run, "Creating worktree", None, None);
    let mut fetch = vec![
        "fetch".to_string(),
        "-q".into(),
        "--no-tags".into(),
        file_s.clone(),
        format!("+refs/heads/{}:{head_ref}", p.branch),
    ];
    if p.snapshot {
        fetch.push(format!("+{MOVE_REF}/{}:{snap_ref}", p.move_id));
    }
    git::git(&repo).run(&fetch).await?;
    let sha = verify(&repo, &head_ref)
        .await
        .ok_or_else(|| ApiError::internal("the bundle has no branch head"))?;
    let branch = land_branch(&repo, &p.branch, &sha).await?;
    let caller = Caller::Internal;
    let w = crate::create_workspace(
        ctx,
        cfg,
        &caller,
        CreateParams {
            project_id: project.id.clone(),
            branch: Some(branch),
            base: None,
            title: Some(p.title.clone()),
            op: None,
        },
    )
    .await?;
    // Keep the source's comparison base when it means something here.
    if let Some(base) = &p.base
        && verify(&repo, base).await.is_some()
    {
        store::set_field(ctx, &w.id, store::WsField::Base(base.clone())).await?;
    }
    let mut carried = false;
    if p.snapshot {
        let dir = Path::new(&w.path);
        // Index and files to the snapshot (files the snapshot lacks go),
        // then the index back to HEAD: the work shows as uncommitted
        // changes, new files as untracked.
        git::git(dir)
            .run(&["read-tree", "-u", "--reset", &snap_ref])
            .await?;
        git::git(dir).run(&["reset", "-q"]).await?;
        carried = true;
    }
    let workspace = store::workspace(ctx, &w.id).await?;
    let project = store::project(ctx, &project.id).await?;
    Ok(Received {
        host: ctx.host_id.clone(),
        project,
        workspace,
        cloned,
        carried,
    })
}

// ---------------------------------------------------------------- registration

pub(crate) fn register(
    ctx: &Ctx,
    reg: &mut Registry,
    cfg: Arc<WorkspacesConfig>,
    clones: Arc<Clones>,
) {
    // Bundles and refs of moves a crash interrupted.
    let _ = std::fs::remove_dir_all(ctx.config.home.join("moves"));
    let moves = Arc::new(Moves::default());

    let m = moves.clone();
    reg.method(
        "workspace.move",
        MethodOpts::client(
            "Move a workspace's branch (and optionally its uncommitted changes) to another host as a git bundle; agents stay, or with agents=handoff are handed off to the moved workspace",
        ),
        move |req, p: MoveParams| {
            let m = m.clone();
            async move { move_workspace(&req.ctx, &m, &req.caller, p).await }
        },
    );
    reg.method(
        RECEIVE,
        MethodOpts::internal("Target half of workspace.move: pull the bundle and add the worktree"),
        move |req, p: ReceiveParams| {
            let (cfg, clones) = (cfg.clone(), clones.clone());
            async move { receive(&req.ctx, &cfg, &clones, p).await }
        },
    );
    reg.topic::<BundleParams, _, _>(
        BUNDLE_TOPIC,
        MethodOpts::internal("Source half of workspace.move: the bundle bytes, then {done}"),
        move |req| {
            let moves = moves.clone();
            async move {
                let p: BundleParams = serde_json::from_value(req.params)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                bundle_sub(&moves, p).await
            }
        },
    );
    reg.topic_events::<BundleSnapshot, BundleDone>(BUNDLE_TOPIC);
}

// ---------------------------------------------------------------- git snapshot
//
// The move's carried work as a git commit, written through a temporary index.
// Chunk 8 (docs/jj.md) replaces this with `trunk()..@` exported from jj.

/// Removes the temporary index file (and a stale `.lock`) when dropped.
struct TempIndex(PathBuf);

impl TempIndex {
    /// A fresh index path inside the worktree's git dir (same filesystem as
    /// the real index), seeded with a copy of the real index so `git add -A`
    /// reuses its stat data instead of hashing every file.
    async fn new(dir: &Path, seed: bool) -> ApiResult<Self> {
        let git_dir = git::git(dir)
            .run(&["rev-parse", "--absolute-git-dir"])
            .await?;
        let git_dir = PathBuf::from(git_dir.trim());
        let path = git_dir.join(format!("paseo-index-{}", new_id("tmp")));
        let t = TempIndex(path);
        if seed {
            // Keep the real index's mtime on the copy. Git (built without
            // USE_NSEC, as distributions ship it) compares stat data to the
            // second, and treats an entry whose mtime is not older than the
            // index file as racily clean and compares its content; a fresh
            // mtime on the copy would make it trust stat data and miss a
            // same-size edit made in the same second as the staged one.
            // The mtime comes from the same open file as the bytes: git
            // replaces the index by rename, and a stat of the path after
            // the copy could pair an older index with a newer timestamp.
            let real = git_dir.join("index");
            let copy = t.0.clone();
            tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                let mut src = match std::fs::File::open(&real) {
                    Ok(f) => f,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                    Err(e) => return Err(e),
                };
                let mtime = src.metadata()?.modified()?;
                let mut dst = std::fs::File::create(&copy)?;
                std::io::copy(&mut src, &mut dst)?;
                dst.set_modified(mtime)
            })
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
            .map_err(|e| ApiError::from_io(&e))?;
        }
        Ok(t)
    }

    fn git<'a>(&self, dir: &'a Path) -> git::Git<'a> {
        git::git(dir).env("GIT_INDEX_FILE", self.0.as_os_str())
    }
}

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let mut lock = self.0.clone().into_os_string();
        lock.push(".lock");
        let _ = std::fs::remove_file(lock);
    }
}

/// Write the working tree of `dir` (tracked and untracked files, honouring
/// `.gitignore`) to a tree object; returns its id. Never touches the user's
/// index. `git add -A` runs in the high lane.
pub async fn snapshot_tree(dir: &Path) -> ApiResult<String> {
    let idx = TempIndex::new(dir, true).await?;
    idx.git(dir)
        .lane(git::Lane::High)
        .run(&["add", "-A"])
        .await?;
    Ok(idx.git(dir).run(&["write-tree"]).await?.trim().to_string())
}

/// Write the working tree of `dir` to a commit whose parent is HEAD (no
/// parent on an unborn branch) and return the commit id. Tracked and
/// untracked files are included, ignored ones are not. Creates no ref and
/// never touches the user's index, stash or branch; the caller keeps the
/// commit alive with a ref of its own.
pub async fn snapshot_worktree(dir: &Path, message: &str) -> ApiResult<String> {
    let tree = snapshot_tree(dir).await?;
    let head = git::git(dir)
        .ok_codes(&[0, 1, 128])
        .run(&["rev-parse", "-q", "--verify", "HEAD^{commit}"])
        .await?;
    let head = head.trim();
    let mut args = vec!["commit-tree", tree.as_str()];
    if !head.is_empty() {
        args.extend(["-p", head]);
    }
    args.extend(["-m", message]);
    // A fixed identity: a checkpoint must not fail on an unconfigured user.
    let out = git::git(dir)
        .env("GIT_AUTHOR_NAME", "Paseo")
        .env("GIT_AUTHOR_EMAIL", "paseo@localhost")
        .env("GIT_COMMITTER_NAME", "Paseo")
        .env("GIT_COMMITTER_EMAIL", "paseo@localhost")
        .run(&args)
        .await?;
    Ok(out.trim().to_string())
}
