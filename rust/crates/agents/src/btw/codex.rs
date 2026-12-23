//! Codex's `/btw`: its side conversation (`/side`), as the Codex app runs it.
//!
//! The agent's thread is forked ephemeral without its turns listed (`thread/fork`), with Codex's
//! side-chat developer instructions; the side-chat policy and the history boundary are injected
//! as items (`thread/inject_items`), then each message is a turn on the fork. The fork carries
//! the parent's history, so the parent's cached prefix is reused. Tools follow the session's
//! permissions; the instructions keep them non-mutating, and approval requests are declined.
//! The side chat runs its own `codex app-server`, so the agent's process is never touched.

use std::sync::{Arc, Mutex};

use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use paseo_plugin::{OnText, ProviderLaunch, SideConversation, SideConversations, SideOpen};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::codex::items;
use paseo_provider::acp::{Adapter, Conn, Handler, Launch, RpcError};

/// Codex's `SIDE_DEVELOPER_INSTRUCTIONS` with its temporary side-chat line.
const DEVELOPER: &str = include_str!("side_dev.txt");
/// Codex's `SIDE_BOUNDARY_PROMPT`.
const BOUNDARY: &str = include_str!("side_bound.txt");

/// The items injected into the fork before its first turn.
pub fn fork_items() -> Value {
    json!([
        {"type": "message", "role": "developer", "content": [{"type": "input_text",
            "text": format!("<side_conversation>\n{DEVELOPER}\n</side_conversation>")}]},
        {"type": "message", "role": "user", "content": [{"type": "input_text",
            "text": format!("Side conversation boundary.\n\n{BOUNDARY}")}]},
    ])
}

/// `thread/fork` params for the agent's thread.
pub fn fork_params(o: &SideOpen) -> Value {
    // codex-acp mode ids: `read-only`, `agent`, `agent-full-access`.
    let mode = match o.mode.as_deref().unwrap_or_default() {
        m if m.ends_with("full-access") => "full-access",
        m => m,
    };
    let (approval, sandbox, _) = items::mode_policy(mode);
    let mut p = json!({
        "threadId": o.session_id,
        "ephemeral": true,
        "excludeTurns": true,
        "developerInstructions": DEVELOPER,
        "cwd": o.cwd,
        "approvalPolicy": approval,
        "sandbox": sandbox,
        // Approvals are declined here, also when a reviewer subagent answers the agent's own.
        "approvalsReviewer": "user",
        "config": {"mcp_servers": items::mcp_config(&Value::from(o.mcp_servers.clone()))},
    });
    if let Some((model, effort)) = o.model.as_deref().map(model_effort) {
        p["model"] = json!(model);
        if let Some(e) = effort {
            p["config"]["model_reasoning_effort"] = json!(e);
        }
    }
    p
}

/// The model and effort of a model id: codex-acp's `gpt-5[high]` or `gpt-5/high`, or the
/// native adapter's bare model.
fn model_effort(id: &str) -> (&str, Option<&str>) {
    if let Some((m, e)) = id.strip_suffix(']').and_then(|s| s.split_once('[')) {
        return (m, Some(e));
    }
    match id.split_once('/') {
        Some((m, e)) => (m, Some(e)),
        None => (id, None),
    }
}

/// `codex app-server`: the agent's own command when it runs one, else `codex` on PATH.
pub(crate) fn launch(l: &ProviderLaunch) -> Launch {
    let app_server = l.args.iter().any(|a| a == "app-server");
    Launch {
        command: if app_server {
            l.command.clone()
        } else {
            "codex".into()
        },
        args: if app_server {
            l.args.clone()
        } else {
            vec!["app-server".into()]
        },
        env: l.env.clone(),
        adapter: Adapter::Native(crate::codex::spawn),
    }
}

pub struct Codex;

#[async_trait]
impl SideConversations for Codex {
    async fn open(&self, o: SideOpen) -> anyhow::Result<Arc<dyn SideConversation>> {
        let st = Arc::new(St::default());
        let conn = Conn::spawn_process(&launch(&o.launch), &o.cwd, Arc::new(App(st.clone())))?;
        let side = Side { conn, st };
        if let Err(e) = side.start(&o).await {
            side.conn.kill().await;
            return Err(e);
        }
        Ok(Arc::new(side))
    }
}

#[derive(Default)]
struct St {
    inner: Mutex<Inner>,
    /// The app-server exited, or the side chat was closed.
    exited: CancellationToken,
}

#[derive(Default)]
struct Inner {
    thread: Option<String>,
    turn: Option<Turn>,
    closed: bool,
}

struct Turn {
    text: String,
    error: Option<String>,
    on_text: OnText,
    done: Option<oneshot::Sender<()>>,
}

impl St {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        paseo_core::lock(&self.inner)
    }
}

struct App(Arc<St>);

#[async_trait]
impl Handler for App {
    async fn notification(&self, _conn: &Arc<Conn>, method: &str, params: Value) {
        let mut i = self.0.lock();
        if params["threadId"].as_str() != i.thread.as_deref() {
            return;
        }
        let Some(t) = i.turn.as_mut() else {
            return;
        };
        match method {
            "item/agentMessage/delta" => {
                t.text
                    .push_str(params["delta"].as_str().unwrap_or_default());
                (t.on_text)(&t.text);
            }
            "error" if params["willRetry"] != true => {
                t.error = params["error"]["message"].as_str().map(String::from);
            }
            "thread/tokenUsage/updated" => {
                let last = &params["tokenUsage"]["last"];
                tracing::info!(
                    "btw codex usage: input {} cached {}",
                    last["inputTokens"],
                    last["cachedInputTokens"]
                );
            }
            "turn/completed" => {
                if t.error.is_none() && params["turn"]["status"] == "failed" {
                    t.error = params["turn"]["error"]["message"]
                        .as_str()
                        .map(String::from)
                        .or(Some("the side turn failed".into()));
                }
                if let Some(done) = t.done.take() {
                    let _ = done.send(());
                }
            }
            _ => {}
        }
    }

