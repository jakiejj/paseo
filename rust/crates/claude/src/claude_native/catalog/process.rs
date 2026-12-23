use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio_util::sync::CancellationToken;

use super::manifest::{names_claude_code, parse_code_version};

use super::super::launch;
use paseo_provider::acp::{Launch, which_in};
use paseo_provider::procs;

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

/// `resolveClaudeBinary`: the launch's command found on `PATH` under the process environment.
/// `None` when Claude Code is not installed.
pub(crate) fn resolve_binary(launch: &Launch, env: &BTreeMap<String, String>) -> Option<PathBuf> {
    let path = env.get("PATH").map_or("", String::as_str);
    which_in(Path::new(&launch.command), OsStr::new(path))
}

/// The environment a `claude` process of this catalog runs in, and the one its settings are read
/// from: what any Claude Code child gets.
pub(crate) fn process_env(launch: &Launch) -> BTreeMap<String, String> {
    launch::child_env(launch::inherited_env(), &launch.env, false)
}

/// `discoverClaudeModels`: runs `claude` in a private directory and returns the result of its
/// `initialize`, or why it did not answer. Either way the process is left to exit on its own.
pub(crate) async fn discover(
    binary: &Path,
    launch_args: &[String],
    env: &BTreeMap<String, String>,
    closing: &CancellationToken,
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
        _ = closing.cancelled() => Err("Claude session closed".to_string()),
    };
    tokio::spawn(let_exit(session, cwd));
    answer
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
        .env_clear()
        .envs(launch::discovery_env(env))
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
}

/// `letDiscoveryExit`: ends the CLI's input, lets the process exit on its own, kills it after
/// [`DISCOVERY_EXIT_GRACE`], then removes its directory. The CLI may be refreshing a login, and
/// killing it then logs the user out.
///
/// Nobody waits for this, and closing the transport does not end it. The worker does both
/// (`waitForExitingClaudeModelDiscoveries`, `killExitingClaudeModelDiscoveries`) because RS kills
/// its process group after a probe. Here the daemon outlives the probe.
async fn let_exit(session: Session, cwd: PathBuf) {
    let Session {
        mut child,
        mut lines,
        stdin,
        stderr_drain,
    } = session;
    drop(stdin);
    let drain = tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    if tokio::time::timeout(DISCOVERY_EXIT_GRACE, child.wait())
        .await
        .is_err()
    {
        if let Some(pid) = child.id() {
            procs::stop_group(pid, KILL_GRACE).await;
        }
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
    drain.abort();
    stderr_drain.abort();
    let _ = std::fs::remove_dir_all(&cwd);
}

/// `removeAbandonedClaudeDiscoveryDirs`: directories left by processes that died before they
/// could clean up. Nothing waits for it, as in TypeScript: reading a temporary directory with
/// many entries takes seconds. It has its own thread because the runtime's shutdown waits for
/// blocking tasks. One runs at a time.
pub(crate) fn remove_abandoned_dirs() {
    static RUNNING: AtomicBool = AtomicBool::new(false);
    if RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    let started = std::thread::Builder::new()
        .name("claude-discovery-cleanup".into())
        .spawn(|| {
            scan_abandoned_dirs();
            RUNNING.store(false, Ordering::Release);
        });
    if started.is_err() {
        RUNNING.store(false, Ordering::Release);
    }
}

fn scan_abandoned_dirs() {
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
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::select! {
        output = tokio::time::timeout(VERSION_TIMEOUT, command.output()) => output
            .map_err(|_| "claude --version timed out".to_string())?
            .map_err(|error| error.to_string())?,
        _ = closing.cancelled() => return Err("Claude session closed".into()),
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// The reply comes at once from a CLI that is still busy after it answered, and closing the
    /// transport leaves that CLI running.
    #[tokio::test]
    async fn a_discovery_neither_waits_for_the_cli_to_exit_nor_kills_it() {
        let dir = tempfile::tempdir().unwrap();
        let finished = dir.path().join("finished");
        let script = format!(
            r#"read -r line
echo '{{"type":"control_response","response":{{"subtype":"success","request_id":"paseo_discovery_1","response":{{"models":[]}}}}}}'
while read -r line; do :; done
sleep 1
touch '{}'"#,
            finished.display()
        );
        let args = ["-c".to_string(), script, "claude".to_string()];
        let env = BTreeMap::from([("PATH".to_string(), std::env::var("PATH").unwrap())]);
        let closing = CancellationToken::new();
        let answer = discover(Path::new("/bin/sh"), &args, &env, &closing).await;
        assert_eq!(answer, Ok(json!({"models": []})));
        assert!(!finished.exists(), "waited for the CLI to exit");
        closing.cancel();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while !finished.exists() {
            assert!(tokio::time::Instant::now() < deadline, "the CLI was killed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn sh(script: &str) -> Launch {
        Launch {
            command: "/bin/sh".into(),
            args: vec!["-c".into(), script.into(), "claude".into()],
            env: BTreeMap::new(),
            adapter: Default::default(),
        }
    }

    /// Cargo sets CARGO_PKG_NAME for this test, and the given environment does not have it.
    #[tokio::test]
    async fn catalog_processes_get_only_the_given_environment() {
        assert!(std::env::var_os("CARGO_PKG_NAME").is_some());
        let env = BTreeMap::from([("PATH".to_string(), std::env::var("PATH").unwrap())]);
        let closing = CancellationToken::new();
        let version = sh(
            r#"echo "2.1.357 (Claude Code)${CARGO_PKG_NAME:+ inherited}"; [ -z "$CARGO_PKG_NAME" ]"#,
        );
        assert_eq!(
            read_version(&version, &env, &closing).await,
            Ok(Some("2.1.357".into()))
        );
        let discovery = sh(r#"read -r line
echo "{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"paseo_discovery_1\",\"response\":{\"inherited\":\"$CARGO_PKG_NAME\",\"entrypoint\":\"$CLAUDE_CODE_ENTRYPOINT\",\"sdk\":\"$CLAUDE_AGENT_SDK_VERSION\"}}}""#);
        assert_eq!(
            discover(Path::new("/bin/sh"), &discovery.args, &env, &closing).await,
            Ok(json!({"inherited": "", "entrypoint": "", "sdk": "0.3.354"}))
        );
    }

    /// Runs itself again with a value that is not UTF-8, which a host's environment can hold.
    #[test]
    fn an_environment_value_that_is_not_utf8_is_read() {
        use std::os::unix::ffi::OsStrExt;
        const NAME: &str = "TEST_NOT_UTF8";
        if std::env::var_os(NAME).is_some() {
            assert!(process_env(&sh("")).contains_key(NAME));
            return;
        }
        let test =
            "claude_native::catalog::process::tests::an_environment_value_that_is_not_utf8_is_read";
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([test, "--exact"])
            .env(NAME, OsStr::from_bytes(b"\xff"))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && text.contains("1 passed"),
            "{text}"
        );
    }
}
