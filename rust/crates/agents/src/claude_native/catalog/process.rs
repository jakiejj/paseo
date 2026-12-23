use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use super::manifest::{names_claude_code, parse_code_version};

use super::super::super::acp::{Launch, which_in};
use crate::procs;

/// `CLAUDE_DISCOVERY_WAIT_MS`: long enough for Bedrock and Vertex initialize handshakes.
const DISCOVERY_WAIT: Duration = Duration::from_secs(10);
/// `DISCOVERY_EXIT_GRACE_MS`: long enough for the CLI to finish an OAuth token refresh.
const DISCOVERY_EXIT_GRACE: Duration = Duration::from_secs(60);
/// `DISCOVERY_CWD_PREFIX`.
const DISCOVERY_CWD_PREFIX: &str = "paseo-claude-model-discovery-";
/// `ABANDONED_DISCOVERY_CWD_AGE_MS`: past the wait and the exit grace together.
const ABANDONED_DISCOVERY_CWD_AGE: Duration = Duration::from_secs(10 * 60);
/// `execCommand`'s timeout for `claude --version`.
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a killed discovery gets after SIGTERM before SIGKILL (`terminateWithTreeKill`).
const KILL_GRACE: Duration = Duration::from_millis(200);

/// The arguments of a discovery run, as the SDK builds them for `query.initializationResult()`
/// with no tools, no MCP servers, user settings only and no hooks (`discoverClaudeModels`).
const DISCOVERY_ARGS: [&str; 9] = [
    "--output-format",
    "stream-json",
    "--verbose",
    "--input-format",
    "stream-json",
    "--tools=",
    "--setting-sources=user",
    "--strict-mcp-config",
    "--no-session-persistence",
];

/// A discovery process that may still be exiting after its caller stopped waiting.
pub(crate) struct Exiting {
    kill: Arc<Notify>,
    done: watch::Receiver<bool>,
}

/// `exitingDiscoveries`: one per catalog, as the TypeScript map is one per worker process.
pub(crate) type Registry = Mutex<Vec<Arc<Exiting>>>;

fn locked(registry: &Registry) -> std::sync::MutexGuard<'_, Vec<Arc<Exiting>>> {
    registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `resolveClaudeBinary`: the launch's command found on `PATH` under the process environment.
/// `None` when Claude Code is not installed.
pub(crate) fn resolve_binary(launch: &Launch, env: &BTreeMap<String, String>) -> Option<PathBuf> {
    let path = env.get("PATH").map_or("", String::as_str);
    which_in(Path::new(&launch.command), OsStr::new(path))
}

/// The environment a `claude` process of this catalog runs in: the daemon's variables without
/// `PASEO_*` (as `Conn::spawn_process` passes them), overlaid with the provider's environment.
pub(crate) fn process_env(launch: &Launch) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = std::env::vars()
        .filter(|(key, _)| !key.starts_with("PASEO_"))
        .collect();
    env.extend(launch.env.iter().map(|(k, v)| (k.clone(), v.clone())));
    env
}

/// `discoverClaudeModels`: runs `claude` in a private directory and returns the result of its
/// `initialize`, or why it did not answer. A run that answered keeps its process until it exits
/// on its own (the CLI may be refreshing a login), and kills it after [`DISCOVERY_EXIT_GRACE`].
pub(crate) async fn discover(
    binary: &Path,
    launch_args: &[String],
    env: &BTreeMap<String, String>,
    closing: &CancellationToken,
    registry: Arc<Registry>,
) -> Result<Value, String> {
    let cwd = tempfile::Builder::new()
        .prefix(DISCOVERY_CWD_PREFIX)
        .tempdir()
        .map_err(|error| error.to_string())?
        .keep();
    let mut session = match spawn(binary, launch_args, env, &cwd) {
        Ok(session) => session,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&cwd);
            return Err(error);
        }
    };
    let answer = tokio::select! {
        answer = tokio::time::timeout(DISCOVERY_WAIT, session.initialize()) => match answer {
            Ok(answer) => answer,
            Err(_) => Err("Claude model discovery timed out".to_string()),
        },
        _ = closing.cancelled() => Err("Claude worker closed".to_string()),
    };
    match answer {
        Ok(response) => {
            // Ending input is what lets the CLI exit once its own work is done.
            session.stdin = None;
            let kill = Arc::new(Notify::new());
            let (done_tx, done_rx) = watch::channel(false);
            let entry = Arc::new(Exiting {
                kill: kill.clone(),
                done: done_rx,
            });
            locked(&registry).push(entry.clone());
            tokio::spawn(let_exit(session, cwd, kill, done_tx, entry, registry));
            Ok(response)
        }
        Err(error) => {
            session.retire().await;
            let _ = std::fs::remove_dir_all(&cwd);
            Err(error)
        }
    }
}

/// A discovery process and its I/O.
struct Session {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
    stdin: Option<ChildStdin>,
    stderr_drain: tokio::task::JoinHandle<()>,
}

/// Starts the launch's command with its own arguments first: a launch may be a wrapper such as
/// `node <script>`, and the discovery arguments follow them.
fn spawn(
    binary: &Path,
    launch_args: &[String],
    env: &BTreeMap<String, String>,
    cwd: &Path,
) -> Result<Session, String> {
    let mut command = Command::new(binary);
    command
        .args(launch_args)
        .args(DISCOVERY_ARGS)
        .arg("--settings={\"disableAllHooks\":true}")
        .env("CLAUDE_CODE_ENTRYPOINT", "sdk-ts")
        .envs(env)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .spawn()
        .map_err(|error| format!("failed to start {}: {error}", binary.display()))?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let mut stderr = child.stderr.take().ok_or("no stderr")?;
    // Drained, so a full stderr pipe cannot stop the CLI.
    let stderr_drain = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
    });
    Ok(Session {
        child,
        lines: BufReader::new(stdout).lines(),
        stdin,
        stderr_drain,
    })
}