    async fn request(
        &self,
        _conn: &Arc<Conn>,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        if method.ends_with("/requestApproval") {
            return Ok(items::approval_reply(method, &params, Some("decline")));
        }
        Err(RpcError::internal(format!(
            "{method} is not supported in a side chat"
        )))
    }

    async fn closed(&self, _conn: &Arc<Conn>) {
        self.0.lock().closed = true;
        self.0.exited.cancel();
    }
}

struct Side {
    conn: Arc<Conn>,
    st: Arc<St>,
}

impl Side {
    async fn start(&self, o: &SideOpen) -> anyhow::Result<()> {
        self.conn
            .request(
                "initialize",
                json!({
                    "clientInfo": {"name": "paseo", "title": "Paseo", "version": env!("CARGO_PKG_VERSION")},
                    "capabilities": {"experimentalApi": true},
                }),
            )
            .await
            .map_err(|e| anyhow!("codex initialize: {e}"))?;
        self.conn
            .notify("initialized", json!({}))
            .await
            .map_err(|e| anyhow!("{e}"))?;
        let r = self
            .conn
            .request("thread/fork", fork_params(o))
            .await
            .map_err(|e| anyhow!("forking the thread: {e}"))?;
        let thread = r["thread"]["id"]
            .as_str()
            .context("thread/fork returned no thread")?
            .to_string();
        self.st.lock().thread = Some(thread.clone());
        self.conn
            .request(
                "thread/inject_items",
                json!({"threadId": thread, "items": fork_items()}),
            )
            .await
            .map_err(|e| anyhow!("starting the side conversation: {e}"))?;
        Ok(())
    }
}

#[async_trait]
impl SideConversation for Side {
    async fn send(&self, text: &str, on_text: OnText) -> anyhow::Result<String> {
        let (tx, rx) = oneshot::channel();
        let thread = {
            let mut i = self.st.lock();
            if i.closed {
                bail!("side chat closed");
            }
            if i.turn.is_some() {
                bail!("the side chat is still answering");
            }
            i.turn = Some(Turn {
                text: String::new(),
                error: None,
                on_text,
                done: Some(tx),
            });
            i.thread.clone().unwrap_or_default()
        };
        let started = self
            .conn
            .request(
                "turn/start",
                json!({"threadId": thread, "input": [{"type": "text", "text": text}]}),
            )
            .await;
        if let Err(e) = started {
            self.st.lock().turn = None;
            bail!("{e}");
        }
        tokio::select! {
            _ = rx => {}
            _ = self.st.exited.cancelled() => {
                self.st.lock().turn = None;
                bail!("side chat closed");
            }
        }
        let t = self.st.lock().turn.take().context("turn missing")?;
        match t.error {
            Some(e) => bail!("{e}"),
            None => Ok(t.text),
        }
    }

    async fn close(&self) {
        let thread = {
            let mut i = self.st.lock();
            i.closed = true;
            i.thread.clone()
        };
        if let Some(thread) = thread {
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                self.conn
                    .request("thread/unsubscribe", json!({"threadId": thread})),
            )
            .await;
        }
        self.st.exited.cancel();
        self.conn.kill().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forks_ephemeral_with_the_side_policy() {
        let o = SideOpen {
            session_id: "t1".into(),
            cwd: "/w".into(),
            model: Some("gpt-5[high]".into()),
            mode: Some("read-only".into()),
            ..Default::default()
        };
        let p = fork_params(&o);
        assert_eq!(p["threadId"], "t1");
        assert_eq!(p["ephemeral"], true);
        assert_eq!(p["excludeTurns"], true);
        assert_eq!(p["model"], "gpt-5");
        assert_eq!(p["config"]["model_reasoning_effort"], "high");
        assert_eq!(model_effort("gpt-5/low"), ("gpt-5", Some("low")));
        assert_eq!(model_effort("gpt-5"), ("gpt-5", None));
        let full = fork_params(&SideOpen {
            mode: Some("agent-full-access".into()),
            ..o
        });
        assert_eq!(full["sandbox"], "danger-full-access");
        assert_eq!(full["approvalsReviewer"], "user");
        assert_eq!(p["sandbox"], "read-only");
        assert!(
            p["developerInstructions"]
                .as_str()
                .is_some_and(|d| d.starts_with("You are in a side conversation"))
        );
        let items = fork_items();
        assert_eq!(items[0]["role"], "developer");
        assert!(
            items[0]["content"][0]["text"]
                .as_str()
                .is_some_and(|t| t.starts_with("<side_conversation>\n"))
        );
        assert_eq!(items[1]["role"], "user");
        assert!(
            items[1]["content"][0]["text"]
                .as_str()
                .is_some_and(|t| t.starts_with("Side conversation boundary.\n\nEverything before"))
        );
    }

    #[test]
    fn runs_its_own_app_server() {
        let acp = launch(&ProviderLaunch::new("/bin/codex-acp", &[]));
        assert_eq!(
            (acp.command.as_str(), acp.args.as_slice()),
            ("codex", &["app-server".to_string()][..])
        );
        let native = launch(&ProviderLaunch::new("/opt/codex", &["app-server"]));
        assert_eq!(native.command, "/opt/codex");
    }
}
