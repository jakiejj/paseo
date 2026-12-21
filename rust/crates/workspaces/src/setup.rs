//! `worktree.setup`: the daemon runs each command in turn with `sh -c` in the
//! worktree and keeps per-command status and output in memory. A failed
//! command stops the run. The `workspace.setups` collection carries each
//! workspace's overall status; `workspace.setup` carries one workspace's full
//! status with output. Status dies with the daemon.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::StreamExt;
use paseo_core::Permission;
use paseo_core::ids::now_ms;
use paseo_core::{
    ApiError, ApiResult, Ctx, Empty, MethodOpts, Registry, SubEvent, Subscription, internal, lock,
    project_config,
};
use paseo_protocol::types::{Workspace, WorkspaceKind};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::{WsParams, store, ws_for};

/// Collection of [`SetupSummary`].
pub const SETUPS: &str = "workspace.setups";
/// One workspace's [`WorkspaceSetup`].
pub const TOPIC: &str = "workspace.setup";
/// Output kept per command (the tail).
const LOG_CAP: usize = 64 * 1024;
/// Deltas on [`TOPIC`] are at least this far apart while output streams.
const COALESCE: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SetupState {
    Pending,
    Running,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SetupCommand {
    pub command: String,
    pub status: SetupState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Stdout and stderr interleaved; the last 64 KiB.
    pub log: String,
    /// True when the start of `log` was dropped.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceSetup {
    pub workspace_id: String,
    /// `running`, `succeeded` or `failed`.
    pub status: SetupState,
    pub commands: Vec<SetupCommand>,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    /// Why the run failed outside a command's exit code (spawn error).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// An item of the [`SETUPS`] collection; `id` is the workspace id.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SetupSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    pub id: String,
    pub status: SetupState,
}

impl WorkspaceSetup {
    fn summary(&self) -> SetupSummary {
        SetupSummary {
            started_at: Some(self.started_at),
            id: self.workspace_id.clone(),
            status: self.status,
        }
    }
}

struct Entry {
    tx: Arc<watch::Sender<Option<WorkspaceSetup>>>,
    cancel: CancellationToken,
}

/// Setup status by workspace id. An entry exists once a setup ran or someone
/// subscribed; archiving the workspace drops it.
pub struct Setups {
    entries: Mutex<HashMap<String, Entry>>,
    /// The change-log seq at startup: older `workspace.setups` deltas describe
    /// runs this daemon does not know.
    boot_seq: u64,
}

impl Setups {
    fn sender(&self, ws_id: &str) -> Arc<watch::Sender<Option<WorkspaceSetup>>> {
        lock(&self.entries)
            .entry(ws_id.to_string())
            .or_insert_with(|| Entry {
                tx: Arc::new(watch::channel(None).0),
                cancel: CancellationToken::new(),
            })
            .tx
            .clone()
    }

    fn get(&self, ws_id: &str) -> Option<WorkspaceSetup> {
        lock(&self.entries)
            .get(ws_id)
            .and_then(|e| e.tx.borrow().clone())
    }

    fn list(&self) -> Vec<SetupSummary> {
        lock(&self.entries)
            .values()
            .filter_map(|e| e.tx.borrow().as_ref().map(WorkspaceSetup::summary))
            .collect()
    }
}

fn setups(ctx: &Ctx) -> ApiResult<Arc<Setups>> {
    ctx.services
        .get::<Setups>()
        .ok_or_else(|| ApiError::unavailable("workspace setup is not running"))
}

/// Start `commands` in `w`; `conflict` while a setup runs there.
pub(crate) fn start(ctx: &Ctx, w: &Workspace, commands: Vec<String>) -> ApiResult<WorkspaceSetup> {
    let all = setups(ctx)?;
    let mut state = WorkspaceSetup {
        workspace_id: w.id.clone(),
        status: SetupState::Running,
        commands: commands
            .into_iter()
            .map(|command| SetupCommand {
                command,
                status: SetupState::Pending,
                exit_code: None,
                duration_ms: None,
                log: String::new(),
                truncated: false,
            })
            .collect(),
        started_at: now_ms(),
        finished_at: None,
        error: None,
    };
    let (tx, cancel) = {
        let mut m = lock(&all.entries);
        let e = m.entry(w.id.clone()).or_insert_with(|| Entry {
            tx: Arc::new(watch::channel(None).0),
            cancel: CancellationToken::new(),
        });
        if e.tx
            .borrow()
            .as_ref()
            .is_some_and(|s| s.status == SetupState::Running)
        {
            return Err(ApiError::conflict("setup is already running"));
        }
        // A retry must sort after the previous run even on the same clock tick.
        if let Some(previous) = e.tx.borrow().as_ref() {
            state.started_at = state.started_at.max(previous.started_at.saturating_add(1));
        }
        e.cancel = CancellationToken::new();
        e.tx.send_replace(Some(state.clone()));
        (e.tx.clone(), e.cancel.clone())
    };
    tracing::info!(workspace_id = %w.id, path = %w.path, commands = state.commands.len(), "workspace setup started");
    let (ctx, dir, ws_id) = (ctx.clone(), w.path.clone(), w.id.clone());
    tokio::spawn(async move {
        publish(&ctx, &tx).await;
        tokio::select! {
            () = run(&tx, Path::new(&dir)) => {}
            () = cancel.cancelled() => {
                tracing::info!(workspace_id = %ws_id, "workspace setup cancelled");
                return;
            }
        }
        publish(&ctx, &tx).await;
        let status = tx.borrow().as_ref().map(|s| s.status);
        tracing::info!(workspace_id = %ws_id, ?status, "workspace setup finished");
    });
    Ok(state)
}

async fn publish(ctx: &Ctx, tx: &watch::Sender<Option<WorkspaceSetup>>) {
    let summary = tx.borrow().as_ref().map(WorkspaceSetup::summary);
    if let Some(s) = summary
        && let Err(e) = ctx.changes.upsert(SETUPS, &s).await
    {
        tracing::warn!("emit {SETUPS}: {e}");
    }
}

pub(super) fn running(ctx: &Ctx, id: &str) -> ApiResult<bool> {
    Ok(setups(ctx)?
        .get(id)
        .is_some_and(|s| s.status == SetupState::Running))
}

/// Stop a running setup and forget the workspace's status (`workspace.archive`).
pub(crate) async fn forget(ctx: &Ctx, ws_id: &str) {
    let Some(all) = ctx.services.get::<Setups>() else {
        return;
    };
    let Some(e) = lock(&all.entries).remove(ws_id) else {
        return;
    };
    e.cancel.cancel();
    if e.tx.borrow().is_some()
        && let Err(err) = ctx.changes.remove(SETUPS, ws_id).await
    {
        tracing::warn!("emit {SETUPS}: {err}");
    }
}

fn update(tx: &watch::Sender<Option<WorkspaceSetup>>, f: impl FnOnce(&mut WorkspaceSetup)) {
    tx.send_modify(|s| {
        if let Some(s) = s {
            f(s);
        }
    });
}

async fn run(tx: &watch::Sender<Option<WorkspaceSetup>>, dir: &Path) {
    let commands: Vec<String> = tx
        .borrow()
        .as_ref()
        .map(|s| s.commands.iter().map(|c| c.command.clone()).collect())
        .unwrap_or_default();
    let mut ok = true;
    for (i, cmd) in commands.iter().enumerate() {
        update(tx, |s| s.commands[i].status = SetupState::Running);
        let started = Instant::now();
        let res = run_one(tx, i, cmd, dir).await;
        let ms = started.elapsed().as_millis() as u64;
        ok = matches!(res, Ok(0));
        update(tx, |s| {
            let c = &mut s.commands[i];
            c.duration_ms = Some(ms);
            c.status = if ok {
                SetupState::Succeeded
            } else {
                SetupState::Failed
            };
            match res {
                Ok(code) => c.exit_code = Some(code),
                Err(e) => s.error = Some(e),
            }
        });
        if !ok {
            break;
        }
    }
    update(tx, |s| {
        s.status = if ok {
            SetupState::Succeeded
        } else {
            SetupState::Failed
        };
        s.finished_at = Some(now_ms());
    });
}

/// Kills the command's process group when dropped (cancelled run).
struct Group(Option<u32>);

impl Drop for Group {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pgid) = self.0 {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", "--", &format!("-{pgid}")])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

/// The exit code (`-1` when killed by a signal), or why it could not run.
async fn run_one(
    tx: &watch::Sender<Option<WorkspaceSetup>>,
    i: usize,
    cmd: &str,
    dir: &Path,
) -> Result<i32, String> {
    let mut c = tokio::process::Command::new("sh");
    c.args(["-c", cmd])
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    c.process_group(0);
    let mut child = c.spawn().map_err(|e| format!("cannot run `{cmd}`: {e}"))?;
    let mut group = Group(child.id());
    let out = child.stdout.take();
    let err = child.stderr.take();
    tokio::join!(pump(tx, i, out), pump(tx, i, err));
    let status = child.wait().await.map_err(|e| e.to_string())?;
    group.0 = None;
    Ok(status.code().unwrap_or(-1))
}

/// Append a stream to command `i`'s log, holding back a split UTF-8 sequence.
async fn pump(
    tx: &watch::Sender<Option<WorkspaceSetup>>,
    i: usize,
    r: Option<impl AsyncRead + Unpin>,
) {
    let Some(mut r) = r else { return };
    let mut buf = vec![0u8; 8192];
    let mut carry: Vec<u8> = vec![];
    loop {
        let n = match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        carry.extend_from_slice(&buf[..n]);
        let keep = match std::str::from_utf8(&carry) {
            Ok(_) => 0,
            Err(e) if e.error_len().is_none() => carry.len() - e.valid_up_to(),
            Err(_) => 0,
        };
        let text = String::from_utf8_lossy(&carry[..carry.len() - keep]).into_owned();
        carry.drain(..carry.len() - keep);
        append(tx, i, &text);
    }
    if !carry.is_empty() {
        append(tx, i, &String::from_utf8_lossy(&carry));
    }
}

fn append(tx: &watch::Sender<Option<WorkspaceSetup>>, i: usize, text: &str) {
    update(tx, |s| {
        let c = &mut s.commands[i];
        c.log.push_str(text);
        if c.log.len() > LOG_CAP {
            let mut cut = c.log.len() - LOG_CAP;
            while !c.log.is_char_boundary(cut) {
                cut += 1;
            }
            c.log.drain(..cut);
            c.truncated = true;
        }
    });
}

/// `worktree.setup` for a new worktree; nothing when there are no commands.
/// Untrusted projects skip it (and raise `project_untrusted`).
pub(crate) async fn run_for_new(ctx: &Ctx, project_path: &str, w: &Workspace) {
    let cfg = match project_config::load_trusted_checkout_for(
        ctx,
        Path::new(project_path),
        Path::new(&w.path),
        &w.id,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("project config for {project_path}: {e}");
            return;
        }
    };
    if cfg.worktree.setup.is_empty() {
        return;
    }
    if let Err(e) = start(ctx, w, cfg.worktree.setup) {
        tracing::warn!("workspace setup for {}: {}", w.id, e.message);
    }
}

/// `workspace.setup.run`: setup again in a jj workspace.
async fn rerun(ctx: &Ctx, w: &Workspace) -> ApiResult<WorkspaceSetup> {
    if w.kind != WorkspaceKind::Added {
        return Err(ApiError::bad_request("setup runs only in added workspaces"));
    }
    if w.archived {
        return Err(ApiError::bad_request("workspace is archived"));
    }
    let project = store::project(ctx, &w.project_id).await?;
    let t =
        project_config::load_trusted_checkout(ctx, Path::new(&project.path), Path::new(&w.path))
            .await
            .map_err(|e| ApiError::bad_request(format!("project config: {e}")))?;
    if t.skipped.iter().any(|s| s == "worktree.setup") {
        return Err(ApiError::forbidden(
            "the project's worktree.setup is not trusted; review it and run project.trust",
        ));
    }
    start(ctx, w, t.config.worktree.setup)
}

pub(crate) fn register(ctx: &Ctx, reg: &mut Registry) {
    let all = Arc::new(Setups {
        entries: Mutex::default(),
        boot_seq: ctx.changes.current_seq(),
    });
    ctx.services.put::<Setups>(all.clone());

    reg.method(
        "workspace.setup.status",
        MethodOpts::agent("Status and output of a workspace's worktree.setup run")
            .permission(Permission::WorkspaceRead),
        |req, p: WsParams| async move {
            ws_for(&req.ctx, &req.caller, &p.workspace_id).await?;
            setups(&req.ctx)?
                .get(&p.workspace_id)
                .ok_or_else(|| ApiError::not_found("no setup has run in this workspace"))
        },
    );
    reg.method(
        "workspace.setup.run",
        MethodOpts::client("Run the project's worktree.setup again in a jj workspace")
            .permission(Permission::WorkspaceWrite),
        |req, p: WsParams| async move {
            let w = ws_for(&req.ctx, &req.caller, &p.workspace_id).await?;
            rerun(&req.ctx, &w).await
        },
    );
    let a = all.clone();
    reg.topic::<Empty, _, _>(
        SETUPS,
        MethodOpts::client("Setup status per workspace: snapshot then upsert/remove deltas")
            .permission(Permission::WorkspaceRead),
        move |req| {
            let all = a.clone();
            async move {
                let from = req.from.filter(|f| *f > all.boot_seq);
                let list = all.list();
                let snap = Box::pin(async move { serde_json::to_value(list).map_err(internal) });
                req.ctx
                    .changes
                    .subscribe(SETUPS, Some(""), from, snap)
                    .await
            }
        },
    );
    reg.topic_events::<Vec<SetupSummary>, paseo_core::protocol::CollectionChange<SetupSummary>>(
        SETUPS,
    );
    reg.topic::<WsParams, _, _>(
        TOPIC,
        MethodOpts::client(
            "A workspace's setup with output: snapshot (null before any run), delta = full status",
        )
        .permission(Permission::WorkspaceRead),
        move |req| {
            let all = all.clone();
            async move {
                let p: WsParams = serde_json::from_value(req.params)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                ws_for(&req.ctx, &req.caller, &p.workspace_id).await?;
                let mut rx = all.sender(&p.workspace_id).subscribe();
                let snapshot = serde_json::to_value(&*rx.borrow_and_update()).map_err(internal)?;
                let events = futures::stream::unfold((rx, 0u64), |(mut rx, seq)| async move {
                    rx.changed().await.ok()?;
                    tokio::time::sleep(COALESCE).await;
                    let delta = serde_json::to_value(&*rx.borrow_and_update()).ok()?;
                    let seq = seq + 1;
                    Some((SubEvent::Delta { seq, delta }, (rx, seq)))
                })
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
    reg.topic_events::<Option<WorkspaceSetup>, Option<WorkspaceSetup>>(TOPIC);
}
