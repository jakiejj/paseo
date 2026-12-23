//! Port of CodexAppServerAgentSession's interrupted turn cleanup. A terminal
//! list has no turn ID, so the list alone cannot decide what to terminate.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use paseo_core::lock;
use serde_json::{Value, json};
use tokio_util::task::TaskTracker;

use paseo_provider::acp::Conn;

const RETAINED_TURNS: usize = 16;
const TERMINATE_TIMEOUT: Duration = Duration::from_secs(2);
const CLEANUP_WAIT: Duration = Duration::from_millis(4500);

#[derive(Default)]
struct Turn {
    id: String,
    running: HashSet<String>,
    terminated: HashSet<String>,
    accepted: bool,
}

#[derive(Default)]
pub(super) struct Terminals {
    turns: Mutex<VecDeque<Turn>>,
    cleanup: TaskTracker,
}

impl Terminals {
    // Interrupt acknowledgement may come after turn/completed. Register
    // the interrupt, sweep included, before returning control to the next
    // prompt.
    pub(super) fn track(&self, interrupt: impl std::future::Future<Output = ()> + Send + 'static) {
        self.cleanup.spawn(interrupt);
    }

    /// Codex accepted the interrupt of `turn`: end the commands it started.
    pub(super) fn accepted(&self, app: &Arc<Conn>, thread: &str, turn: &str) {
        self.update(app, thread, turn, |record| record.accepted = true);
    }

    pub(super) async fn wait(&self) {
        // Closing enables wait on an empty tracker. It still tracks tasks
        // spawned for commands reported while the first sweep is pending.
        self.cleanup.close();
        if tokio::time::timeout(CLEANUP_WAIT, self.cleanup.wait())
            .await
            .is_err()
        {
            tracing::warn!(target: "paseo_agents::codex::terminals", "Codex interrupted turn cleanup timed out");
        }
    }

    pub(super) fn observe(&self, app: &Arc<Conn>, method: &str, params: &Value) {
        if method == "turn/completed" && params["turn"]["status"] != "interrupted" {
            if let Some(turn) = params["turn"]["id"].as_str() {
                lock(&self.turns).retain(|t| t.id != turn);
            }
            return;
        }
        let item = &params["item"];
        if !matches!(
            item["type"].as_str(),
            Some("commandExecution" | "CommandExecution")
        ) {
            return;
        }
        let (Some(thread), Some(turn), Some(process)) = (
            params["threadId"].as_str(),
            params["turnId"].as_str().filter(|s| !s.is_empty()),
            item["processId"].as_str().filter(|s| !s.is_empty()),
        ) else {
            return;
        };
        if method == "item/started" {
            self.update(app, thread, turn, |t| {
                t.running.insert(process.to_owned());
            });
        } else if method == "item/completed"
            && item["status"] == "completed"
            && let Some(record) = lock(&self.turns).iter_mut().find(|t| t.id == turn)
        {
            // A failed command can still be alive after an interrupt.
            record.running.remove(process);
        }
    }

