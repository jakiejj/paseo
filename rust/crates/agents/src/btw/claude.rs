//! Claude's `/btw`: the CLI's own `side_question` control request.
//!
//! Claude Code answers a side question with one tool-less model call built from the session's
//! cached request (system prompt, tools, messages), so the prompt cache is reused; earlier side
//! questions go along as `history`. Nothing is written to the transcript. claude-agent-acp never
//! sends `side_question`, so the side chat runs its own CLI process on a fork of the agent's
//! session (`--resume <id> --fork-session`) with the flags, model and MCP servers the adapter
//! gives the main one: anything different changes the request prefix and misses the cache.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use paseo_plugin::{OnText, SideConversation, SideConversations, SideOpen};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// The binary package the Claude Agent SDK ships next to the adapter.
fn sdk_binary_dirs() -> Vec<String> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        o => o,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        a => a,
    };
    let base = format!("@anthropic-ai/claude-agent-sdk-{os}-{arch}");
    vec![base.clone(), format!("{base}-musl")]
}

/// The `claude` binary the agent's adapter runs: `CLAUDE_CODE_EXECUTABLE`, else the SDK's
/// platform package in a `node_modules` above the adapter's script, else `claude` on PATH.
pub fn binary(launch: &paseo_plugin::ProviderLaunch) -> PathBuf {
    if let Some(p) = launch
        .env
        .get("CLAUDE_CODE_EXECUTABLE")
        .cloned()
        .or_else(|| std::env::var("CLAUDE_CODE_EXECUTABLE").ok())
    {
        return p.into();
    }
    let exe = if cfg!(windows) {
        "claude.exe"
    } else {
        "claude"
    };
    let starts = std::iter::once(&launch.command).chain(launch.args.iter());
    for start in starts {
        let Ok(path) = std::fs::canonicalize(start) else {
            continue;
        };
        for dir in path.ancestors() {
            for pkg in sdk_binary_dirs() {
                for nm in [dir.join("node_modules"), dir.to_path_buf()] {
                    let bin = nm.join(&pkg).join(exe);
                    if bin.is_file() {
                        return bin;
                    }
                }
            }
        }
    }
    PathBuf::from("claude")
}

/// ACP `mcpServers` as `--mcp-config` JSON, as claude-agent-acp converts them.
pub fn mcp_config(servers: &[Value]) -> Value {
    let pairs = |v: &Value| -> Map<String, Value> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| Some((p["name"].as_str()?.to_string(), p["value"].clone())))
            .collect()
    };
    let mut out = Map::new();
    for s in servers {
        let Some(name) = s["name"].as_str() else {
            continue;
        };
        let cfg = if let Some(url) = s["url"].as_str() {
            let kind = s["type"].as_str().unwrap_or("http");
            json!({"type": kind, "url": url, "headers": pairs(&s["headers"])})
        } else if let Some(cmd) = s["command"].as_str() {
            json!({"type": "stdio", "command": cmd, "args": s["args"], "env": pairs(&s["env"])})
        } else {
            continue;
        };
        out.insert(name.to_string(), cfg);
    }
    json!({ "mcpServers": out })
}

/// The adapter's own permission modes; anything else starts in `default`.
const MODES: &[&str] = &[
    "default",
    "acceptEdits",
    "plan",
    "bypassPermissions",
    "dontAsk",
    "auto",
];

