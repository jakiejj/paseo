//! Lifecycle hooks (V11): `[hooks]` in the project config, gated by project
//! trust like `worktree.setup`. The runner follows agent events through the
//! agent interface ([`crate::agent_api::follow`]) and the rest on the event
//! bus, so the crates that emit the events know nothing about hooks:
//!
//! | Event                 | Hook                             | `PASEO_STATUS`        |
//! | --------------------- | -------------------------------- | --------------------- |
//! | `agent.finished`      | `agent_finished`                 | `idle`                |
//! | `agent.turn_finished` | `turn_finished`                  | the stop reason       |
//! | `agent.error`         | `turn_finished`, `agent_finished` | `error`              |
//! | `workspace.archived`  | `workspace_archived`             | `archived`            |
//! | `agent.started`       | `agent_started`                  | `started`             |
//! | `agent.permission`    | `permission_requested`           | `pending`             |
//! | `jj.working_copy_changed` | `working_copy_changed`   | `changed`             |
//!
//! Each command runs through the shell in the workspace directory (the
//! project directory once an archived worktree is gone), with `PASEO_HOOK`,
//! `PASEO_AGENT`, `PASEO_WORKSPACE` and `PASEO_STATUS` set, plus
//! `PASEO_PERMISSION` (the request's title) for `permission_requested` and
//! `PASEO_CHANGE` (the new working copy's change id) for `working_copy_changed`. A hook gets
//! [`HOOK_TIMEOUT`], after which its whole process group is killed. Its
//! output goes to the daemon log. Hooks run after the event, on their own
//! task: a slow or failing hook never holds up or fails the event. An agent
//! event's hooks run once, also when the daemon restarts or is replaced
//! between the event and its hooks; a restart in the middle of a hook runs
//! it again.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use paseo_protocol::types::{Project, Workspace};
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;

use crate::Ctx;
use crate::agent_api::{self, Listener};
use crate::events::Event;
use crate::project_config::{self, LifecycleHooks};

/// How long one hook command may run.
pub const HOOK_TIMEOUT: Duration = Duration::from_secs(60);
/// Output kept per stream for the log.
const LOG_MAX: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hook {
    AgentFinished,
    TurnFinished,
    WorkspaceArchived,
    AgentStarted,
    PermissionRequested,
    WorkingCopyChanged,
}

impl Hook {
    /// The key under `[hooks]`, also passed as `PASEO_HOOK`.
    pub fn name(self) -> &'static str {
        match self {
            Hook::AgentFinished => "agent_finished",
            Hook::TurnFinished => "turn_finished",
            Hook::WorkspaceArchived => "workspace_archived",
            Hook::AgentStarted => "agent_started",
            Hook::PermissionRequested => "permission_requested",
            Hook::WorkingCopyChanged => "working_copy_changed",
        }
    }

    fn commands(self, h: &LifecycleHooks) -> &[String] {
        match self {
            Hook::AgentFinished => &h.agent_finished,
            Hook::TurnFinished => &h.turn_finished,
            Hook::WorkspaceArchived => &h.workspace_archived,
            Hook::AgentStarted => &h.agent_started,
            Hook::PermissionRequested => &h.permission_requested,
            Hook::WorkingCopyChanged => &h.working_copy_changed,
        }
    }
}

