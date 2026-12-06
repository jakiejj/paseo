//! `workspace.move` (V2-SPEC V8, docs/jj.md): move a workspace's stack
//! (`trunk()..@`, the working copy included) to another host in the cluster.
//! No shared remote needs it: the commits travel as a `git bundle` of the
//! repo's backing git store. jj writes each change id into its git commit
//! (`change-id` header), so the target sees the same changes with the same
//! change ids and commit ids.
//!
//! 1. The source snapshots the workspace (under its working-copy lock),
//!    points `refs/paseo/move/<move id>` at its `@` commit and bundles that
//!    ref without what `trunk()` already has (a thin bundle).
//! 2. It calls `workspace.move.receive` on the target, which pulls the bundle
//!    back over the cluster route through the binary topic
//!    `workspace.move.bundle` (64 KiB frames; a broken-off transfer resumes
//!    at the byte it reached). A target that lacks trunk's commits gets a
//!    full bundle instead.
//! 3. The target finds the project by its normalized remote (cloning it when
//!    it has none), fetches the bundle into a temporary bookmark, adds a jj
//!    workspace on the moved `@` and makes it the working copy (`jj edit`).
//!    Progress goes to the `clone` topic under `clone_id`.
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
use paseo_jj::Jj;
use paseo_protocol::types::{Agent, AgentStatus, Project, Workspace};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::clone::{self, Clones, RunGuard};
use crate::{CloneParams, CreateParams, WorkspacesConfig, git, remote, root, store};

const BUNDLE_TOPIC: &str = "workspace.move.bundle";
const RECEIVE: &str = "workspace.move.receive";
const MOVE_REF: &str = "refs/paseo/move";
/// The target's temporary bookmark: `paseo-move-<move id>`.
const MOVE_BOOKMARK: &str = "paseo-move-";
const CHUNK: usize = 64 * 1024;
/// Resubscribes after a broken-off transfer before giving up.
const MAX_RESUMES: usize = 5;

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct MoveParams {
    /// Workspace id on this host, or `<host>/<id>` (then routed to that host).
    pub workspace: String,
    /// Host id or name to move it to.
    pub to_host: String,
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
    /// The working copy (`@`) had changes, and they came along.
    pub carried: bool,
    pub source_archived: bool,
    /// With `agents: "handoff"`: each agent of the source workspace.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<HandedOff>,
}

/// A remote the moved workspace pushes to: its name on the source and its URL.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PushRemote {
    pub name: String,
    /// Raw URL, as the source has it (may carry credentials).
    pub url: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ReceiveParams {
    pub source_host: String,
    pub move_id: String,
    /// Raw remote URL, for cloning.
    pub remote_url: String,
    /// Normalized remote, for finding the project.
    pub remote: String,
    /// The source project's `root_commit`, for finding the project when no
    /// checkout has its remote (a fork, or a checkout under another remote).
    #[serde(default)]
    pub root_commit: Option<String>,
    /// The remote the bookmark pushes to on the source. The moved workspace
    /// pushes to the same remote here: the checkout's remote with that URL,
    /// else one added under this name.
    #[serde(default)]
    pub push_remote: Option<PushRemote>,
    /// The source's `@` commit; the bundle's `refs/paseo/move/<move id>`.
    pub commit: String,
    /// The source workspace's bookmark name (`Workspace.bookmark`).
    #[serde(default)]
    pub bookmark: Option<String>,
    /// Where that bookmark points on the source, when it exists there as a
    /// local jj bookmark on `::@`; the target sets it too.
    #[serde(default)]
    pub bookmark_commit: Option<String>,
    pub title: String,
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
}

/// The `workspace.move.bundle` snapshot. The bundle follows as bytes on the
/// subscription's binary channel, then one [`BundleDone`] delta.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct BundleSnapshot {
    /// Bundle size in bytes.
    pub size: u64,
    /// Whether it holds the whole history of `@`.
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
    /// The whole history of `@` instead of only what `trunk()` lacks.
    #[serde(default)]
    pub full: bool,
    /// Byte to start at (resuming a broken-off transfer).
    #[serde(default)]
    pub offset: u64,
}