/// The CLI arguments of the side process: the adapter's (claude-agent-acp's `query()` call)
/// with the session forked.
pub fn args(o: &SideOpen) -> Vec<String> {
    let mode = o
        .mode
        .as_deref()
        .filter(|m| MODES.contains(m))
        .unwrap_or("default");
    let mut a: Vec<String> = [
        "--output-format",
        "stream-json",
        "--verbose",
        "--input-format",
        "stream-json",
        "--permission-prompt-tool",
        "stdio",
        "--tools",
        "default",
        "--setting-sources",
        "user,project,local",
        "--permission-mode",
        mode,
        "--allow-dangerously-skip-permissions",
        "--include-partial-messages",
        "--resume",
        &o.session_id,
        "--fork-session",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if let Some(m) = o.model.as_deref().filter(|m| *m != "default") {
        a.extend(["--model".into(), m.into()]);
    }
    if !o.mcp_servers.is_empty() {
        a.extend([
            "--mcp-config".into(),
            mcp_config(&o.mcp_servers).to_string(),
        ]);
    }
    a
}

/// The side process's environment: the adapter's, as the SDK sets it for the CLI.
fn env(launch: &paseo_plugin::ProviderLaunch) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = std::env::vars()
        .filter(|(k, _)| !k.starts_with("PASEO_") && !launch.unset_env.contains(k))
        .collect();
    env.extend(launch.env.clone());
    env.insert("CLAUDE_CODE_ENTRYPOINT".into(), "sdk-ts".into());
    env
}

pub struct Claude;

#[async_trait]
impl SideConversations for Claude {
    async fn open(&self, o: SideOpen) -> anyhow::Result<Arc<dyn SideConversation>> {
        let bin = binary(&o.launch);
        let mut child = tokio::process::Command::new(&bin)
            .args(args(&o))
            .env_clear()
            .envs(env(&o.launch))
            .current_dir(&o.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("starting {}", bin.display()))?;
        let stdin = child.stdin.take().context("no stdin")?;
        let stdout = child.stdout.take().context("no stdout")?;
        let side = Side {
            io: Mutex::new(Some(Io {
                child,
                stdin,
                lines: BufReader::new(stdout).lines(),
                history: Vec::new(),
            })),
            next: AtomicU64::new(1),
            closed: CancellationToken::new(),
        };
        side.request(json!({"subtype": "initialize"}))
            .await
            .context("initializing claude")?;
        Ok(Arc::new(side))
    }
}

struct Io {
    child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    /// Earlier side questions and answers, which the CLI's `side_question` takes as `history`.
    history: Vec<Value>,
}

struct Side {
    io: Mutex<Option<Io>>,
    next: AtomicU64,
    /// Cancelled by close, so it does not wait for an answer in flight.
    closed: CancellationToken,
}

impl Side {
    async fn request(&self, request: Value) -> anyhow::Result<Value> {
        let mut guard = self.io.lock().await;
        let io = guard.as_mut().ok_or_else(|| anyhow!("side chat closed"))?;
        tokio::select! {
            r = exchange(io, &self.next, request) => r,
            _ = self.closed.cancelled() => bail!("side chat closed"),
        }
    }
}

async fn write(stdin: &mut ChildStdin, v: &Value) -> anyhow::Result<()> {
    let mut line = v.to_string();
    line.push('\n');
    stdin.write_all(line.as_bytes()).await?;
    stdin.flush().await?;
    Ok(())
}

/// Send a control request and read until its response. Tool permission requests are denied
/// (a side question has no tools), others refused.
async fn exchange(io: &mut Io, next: &AtomicU64, request: Value) -> anyhow::Result<Value> {
    let id = format!("btw{}", next.fetch_add(1, Ordering::Relaxed));
    write(
        &mut io.stdin,
        &json!({"type": "control_request", "request_id": id, "request": request}),
    )
    .await?;
    loop {
        let Some(line) = io.lines.next_line().await? else {
            bail!("claude exited");
        };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match msg["type"].as_str() {
            Some("control_response") if msg["response"]["request_id"] == id.as_str() => {
                let r = &msg["response"];
                if r["subtype"] == "error" {
                    bail!(
                        "{}",
                        r["error"].as_str().unwrap_or("claude refused the request")
                    );
                }
                return Ok(r["response"].clone());
            }
            Some("control_request") => {
                let rid = msg["request_id"].clone();
                let reply = if msg["request"]["subtype"] == "can_use_tool" {
                    json!({"subtype": "success", "request_id": rid,
                        "response": {"behavior": "deny", "message": "Side questions cannot use tools"}})
                } else {
                    json!({"subtype": "error", "request_id": rid,
                        "error": "not supported in a side chat"})
                };
                write(
                    &mut io.stdin,
                    &json!({"type": "control_response", "response": reply}),
                )
                .await?;
            }
            _ => {}
        }
    }
}