/// One hook to run for one event.
#[derive(Debug, Clone, PartialEq)]
struct Firing {
    hook: Hook,
    workspace_id: String,
    agent_id: Option<String>,
    status: String,
    /// Event-specific variables (`PASEO_PERMISSION`, `PASEO_CHANGE`).
    extra: Vec<(&'static str, String)>,
}

/// The hooks an event fires. Events without a workspace fire none.
fn firings(ev: &Event) -> Vec<Firing> {
    let s = |k: &str| ev.data.get(k).and_then(Value::as_str).unwrap_or_default();
    let ws = s("workspace_id");
    if ws.is_empty() {
        return vec![];
    }
    let agent = Some(s("agent_id").to_string()).filter(|a| !a.is_empty());
    let one = |hook, status: &str| Firing {
        hook,
        workspace_id: ws.to_string(),
        agent_id: agent.clone(),
        status: status.to_string(),
        extra: vec![],
    };
    match ev.kind.as_str() {
        "agent.finished" => vec![one(Hook::AgentFinished, "idle")],
        "agent.turn_finished" => {
            let reason = s("reason");
            vec![one(
                Hook::TurnFinished,
                if reason.is_empty() {
                    "end_turn"
                } else {
                    reason
                },
            )]
        }
        "agent.error" => vec![
            one(Hook::TurnFinished, "error"),
            one(Hook::AgentFinished, "error"),
        ],
        "workspace.archived" => vec![Firing {
            agent_id: None,
            ..one(Hook::WorkspaceArchived, "archived")
        }],
        "agent.started" => vec![one(Hook::AgentStarted, "started")],
        "agent.permission" => vec![Firing {
            extra: vec![("PASEO_PERMISSION", s("title").to_string())],
            ..one(Hook::PermissionRequested, "pending")
        }],
        "jj.working_copy_changed" => vec![Firing {
            agent_id: None,
            extra: vec![("PASEO_CHANGE", s("change_id").to_string())],
            ..one(Hook::WorkingCopyChanged, "changed")
        }],
        _ => vec![],
    }
}

/// The agent events that fire hooks.
const AGENT_KINDS: &[&str] = &[
    "agent.finished",
    "agent.turn_finished",
    "agent.error",
    "agent.started",
    "agent.permission",
];

/// Start the hook runner. Call once, after the registry is installed.
pub fn start(ctx: &Ctx) {
    let c = ctx.clone();
    agent_api::follow(ctx, Listener::durable("hooks", AGENT_KINDS), move |ev| {
        let ev = Event {
            kind: ev.kind,
            data: ev.data,
        };
        let fires = firings(&ev)
            .into_iter()
            .map(|f| fire(c.clone(), f))
            .collect::<Vec<_>>();
        async move {
            futures::future::join_all(fires).await;
        }
    });
    let mut rx = ctx.events.subscribe();
    let ctx = ctx.clone();
    tokio::spawn(async move {
        loop {
            let ev = tokio::select! {
                _ = ctx.cancel.cancelled() => return,
                r = rx.recv() => match r {
                    Ok(ev) => ev,
                    Err(RecvError::Lagged(n)) => {
                        tracing::warn!("hooks: missed {n} events");
                        continue;
                    }
                    Err(RecvError::Closed) => return,
                },
            };
            // Agent events come from `follow` above, wherever the runtime runs.
            if ev.kind.starts_with("agent.") {
                continue;
            }
            for f in firings(&ev) {
                tokio::spawn(fire(ctx.clone(), f));
            }
        }
    });
}

async fn fire(ctx: Ctx, f: Firing) {
    let ws = match ctx.workspace(&f.workspace_id).await {
        Ok(ws) => ws,
        Err(e) => {
            tracing::debug!(workspace_id = %f.workspace_id, "hooks: no workspace: {}", e.message);
            return;
        }
    };
    let project = project_dir(&ctx, &ws).await;
    let checkout = PathBuf::from(&ws.path);
    let trusted = match project_config::load_trusted_checkout(&ctx, &project, &checkout).await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(project = %project.display(), "hooks: project config: {e}");
            return;
        }
    };
    let cmds = f.hook.commands(&trusted.config.hooks);
    if cmds.is_empty() {
        if trusted.skipped.iter().any(|s| s == "hooks") {
            tracing::info!(
                project = %project.display(),
                hook = f.hook.name(),
                "hooks: skipped, the project config is not trusted (project.trust)"
            );
        }
        return;
    }
    let dir = Path::new(&ws.path);
    let cwd = if dir.is_dir() { dir } else { project.as_path() };
    let mut env = vec![
        ("PASEO_HOOK", f.hook.name()),
        ("PASEO_AGENT", f.agent_id.as_deref().unwrap_or_default()),
        ("PASEO_WORKSPACE", f.workspace_id.as_str()),
        ("PASEO_STATUS", f.status.as_str()),
    ];
    env.extend(f.extra.iter().map(|(k, v)| (*k, v.as_str())));
    for cmd in cmds {
        log_run(
            f.hook,
            &f.workspace_id,
            run(cmd, cwd, &env, HOOK_TIMEOUT).await,
        );
    }
}

/// The workspace's project directory (where `.paseo/config.toml` and host
/// overrides are keyed). Without `project.list` (crate tests), the workspace
/// directory stands in.
async fn project_dir(ctx: &Ctx, ws: &Workspace) -> PathBuf {
    match ctx
        .call_internal::<Vec<Project>>("project.list", json!({}))
        .await
    {
        Ok(ps) => ps
            .into_iter()
            .find(|p| p.id == ws.project_id)
            .map_or_else(|| PathBuf::from(&ws.path), |p| PathBuf::from(p.path)),
        Err(_) => PathBuf::from(&ws.path),
    }
}