// ---------------------------------------------------------------- source

/// One move in flight on the source host.
struct Outgoing {
    /// The repo's backing git dir (`jj git root`).
    git_dir: PathBuf,
    /// `refs/paseo/move/<move id>`, at the source's `@` commit.
    at_ref: String,
    /// `trunk()`'s commit, left out of a thin bundle (`^base`).
    base: Option<String>,
    dir: PathBuf,
    /// `full` -> (file, whether it really is full).
    built: tokio::sync::Mutex<HashMap<bool, (PathBuf, bool)>>,
}

impl Outgoing {
    /// The bundle file, written on first use. A thin bundle git refuses (`@`
    /// is on trunk, so it would be empty) is a full one.
    async fn bundle(&self, full: bool) -> ApiResult<(PathBuf, bool)> {
        let mut built = self.built.lock().await;
        if let Some(b) = built.get(&full) {
            return Ok(b.clone());
        }
        let refs = vec![self.at_ref.clone()];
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
        in_git_dir(&self.git_dir)
            .network()
            .run(&args)
            .await
            .map(drop)
    }
}

/// git against a jj repo's backing store, colocated or not.
fn in_git_dir(git_dir: &Path) -> git::Git<'_> {
    git::git(git_dir).env("GIT_DIR", git_dir.as_os_str())
}

/// The backing git dir of the jj repo at `root` (`jj git root`).
async fn git_root(jj: &Jj, root: &Path) -> ApiResult<PathBuf> {
    let out = jj.read(root).run(&["git", "root"]).await?;
    let dir = PathBuf::from(out.trim());
    if dir.as_os_str().is_empty() {
        return Err(ApiError::failed_precondition(
            "the project's jj repo has no git backend; only git-backed repos can move",
        ));
    }
    Ok(dir)
}

#[derive(Default)]
struct Moves {
    out: Mutex<HashMap<String, Arc<Outgoing>>>,
}

/// Removes a move's entry, its bundle files and its ref on drop (success,
/// failure or a cancelled call).
struct OutGuard {
    moves: Arc<Moves>,
    id: String,
    out: Arc<Outgoing>,
}

impl Drop for OutGuard {
    fn drop(&mut self) {
        lock(&self.moves.out).remove(&self.id);
        let (git_dir, r, dir) = (
            self.out.git_dir.clone(),
            self.out.at_ref.clone(),
            self.out.dir.clone(),
        );
        std::thread::spawn(move || {
            let _ = delete_ref(&git_dir, &r);
            let _ = std::fs::remove_dir_all(dir);
        });
    }
}