impl Session {
    /// The `initialize` control request. Its response's `response` is the initialization result.
    async fn initialize(&mut self) -> Result<Value, String> {
        const REQUEST_ID: &str = "paseo_discovery_1";
        let request = json!({
            "type": "control_request",
            "request_id": REQUEST_ID,
            "request": {"subtype": "initialize"},
        });
        let stdin = self.stdin.as_mut().ok_or("Claude exited")?;
        let mut line = request.to_string();
        line.push('\n');
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|error| error.to_string())?;
        stdin.flush().await.map_err(|error| error.to_string())?;
        while let Some(line) = self
            .lines
            .next_line()
            .await
            .map_err(|error| error.to_string())?
        {
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if message["type"] != "control_response"
                || message["response"]["request_id"] != REQUEST_ID
            {
                continue;
            }
            let response = &message["response"];
            return if response["subtype"] == "success" {
                Ok(response["response"].clone())
            } else {
                Err(response["error"]
                    .as_str()
                    .unwrap_or("Claude refused the request")
                    .to_string())
            };
        }
        Err("Claude exited".into())
    }

    /// Stops the process and its group, and reaps it.
    async fn retire(mut self) {
        self.stdin = None;
        if let Some(pid) = self.child.id() {
            procs::stop_group(pid, KILL_GRACE).await;
        }
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
        self.stderr_drain.abort();
    }
}

/// `letDiscoveryExit`: lets the process exit on its own, kills it after the grace period or when
/// asked, then removes its directory and leaves the registry.
async fn let_exit(
    session: Session,
    cwd: PathBuf,
    kill: Arc<Notify>,
    done: watch::Sender<bool>,
    entry: Arc<Exiting>,
    registry: Arc<Registry>,
) {
    let Session {
        mut child,
        mut lines,
        stderr_drain,
        ..
    } = session;
    let pid = child.id();
    let drain = tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    let mut exited = tokio::spawn(async move { child.wait().await });
    let finished = tokio::select! {
        _ = &mut exited => true,
        _ = tokio::time::sleep(DISCOVERY_EXIT_GRACE) => false,
        _ = kill.notified() => false,
    };
    if !finished {
        if let Some(pid) = pid {
            procs::stop_group(pid, KILL_GRACE).await;
        }
        let _ = exited.await;
    }
    drain.abort();
    stderr_drain.abort();
    let _ = std::fs::remove_dir_all(&cwd);
    locked(&registry).retain(|other| !Arc::ptr_eq(other, &entry));
    let _ = done.send(true);
}

/// `waitForExitingClaudeModelDiscoveries`: waits up to `timeout` for discoveries to exit.
pub(crate) async fn wait_exiting(registry: &Registry, timeout: Duration) {
    let waits: Vec<watch::Receiver<bool>> = locked(registry)
        .iter()
        .map(|entry| entry.done.clone())
        .collect();
    let all = async {
        for mut done in waits {
            let _ = done.wait_for(|finished| *finished).await;
        }
    };
    let _ = tokio::time::timeout(timeout, all).await;
}

/// `killExitingClaudeModelDiscoveries`: kills what is still exiting, on daemon shutdown.
pub(crate) async fn kill_exiting(registry: &Registry) {
    let entries: Vec<Arc<Exiting>> = locked(registry).clone();
    for entry in entries {
        entry.kill.notify_one();
        let mut done = entry.done.clone();
        let _ = done.wait_for(|finished| *finished).await;
    }
}

/// `removeAbandonedClaudeDiscoveryDirs`: directories left by processes that died before they
/// could clean up.
pub(crate) fn remove_abandoned_dirs() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(DISCOVERY_CWD_PREFIX)
        {
            continue;
        }
        let abandoned = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > ABANDONED_DISCOVERY_CWD_AGE);
        if abandoned {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// `readClaudeCodeVersion` and `parseReportedClaudeVersion`: `claude --version` must print a
/// `x.y.z (Claude Code)` line. `Err` is a missing binary or a failed run; `Ok(None)` is output
/// that does not name Claude Code, which the TypeScript side ignores too.
pub(crate) async fn read_version(
    launch: &Launch,
    env: &BTreeMap<String, String>,
    closing: &CancellationToken,
) -> Result<Option<String>, String> {
    let binary = resolve_binary(launch, env)
        .ok_or("Claude binary not found while resolving Claude Code version")?;
    let mut command = Command::new(&binary);
    command
        .args(&launch.args)
        .arg("--version")
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::select! {
        output = tokio::time::timeout(VERSION_TIMEOUT, command.output()) => output
            .map_err(|_| "claude --version timed out".to_string())?
            .map_err(|error| error.to_string())?,
        _ = closing.cancelled() => return Err("Claude worker closed".into()),
    };
    if !output.status.success() {
        return Err(format!("claude --version exited with {}", output.status));
    }
    let raw = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(version_label(&raw))
}

/// `parseReportedClaudeVersion`: only output that names Claude Code is trusted, so a wrapper's
/// own version cannot gate models.
fn version_label(raw: &str) -> Option<String> {
    if !names_claude_code(raw) {
        return None;
    }
    parse_code_version(raw).map(|[major, minor, patch]| {
        format!(
            "{}.{}.{}",
            super::js::number_string(major),
            super::js::number_string(minor),
            super::js::number_string(patch)
        )
    })
}