    fn update(&self, app: &Arc<Conn>, thread: &str, turn: &str, apply: impl FnOnce(&mut Turn)) {
        let mut turns = lock(&self.turns);
        let record = if let Some(t) = turns.iter_mut().find(|t| t.id == turn) {
            t
        } else {
            if turns.len() == RETAINED_TURNS {
                turns.pop_front();
            }
            turns.push_back(Turn {
                id: turn.to_owned(),
                ..Turn::default()
            });
            let Some(t) = turns.back_mut() else { return };
            t
        };
        apply(record);
        if !record.accepted {
            return;
        }
        for process in record.running.drain() {
            if !record.terminated.insert(process.clone()) {
                continue;
            }
            let app = app.clone();
            let params = json!({"threadId": thread, "processId": process});
            self.cleanup.spawn(async move {
                let request = app.request("thread/backgroundTerminals/terminate", params);
                match tokio::time::timeout(TERMINATE_TIMEOUT, request).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => tracing::warn!(target: "paseo_agents::codex::terminals", %error, "Codex terminal cleanup failed"),
                    Err(_) => tracing::warn!(target: "paseo_agents::codex::terminals", "Codex terminal cleanup timed out"),
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{AppSide, Inner, Turn};
    use super::*;
    use async_trait::async_trait;
    use paseo_provider::acp::{Handler, RpcError};

    #[derive(Default)]
    struct Server(Mutex<Vec<Value>>, Mutex<Value>);

    #[async_trait]
    impl Handler for Server {
        async fn notification(&self, _: &Arc<Conn>, _: &str, _: Value) {}
        async fn closed(&self, _: &Arc<Conn>) {}
        async fn request(
            &self,
            _: &Arc<Conn>,
            method: &str,
            params: Value,
        ) -> Result<Value, RpcError> {
            match method {
                "thread/loaded/list" => Ok(lock(&self.1)["loaded"].clone()),
                "thread/backgroundTerminals/list" => {
                    let row = lock(&self.1)["threads"]
                        [params["threadId"].as_str().unwrap_or_default()]
                    .clone();
                    if row.get("__jsonRpcError").is_some() {
                        Err(RpcError::method_not_found(method))
                    } else {
                        Ok(row)
                    }
                }
                "turn/interrupt" => Ok(json!({})),
                "thread/backgroundTerminals/terminate" => {
                    lock(&self.0).push(params);
                    Ok(json!({"terminated": true}))
                }
                _ => panic!("unexpected app-server request: {method}"),
            }
        }
    }

    #[tokio::test]
    async fn codex_provider_parity_runtime_safety() -> anyhow::Result<()> {
        let server = Arc::new(Server::default());
        let inner = Arc::new(Inner::default());
        inner.st().thread = Some("thread-1".into());
        let (client, _peer) =
            Conn::in_process(Arc::new(AppSide(inner.clone())), server.clone(), None);
        assert!(inner.app.set(client.clone()).is_ok());
        for line in
            include_str!("../../../agents/tests/fixtures/codex-runtime-safety.jsonl").lines()
        {
            let record: Value = serde_json::from_str(line)?;
            *lock(&server.1) = record.clone();
            let actual = inner.can_stop().await.unwrap_or(false);
            assert_eq!(json!(actual), record["canStop"], "{line}");
        }
        client.kill().await;
        Ok(())
    }

    #[tokio::test]
    async fn codex_provider_parity_interrupted_terminals() -> anyhow::Result<()> {
        let server = Arc::new(Server::default());
        let inner = Arc::new(Inner::default());
        inner.st().thread = Some("thread-1".into());
        let side = Arc::new(AppSide(inner.clone()));
        let (client, _peer) = Conn::in_process(side.clone(), server.clone(), None);
        assert!(inner.app.set(client.clone()).is_ok());
        for line in include_str!("../../../agents/tests/fixtures/codex-interrupt.jsonl").lines() {
            let record: Value = serde_json::from_str(line)?;
            let method = record["input"]["method"].as_str().unwrap_or_default();
            let params = &record["input"]["params"];
            if method == "turn/interrupt" {
                let turn = params["turnId"].as_str().unwrap_or_default().to_string();
                let (done, _) = tokio::sync::oneshot::channel();
                let mut running = Turn::new(1, done);
                running.id = Some(turn.clone());
                running.started = Some(turn);
                inner.st().turn = Some(running);
                inner.interrupt();
                inner.terminals.wait().await;
                inner.st().turn = None;
            } else {
                side.notification(&client, method, params.clone()).await;
            }
            inner.terminals.wait().await;
            let mut actual = lock(&server.0).clone();
            actual.sort_by_key(|row| row["processId"].to_string());
            assert_eq!(json!(actual), record["terminated"], "{line}");
        }
        client.kill().await;
        Ok(())
    }
}