#[async_trait]
impl SideConversation for Side {
    async fn send(&self, text: &str, on_text: OnText) -> anyhow::Result<String> {
        let mut guard = self.io.lock().await;
        let io = guard.as_mut().ok_or_else(|| anyhow!("side chat closed"))?;
        let mut req = json!({"subtype": "side_question", "question": text});
        if !io.history.is_empty() {
            req["history"] = Value::Array(io.history.clone());
        }
        let r = tokio::select! {
            r = exchange(io, &self.next, req) => r?,
            _ = self.closed.cancelled() => bail!("side chat closed"),
        };
        // The whole answer at once: the CLI streams nothing of a side question. Its only output
        // before the `control_response` is `control_request_progress`, whose `status` is
        // `started` or `api_retry` and carries no text (Claude Code 2.1.326–2.1.332), and
        // `--include-partial-messages` adds no `stream_event`s for it.
        let answer = r["response"].as_str().unwrap_or_default().to_string();
        on_text(&answer);
        io.history
            .push(json!({"question": text, "response": answer}));
        Ok(answer)
    }

    async fn close(&self) {
        self.closed.cancel();
        if let Some(mut io) = self.io.lock().await.take() {
            drop(io.stdin);
            let _ = io.child.kill().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forks_the_session_with_the_adapters_flags() {
        let o = SideOpen {
            session_id: "s1".into(),
            model: Some("opus".into()),
            mode: Some("acceptEdits".into()),
            mcp_servers: vec![
                json!({"type": "http", "name": "paseo", "url": "http://127.0.0.1:1/mcp",
                    "headers": [{"name": "Authorization", "value": "Bearer t"}]}),
                json!({"name": "fs", "command": "mcp-fs", "args": ["-r"],
                    "env": [{"name": "A", "value": "1"}]}),
            ],
            ..Default::default()
        };
        let a = args(&o);
        let at = |flag: &str| a.iter().position(|x| x == flag).map(|i| a[i + 1].as_str());
        assert_eq!(at("--resume"), Some("s1"));
        assert!(a.contains(&"--fork-session".to_string()));
        assert_eq!(at("--permission-mode"), Some("acceptEdits"));
        assert_eq!(at("--model"), Some("opus"));
        let mcp: Value =
            serde_json::from_str(at("--mcp-config").unwrap_or("{}")).unwrap_or_default();
        assert_eq!(
            mcp,
            json!({"mcpServers": {
                "paseo": {"type": "http", "url": "http://127.0.0.1:1/mcp",
                    "headers": {"Authorization": "Bearer t"}},
                "fs": {"type": "stdio", "command": "mcp-fs", "args": ["-r"], "env": {"A": "1"}},
            }})
        );
        // The adapter's default model and an unknown mode leave the CLI's defaults.
        let a = args(&SideOpen {
            model: Some("default".into()),
            mode: Some("weird".into()),
            ..o
        });
        assert!(!a.contains(&"--model".to_string()));
        assert_eq!(
            a.iter()
                .position(|x| x == "--permission-mode")
                .map(|i| a[i + 1].as_str()),
            Some("default")
        );
    }

    #[test]
    fn finds_the_sdk_binary_beside_the_adapter() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let nm = dir.path().join("node_modules");
        let script = nm.join("@agentclientprotocol/claude-agent-acp/dist/index.js");
        std::fs::create_dir_all(script.parent().unwrap_or(&nm))?;
        std::fs::write(&script, "")?;
        let bin = nm.join(&sdk_binary_dirs()[0]).join(if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        });
        std::fs::create_dir_all(bin.parent().unwrap_or(&nm))?;
        std::fs::write(&bin, "")?;
        let launch = paseo_plugin::ProviderLaunch::new("node", &[&script.to_string_lossy()]);
        assert_eq!(binary(&launch), std::fs::canonicalize(&bin)?);
        Ok(())
    }
}