/// Blocking `git update-ref -d` for drop guards (which run on any thread).
fn delete_ref(git_dir: &Path, r: &str) -> std::io::Result<std::process::Output> {
    std::process::Command::new("git")
        .args(["update-ref", "-d", r])
        .current_dir(git_dir)
        .env("GIT_DIR", git_dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .output()
}

/// The one commit `revset` names in `ws`, if any.
async fn one(ws: &paseo_jj::Workspace, revset: &str) -> ApiResult<Option<paseo_jj::Change>> {
    Ok(ws.log(revset, 1, false).await?.into_iter().next())
}

/// jj's root commit: no git commit to bundle against.
fn is_root(commit_id: &str) -> bool {
    commit_id.bytes().all(|b| b == b'0')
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
    let Some(info) = w.jj.clone().filter(|_| project.jj.is_some()) else {
        return Err(ApiError::bad_request("only jj workspaces can move"));
    };
    let repo = PathBuf::from(&project.path);
    let jj = crate::vcs::host_jj().await?;
    let remote_url = remote::url(&jj, &repo).await.ok_or_else(|| {
        ApiError::bad_request(
            "the project has no git remote; the target host finds or clones the project by it",
        )
    })?;
    let remote_key = remote::normalize(&remote_url)
        .ok_or_else(|| ApiError::bad_request("the project's remote URL is empty"))?;
    let push_remote = push_remote(&jj, &repo, w.bookmark.as_deref()).await;
    let handoff = p.agents.unwrap_or_default() == MoveAgents::Handoff;
    let agents = if handoff {
        agents_to_hand_off(ctx, caller, &id).await?
    } else {
        vec![]
    };

    // Everything on disk goes into `@` first, so `@` is the whole move.
    let ws = paseo_jj::Workspace::new(jj.clone(), &w.path, info.name);
    crate::vcs::status::snapshot(&ws).await?;
    let at = one(&ws, "@")
        .await?
        .ok_or_else(|| ApiError::internal("jj log -r @ returned nothing"))?;
    let base = one(&ws, "trunk()")
        .await?
        .map(|c| c.commit_id)
        .filter(|c| !is_root(c));
    let bookmark_commit = match w.bookmark.as_deref() {
        Some(b) => one(&ws, &format!("bookmarks(exact:{b:?}) & ::@"))
            .await
            .ok()
            .flatten()
            .map(|c| c.commit_id),
        None => None,
    };
    let git_dir = git_root(&jj, &repo).await?;

    let move_id = new_id("mov");
    let at_ref = format!("{MOVE_REF}/{move_id}");
    in_git_dir(&git_dir)
        .run(&["update-ref", &at_ref, &at.commit_id])
        .await?;
    let tmp = ctx.config.home.join("moves").join(format!("out-{move_id}"));
    let out = Arc::new(Outgoing {
        git_dir,
        at_ref,
        base,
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

    tracing::info!(workspace_id = %id, move_id = %move_id, to_host = %p.to_host, change = %at.change_id, "workspace move started");
    let params = ReceiveParams {
        source_host: ctx.host_id.clone(),
        move_id: move_id.clone(),
        remote_url,
        remote: remote_key,
        root_commit: root::cached(&project.path),
        push_remote,
        commit: at.commit_id.clone(),
        bookmark: w.bookmark.clone(),
        bookmark_commit,
        title: w.title.clone(),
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
        carried: !at.empty,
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

/// Drops the target's temporary bookmark (when the move failed before
/// [`drop_bookmark`] ran) and the bundle dir.
struct InGuard {
    /// (jj, repo root) while the temporary bookmark may exist.
    repo: Option<(Jj, PathBuf)>,
    bookmark: String,
    dir: PathBuf,
}

impl Drop for InGuard {
    fn drop(&mut self) {
        let (repo, bookmark, dir) = (
            self.repo.take(),
            std::mem::take(&mut self.bookmark),
            self.dir.clone(),
        );
        std::thread::spawn(move || {
            if let Some((jj, root)) = repo {
                for args in [
                    &["bookmark", "delete", bookmark.as_str()][..],
                    &["git", "export"][..],
                ] {
                    let _ = std::process::Command::new(jj.bin())
                        .args(["--ignore-working-copy", "-R"])
                        .arg(&root)
                        .args(args)
                        .stdin(std::process::Stdio::null())
                        .output();
                }
            }
            let _ = std::fs::remove_dir_all(dir);
        });
    }
}

/// Delete the temporary bookmark through jj, git ref included (`jj git
/// export` for a repo that isn't colocated). Never `git update-ref -d` it:
/// jj's next import would see the ref vanish and abandon the commit it
/// named, the moved `@`, giving the workspace a new empty one.
async fn drop_bookmark(jj: &Jj, repo: &Path, bookmark: &str) -> ApiResult<()> {
    jj.write(repo)
        .run(&["bookmark", "delete", bookmark])
        .await?;
    jj.write(repo).run(&["git", "export"]).await.map(drop)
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
    check_commit(&p.commit)?;
    if let Some(c) = &p.bookmark_commit {
        check_commit(c)?;
    }
    if let Some(b) = &p.bookmark {
        crate::check_bookmark(b)?;
    }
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
/// `<home>/moves`, a ref and a bookmark, so nothing else gets through.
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

/// A full git commit id (SHA-1 or SHA-256), lower-case hex: it goes into a
/// revset.
fn check_commit(c: &str) -> ApiResult<()> {
    let ok =
        matches!(c.len(), 40 | 64) && c.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if ok {
        Ok(())
    } else {
        Err(ApiError::bad_request(format!("bad commit id {c:?}")))
    }
}

/// The remote a bookmark pushes to on the source: the remote it tracks there,
/// else the one `remote_url` came from (`origin`, else the first).
async fn push_remote(jj: &Jj, repo: &Path, bookmark: Option<&str>) -> Option<PushRemote> {
    let remotes = crate::repo::remote_list(jj, repo).await;
    let tracked = match bookmark {
        Some(b) => jj
            .read(repo)
            .run(&[
                "bookmark",
                "list",
                "--tracked",
                "-T",
                r#"if(remote, remote ++ "\n", "")"#,
                &format!("exact:{b:?}"),
            ])
            .await
            .ok()
            .and_then(|o| {
                o.lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .map(str::to_string)
            }),
        None => None,
    };
    let name = tracked.or_else(|| {
        remotes
            .iter()
            .find(|(n, _)| n == "origin")
            .or_else(|| remotes.first())
            .map(|(n, _)| n.clone())
    })?;
    let url = remotes.iter().find(|(n, _)| *n == name)?.1.clone();
    Some(PushRemote { name, url })
}

/// Make the moved workspace's bookmark push to `push` on this checkout: use
/// the remote with the same URL when there is one, else add `push.name`
/// (suffixed on a clash), then track the bookmark on it. Best effort: a
/// failure leaves the bookmark on jj's default remote, and the log says so.
async fn attach_push_remote(jj: &Jj, repo: &Path, push: &PushRemote, bookmark: &str) {
    let want = remote::normalize(&push.url);
    let remotes = crate::repo::remote_list(jj, repo).await;
    let name = match remotes
        .iter()
        .find(|(_, u)| want.is_some() && remote::normalize(u) == want)
    {
        Some((n, _)) => n.clone(),
        None => {
            let free = (1..)
                .map(|i| {
                    if i == 1 {
                        push.name.clone()
                    } else {
                        format!("{}-{i}", push.name)
                    }
                })
                .find(|n| !remotes.iter().any(|(r, _)| r == n))
                .unwrap_or_else(|| push.name.clone());
            if let Err(e) = jj
                .write(repo)
                .run(&["git", "remote", "add", &free, &push.url])
                .await
            {
                tracing::warn!(bookmark = %bookmark, "move: remote not added: {}", e.message);
                return;
            }
            // Tracking needs the remote's bookmarks, which only a fetch brings.
            if let Err(e) = jj
                .write(repo)
                .network()
                .run(&["git", "fetch", "--remote", &free])
                .await
            {
                tracing::warn!(remote = %free, "move: remote not fetched: {}", e.message);
            }
            free
        }
    };
    let track = format!("{bookmark}@{name}");
    if let Err(e) = jj.write(repo).run(&["bookmark", "track", &track]).await {
        tracing::warn!(bookmark = %bookmark, remote = %name, "move: bookmark not tracking its remote: {}", e.message);
    }
}

async fn receive_inner(
    ctx: &Ctx,
    cfg: &WorkspacesConfig,
    p: &ReceiveParams,
    run: Option<&RunGuard>,
) -> ApiResult<Received> {
    progress(run, "Finding project", None, None);
    // The same remote first, then the same root commit (a fork, or a checkout
    // whose remote changed); clone only when neither finds a checkout.
    let usable = |pr: &Project| pr.jj.is_some() && Path::new(&pr.path).is_dir();
    let by_remote = store::projects_by_remote(ctx, &p.remote)
        .await?
        .into_iter()
        .find(usable);
    let found = match (by_remote, &p.root_commit) {
        (Some(pr), _) => Some(pr),
        (None, Some(root)) => store::projects(ctx)
            .await?
            .into_iter()
            .find(|pr| usable(pr) && pr.root_commit.as_deref() == Some(root.as_str())),
        (None, None) => None,
    };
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
    let jj = crate::vcs::host_jj().await?;
    let git_dir = git_root(&jj, &repo).await?;
    let tmp = ctx
        .config
        .home
        .join("moves")
        .join(format!("in-{}", p.move_id));
    let temp_bookmark = format!("{MOVE_BOOKMARK}{}", p.move_id);
    let mut guard = InGuard {
        repo: Some((jj.clone(), repo.clone())),
        bookmark: temp_bookmark.clone(),
        dir: tmp.clone(),
    };
    tokio::fs::create_dir_all(&tmp)
        .await
        .map_err(|e| ApiError::from_io(&e))?;
    let file = tmp.join("move.bundle");
    let file_s = file.to_string_lossy().into_owned();

    let full = pull(ctx, p, false, &file, run).await?;
    let verified = in_git_dir(&git_dir)
        .run(&["bundle", "verify", &file_s])
        .await;
    if verified.is_err() && !full {
        // This repo lacks trunk commits the thin bundle left out.
        tracing::info!(move_id = %p.move_id, "thin bundle needs commits this repo lacks; fetching the full one");
        pull(ctx, p, true, &file, run).await?;
        in_git_dir(&git_dir)
            .run(&["bundle", "verify", &file_s])
            .await?;
    } else {
        verified?;
    }

    progress(run, "Creating workspace", None, None);
    // Into a branch, so `jj git import` sees the commits (it imports
    // branches and tags, not other refs).
    in_git_dir(&git_dir)
        .run(&[
            "fetch",
            "-q",
            "--no-tags",
            &file_s,
            &format!("+{MOVE_REF}/{}:refs/heads/{temp_bookmark}", p.move_id),
        ])
        .await?;
    jj.write(&repo).run(&["git", "import"]).await?;

    // Without a bookmark on the source, create names one from the title.
    let bookmark = match p.bookmark.as_deref() {
        Some(wanted) => Some(crate::unique_bookmark(ctx, &jj, &project, wanted).await?),
        None => None,
    };
    let caller = Caller::Internal;
    let w = crate::create_workspace(
        ctx,
        cfg,
        &caller,
        CreateParams {
            project_id: project.id.clone(),
            on: Some(p.commit.clone()),
            bookmark: bookmark.clone(),
            title: Some(p.title.clone()),
            ..CreateParams::default()
        },
    )
    .await?;
    let info =
        w.jj.clone()
            .ok_or_else(|| ApiError::internal("the new workspace is not a jj workspace"))?;
    let ws = paseo_jj::Workspace::new(jj.clone(), &w.path, info.name);
    // The new workspace's `@` is an empty change on the moved one; make the
    // moved one the working copy (jj drops the empty change). Not when this
    // repo already has it as another workspace's `@` (it moved here
    // before): two workspaces on one `@` would edit each other's files.
    let shared = one(&ws, &format!("{} & working_copies()", p.commit))
        .await?
        .is_some();
    if !shared {
        crate::vcs::status::write(&ws, &["edit", p.commit.as_str()]).await?;
    }
    if let (Some(push), Some(name)) = (&p.push_remote, &bookmark) {
        attach_push_remote(&jj, &repo, push, name).await;
    }
    if let (Some(at), Some(name)) = (&p.bookmark_commit, &bookmark)
        && p.bookmark.as_ref() == Some(name)
        && let Err(e) =
            crate::vcs::status::write(&ws, &["bookmark", "set", name.as_str(), "-r", at.as_str()])
                .await
    {
        tracing::warn!(bookmark = %name, "moved bookmark not set: {}", e.message);
    }
    // The workspace's `@` keeps the moved changes visible from here on.
    guard.repo = None;
    if let Err(e) = drop_bookmark(&jj, &repo, &temp_bookmark).await {
        tracing::warn!(bookmark = %temp_bookmark, "temporary move bookmark not deleted: {}", e.message);
    }
    let workspace = store::workspace(ctx, &w.id).await?;
    let project = store::project(ctx, &project.id).await?;
    Ok(Received {
        host: ctx.host_id.clone(),
        project,
        workspace,
        cloned,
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
            "Move a workspace's stack (trunk()..@, its working copy included, same change ids) to another host as a git bundle; agents stay, or with agents=handoff are handed off to the moved workspace",
        ),
        move |req, p: MoveParams| {
            let m = m.clone();
            async move { move_workspace(&req.ctx, &m, &req.caller, p).await }
        },
    );
    reg.method(
        RECEIVE,
        MethodOpts::internal(
            "Target half of workspace.move: pull the bundle and add a jj workspace on the moved @",
        ),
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