fn log_run(hook: Hook, workspace_id: &str, r: std::io::Result<HookRun>) {
    let hook = hook.name();
    match r {
        Err(e) => tracing::warn!(hook, workspace_id, "hook failed to start: {e}"),
        Ok(r) => {
            let (out, err) = (r.stdout.trim_end(), r.stderr.trim_end());
            if r.timed_out {
                tracing::warn!(
                    hook,
                    workspace_id,
                    stdout = out,
                    stderr = err,
                    "hook killed after {}s",
                    HOOK_TIMEOUT.as_secs()
                );
            } else if r.code == Some(0) {
                tracing::info!(hook, workspace_id, stdout = out, stderr = err, "hook ran");
            } else {
                tracing::warn!(hook, workspace_id, code = ?r.code, stdout = out, stderr = err,
                    "hook failed");
            }
        }
    }
}

/// How one hook command ended.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HookRun {
    /// Exit code; `None` when killed by a signal or timed out.
    pub code: Option<i32>,
    pub timed_out: bool,
    /// Up to 4 KiB of each stream.
    pub stdout: String,
    pub stderr: String,
}

/// Run `cmd` through the shell in `cwd` with `env` added, in its own process
/// group, for at most `timeout` (then the group is killed).
pub async fn run(
    cmd: &str,
    cwd: &Path,
    env: &[(&str, &str)],
    timeout: Duration,
) -> std::io::Result<HookRun> {
    #[cfg(unix)]
    let mut c = {
        let mut c = tokio::process::Command::new("sh");
        c.arg("-c").arg(cmd).process_group(0);
        c
    };
    #[cfg(not(unix))]
    let mut c = {
        let mut c = tokio::process::Command::new("cmd");
        c.arg("/C").arg(cmd);
        c
    };
    c.current_dir(cwd)
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = c.spawn()?;
    let pid = child.id();
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(out) => {
            let out = out?;
            Ok(HookRun {
                code: out.status.code(),
                timed_out: false,
                stdout: clip(&out.stdout),
                stderr: clip(&out.stderr),
            })
        }
        Err(_) => {
            // Dropping the child killed the shell; take its children too.
            #[cfg(unix)]
            if let Some(pgid) = pid
                .and_then(|p| i32::try_from(p).ok())
                .and_then(rustix::process::Pid::from_raw)
            {
                let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
            }
            #[cfg(not(unix))]
            let _ = pid;
            Ok(HookRun {
                timed_out: true,
                ..Default::default()
            })
        }
    }
}

fn clip(b: &[u8]) -> String {
    let s = String::from_utf8_lossy(&b[..b.len().min(LOG_MAX)]);
    s.into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db::Db;
    use crate::services::WorkspaceService;
    use async_trait::async_trait;
    use std::sync::Arc;

    struct OneWorkspace(Workspace);

    #[async_trait]
    impl WorkspaceService for OneWorkspace {
        async fn get(&self, id: &str) -> crate::ApiResult<Workspace> {
            if id == self.0.id {
                return Ok(self.0.clone());
            }
            Err(crate::ApiError::not_found(id.to_string()))
        }
        async fn ensure_for_dir(&self, _dir: &str) -> crate::ApiResult<Workspace> {
            Ok(self.0.clone())
        }
    }

    async fn wait_for(path: &Path) -> anyhow::Result<String> {
        for _ in 0..200 {
            if let Ok(s) = std::fs::read_to_string(path)
                && s.ends_with('\n')
            {
                return Ok(s);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        anyhow::bail!("{} never written", path.display())
    }

    #[tokio::test]
    async fn hooks_run_with_env_once_trusted() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = std::fs::canonicalize(dir.path())?;
        std::fs::create_dir_all(path.join(".paseo"))?;
        std::fs::write(
            path.join(project_config::PROJECT_CONFIG),
            "[hooks]\n\
             agent_finished = 'echo \"$PASEO_HOOK $PASEO_AGENT $PASEO_WORKSPACE $PASEO_STATUS $(pwd)\" >> finished.log'\n\
             turn_finished = ['exit 3', 'echo \"$PASEO_STATUS\" >> turns.log']\n\
             workspace_archived = 'echo \"[$PASEO_AGENT] $PASEO_STATUS\" >> archived.log'\n\
             agent_started = 'echo \"$PASEO_HOOK $PASEO_AGENT $PASEO_STATUS\" >> started.log'\n\
             permission_requested = 'echo \"$PASEO_HOOK $PASEO_AGENT $PASEO_STATUS $PASEO_PERMISSION\" >> perm.log'\n\
             working_copy_changed = 'echo \"$PASEO_HOOK [$PASEO_AGENT] $PASEO_STATUS $PASEO_CHANGE\" >> wc.log'\n",
        )?;
        let ctx = Ctx::with_db(Config::default(), Db::open_in_memory()?)?;
        let mut reg = ctx.new_registry();
        agent_api::register_events(&mut reg);
        ctx.install_registry(reg);
        let rec = |kind: &'static str, data: Value| {
            let ctx = ctx.clone();
            async move { agent_api::record(&ctx, "agt_1", kind, data).await }
        };
        let ws: Workspace = serde_json::from_value(json!({
            "id": "wks_1", "project_id": "prj_1", "kind": "main",
            "path": path, "title": "t", "archived": false,
            "created_by_daemon": false, "created_at": 0,
        }))?;
        ctx.services
            .put::<dyn WorkspaceService>(Arc::new(OneWorkspace(ws)));
        start(&ctx);

        // Untrusted: nothing runs.
        rec(
            "agent.finished",
            json!({"agent_id": "agt_1", "workspace_id": "wks_1"}),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!path.join("finished.log").exists());

        project_config::set_trust(&ctx, &path, false).await?;
        rec(
            "agent.finished",
            json!({"agent_id": "agt_1", "workspace_id": "wks_1", "title": "x"}),
        )
        .await;
        assert_eq!(
            wait_for(&path.join("finished.log")).await?,
            format!("agent_finished agt_1 wks_1 idle {}\n", path.display())
        );

        // A failing command does not stop the next one.
        rec(
            "agent.turn_finished",
            json!({"agent_id": "agt_1", "workspace_id": "wks_1", "reason": "cancelled"}),
        )
        .await;
        assert_eq!(wait_for(&path.join("turns.log")).await?, "cancelled\n");

        ctx.events
            .emit("workspace.archived", json!({"workspace_id": "wks_1"}));
        assert_eq!(wait_for(&path.join("archived.log")).await?, "[] archived\n");

        rec(
            "agent.started",
            json!({"agent_id": "agt_2", "workspace_id": "wks_1", "provider": "claude"}),
        )
        .await;
        assert_eq!(
            wait_for(&path.join("started.log")).await?,
            "agent_started agt_2 started\n"
        );
        rec("agent.permission", json!({"agent_id": "agt_2", "workspace_id": "wks_1", "title": "A: Run ls", "request_id": "r1"})).await;
        assert_eq!(
            wait_for(&path.join("perm.log")).await?,
            "permission_requested agt_2 pending A: Run ls\n"
        );
        ctx.events.emit(
            "jj.working_copy_changed",
            json!({"workspace_id": "wks_1", "change_id": "kpqxywonksrlqnvw"}),
        );
        assert_eq!(
            wait_for(&path.join("wc.log")).await?,
            "working_copy_changed [] changed kpqxywonksrlqnvw\n"
        );
        ctx.cancel.cancel();
        Ok(())
    }

    #[test]
    fn events_map_to_hooks() {
        let ev = |kind: &str, data| Event {
            kind: kind.into(),
            data,
        };
        let e = firings(&ev(
            "agent.error",
            json!({"agent_id": "a", "workspace_id": "w", "message": "boom"}),
        ));
        assert_eq!(
            e.iter()
                .map(|f| (f.hook, f.status.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (Hook::TurnFinished, "error"),
                (Hook::AgentFinished, "error")
            ]
        );
        // No workspace (older emitters, tests): nothing to run.
        assert!(firings(&ev("agent.finished", json!({"agent_id": "a"}))).is_empty());
        assert!(firings(&ev("terminal.exited", json!({"workspace_id": "w"}))).is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_kills_the_process_group() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let started = std::time::Instant::now();
        // The background child would outlive a kill of the shell alone.
        let r = run(
            "sleep 30 & echo $! > child.pid; wait",
            dir.path(),
            &[],
            Duration::from_millis(300),
        )
        .await?;
        assert!(r.timed_out);
        assert!(started.elapsed() < Duration::from_secs(10));
        let pid: i32 = std::fs::read_to_string(dir.path().join("child.pid"))?
            .trim()
            .parse()?;
        let pid = rustix::process::Pid::from_raw(pid).ok_or_else(|| anyhow::anyhow!("pid"))?;
        let mut gone = false;
        for _ in 0..100 {
            // Killed and reaped (by init), or a zombie until then.
            let alive = rustix::process::test_kill_process(pid).is_ok()
                && !std::fs::read_to_string(format!("/proc/{}/stat", pid.as_raw_nonzero()))
                    .is_ok_and(|s| s.contains(") Z "));
            if !alive {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(gone, "background child survived the timeout");

        let r = run(
            "echo hi; echo oops >&2; exit 4",
            dir.path(),
            &[("X", "1")],
            HOOK_TIMEOUT,
        )
        .await?;
        assert_eq!(
            r,
            HookRun {
                code: Some(4),
                timed_out: false,
                stdout: "hi\n".into(),
                stderr: "oops\n".into(),
            }
        );
        Ok(())
    }
}
