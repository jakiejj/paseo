//! The native Claude transport (`[agents] claude_transport = "native"`): drives
//! the `claude` CLI over its stream-json protocol, the one the Claude Agent SDK
//! speaks (`--input-format stream-json --output-format stream-json`, control
//! requests for initialize, `can_use_tool`, hooks, interrupt and settings), and
//! presents it to the runtime as the TypeScript SDK worker (`rs-worker.ts`): the
//! same ACP requests, `paseo_claude_runtime_safety` frames and
//! `paseo_background_tasks` inventories. The runtime drives both the same way.
//!
//! Frames carry no TypeScript decision, so Rust decides runtime safety alone.
//! As the worker does, the CLI starts with the session's first prompt, so a
//! catalog probe starts no Claude process. A setting that needs a new process
//! (thinking effort) relaunches it with `--resume` before the next prompt.

mod catalog;
pub(crate) mod children;
mod events;
pub(crate) mod history;
pub(crate) mod js;
mod launch;
mod load;
mod mcp;
mod metrics;
pub(crate) mod notification;
mod partial_json;
pub(crate) mod permissions;
mod presentation;
// Used by the turn port that follows.
#[allow(dead_code)]
mod redact;
mod rewind;
mod timeline;
#[allow(dead_code)]
mod tool_detail;
mod tool_mapper;
mod turn_text;

#[cfg(test)]
mod parity_tests;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::acp::{Conn, Handler, Launch, PROTOCOL_VERSION, RpcError, STEER_METHOD};
use permissions::Asked;

/// How long a control request may take before the transport gives up on it.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a cancel waits for the CLI to acknowledge the interrupt.
const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(5);
/// The callback ids in `initialize`, numbered as the SDK numbers them: the hooks
/// that name a subagent's effort (`buildSubagentEffortHooks`), then Stop.
const EFFORT_HOOKS: [&str; 3] = ["hook_0", "hook_1", "hook_2"];
const STOP_HOOK: &str = "hook_3";

/// `DEFAULT_MODES` in claude/agent.ts.
const MODES: [(&str, &str, &str); 5] = [
    (
        "plan",
        "Plan Mode",
        "Analyze the codebase without executing tools or edits",
    ),
    (
        "default",
        "Always Ask",
        "Prompts for permission the first time a tool is used",
    ),
    (
        "acceptEdits",
        "Accept File Edits",
        "Automatically approves edit-focused tools without prompting",
    ),
    (
        "auto",
        "Auto mode",
        "Uses a model classifier to review permission prompts automatically",
    ),
    (
        "bypassPermissions",
        "Bypass",
        "Skip all permission prompts (use with caution)",
    ),
];
/// `getClaudeCustomModelThinkingOptions`: the standard effort levels.
const EFFORTS: [(&str, &str); 4] = [
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("max", "Max"),
];

/// Start the transport and return the runtime's end of the ACP pair.
pub fn spawn(launch: &Launch, _cwd: &Path, client: Arc<dyn Handler>) -> anyhow::Result<Arc<Conn>> {
    let inner = Inner::new(launch);
    let (ours, agent) = Conn::in_process_as(client, Arc::new(AcpSide(inner.clone())), None, true);
    let _ = inner.acp.set(agent);
    Ok(ours)
}

struct Inner {
    launch: Launch,
    /// The agent end of the ACP pair: to the runtime.
    acp: OnceLock<Arc<Conn>>,
    /// The running CLI. Held while one launches, so prompts share a launch.
    cli: tokio::sync::Mutex<Option<Arc<Conn>>>,
    st: Mutex<St>,
}

#[derive(Default)]
struct St {
    session: Option<Session>,
    labels: events::Labels,
    timeline: timeline::Timeline,
    /// Context usage and session metrics (`usage_update`, `paseo_session_metrics`).
    metrics: metrics::Usage,
    /// Numbers CLI processes; a late exit of a replaced one is ignored.
    generation: u64,
    /// The `session/prompt` being answered.
    prompt: Option<oneshot::Sender<Result<Value, RpcError>>>,
    cancelled: bool,
    /// Between the CLI's `system/init` and its `result`.
    in_turn: bool,
    /// An interrupted turn's late `result`, to drop. The next turn's init clears it.
    drain: bool,
    /// A turn Claude started on its own, as the worker's async task.
    autonomous: Option<String>,
    turn_seq: u64,
    /// What Claude asks the user, and what it may do without asking.
    permissions: permissions::Ledger,
    /// Our control requests awaiting the CLI.
    controls: HashMap<String, oneshot::Sender<Result<Value, String>>>,
    control_seq: u64,
    /// Background tasks with their real fields, by task id, in CLI order.
    tasks: Vec<Value>,
    task_tools: HashMap<String, String>,
    children: children::Children,
    tool_commands: HashMap<String, (String, String)>,
    published: Option<Value>,
    resume_metadata: Option<Value>,
    commands_published: bool,
    commands: Vec<Value>,
    closed: bool,
}

struct Session {
    id: String,
    cwd: String,
    /// The external MCP servers, in request order.
    mcp: Vec<launch::Server>,
    /// The builtin Paseo server, served in process (`mcp.rs`).
    paseo: Option<Arc<mcp::PaseoServer>>,
    /// Launch with `--resume`: the conversation exists.
    resume: bool,
    mode: String,
    model: Option<String>,
    effort: String,
    /// The next prompt starts a new process.
    relaunch: bool,
    /// Keep Claude Code's recorded system prompt (`planPromptSnapshot`).
    keep_snapshot: bool,
}

fn random_uuid() -> String {
    let b: [u8; 16] = rand::random();
    let hex: String = b.iter().map(|b| format!("{b:02x}")).collect();
    let v = |s: &str, x: u8| format!("{:x}{}", x, &s[1..]);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        v(&hex[12..16], 4),
        v(&hex[16..20], 8 | (b[8] >> 4 & 3)),
        &hex[20..]
    )
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// The message a user sees for an SDK error (`normalizeClaudeSdkError`, agent.ts).
fn normalized(mut e: RpcError) -> RpcError {
    e.message = launch::warnings::normalize_sdk_error_message(&e.message);
    e
}

fn turn_error(message: impl Into<String>, kind: Option<String>) -> RpcError {
    RpcError {
        code: -32000,
        message: message.into(),
        data: kind.map(|k| json!({"errorKind": k})),
    }
}

impl Inner {
    fn new(launch: &Launch) -> Arc<Self> {
        Arc::new(Self {
            launch: launch.clone(),
            acp: OnceLock::new(),
            cli: tokio::sync::Mutex::new(None),
            st: Mutex::new(St::default()),
        })
    }

    fn st(&self) -> std::sync::MutexGuard<'_, St> {
        paseo_core::lock(&self.st)
    }

    fn acp(&self) -> Result<&Arc<Conn>, RpcError> {
        self.acp
            .get()
            .ok_or_else(|| RpcError::internal("not connected"))
    }

    fn session_id(&self) -> String {
        self.st()
            .session
            .as_ref()
            .map(|s| s.id.clone())
            .unwrap_or_default()
    }

    async fn update(&self, update: Value) {
        let sid = self.session_id();
        if let Ok(acp) = self.acp() {
            let _ = acp
                .notify(
                    "session/update",
                    json!({"sessionId": sid, "update": update}),
                )
                .await;
        }
    }

    async fn frame(&self, input: Value) {
        self.update(json!({"sessionUpdate": "paseo_claude_runtime_safety", "input": input}))
            .await;
    }

    fn inventory(st: &St) -> Value {
        let idle = st.prompt.is_none()
            && st.autonomous.is_none()
            && st.permissions.is_empty()
            && !st.in_turn
            && !st.children.running();
        json!({
            "sessionUpdate": "paseo_background_tasks",
            "tasks": st.tasks,
            "subagents": st.children.listed(),
            "canStopRuntime": idle && st.tasks.is_empty(),
            "idle": idle,
        })
    }

    /// Send the inventory when it changed.
    async fn publish(&self) {
        let update = {
            let mut st = self.st();
            let inventory = Self::inventory(&st);
            if st.published.as_ref() == Some(&inventory) {
                return;
            }
            st.published = Some(inventory.clone());
            inventory
        };
        self.update(update).await;
    }

    /// What TypeScript persists in the session's handle metadata.
    async fn publish_resume_metadata(&self) {
        let update = {
            let mut st = self.st();
            let Some(s) = &st.session else { return };
            let receipt = if s.keep_snapshot {
                json!({"sessionId": s.id, "appendHash": launch::append_hash()})
            } else {
                json!({"sessionId": s.id, "detached": true})
            };
            let mut metadata = json!({"claudePromptSnapshot": receipt, "modeId": s.mode});
            if let Some(m) = &s.model {
                metadata["model"] = json!(m);
            }
            if s.effort != "default" {
                metadata["thinkingOptionId"] = json!(s.effort);
            }
            if st.resume_metadata.as_ref() == Some(&metadata) {
                return;
            }
            st.resume_metadata = Some(metadata.clone());
            json!({"sessionUpdate": "paseo_resume_metadata", "metadata": metadata})
        };
        self.update(update).await;
    }

    fn options(st: &St) -> Value {
        let effort = st.session.as_ref().map_or("default", |s| s.effort.as_str());
        let mut levels = vec![json!({"value": "default", "name": "Default"})];
        levels.extend(EFFORTS.iter().map(|(v, n)| json!({"value": v, "name": n})));
        json!([
            {"id": "effort", "category": "thought_level", "name": "Thinking", "type": "select",
             "currentValue": effort, "options": levels},
            {"id": "fast-mode", "name": "Fast mode", "type": "select", "currentValue": "off",
             "options": [{"value": "off", "name": "Off"}]},
        ])
    }

    async fn open(&self, params: &Value, resuming: bool) -> Result<Value, RpcError> {
        let cwd = params["cwd"]
            .as_str()
            .filter(|c| !c.is_empty())
            .ok_or_else(|| RpcError::internal("Invalid Claude worker parameters"))?;
        let meta = &params["_meta"]["paseo"]["resumeMetadata"];
        let id = if resuming {
            params["sessionId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::internal("Invalid Claude worker parameters"))?
                .to_string()
        } else {
            random_uuid()
        };
        let receipt = &meta["claudePromptSnapshot"];
        // A resume keeps the recorded prompt only while its receipt shows the same append.
        let keep_snapshot = !resuming
            || (receipt["sessionId"] == id.as_str()
                && receipt["appendHash"] == launch::append_hash().as_str());
        let session = Session {
            id: id.clone(),
            cwd: cwd.into(),
            mcp: launch::external_servers(&params["mcpServers"]),
            paseo: mcp::builtin_endpoint(&params["mcpServers"])
                .map(mcp::PaseoServer::new)
                .transpose()
                .map_err(|e| RpcError::internal(format!("{e:#}")))?
                .map(Arc::new),
            resume: resuming,
            mode: meta["modeId"]
                .as_str()
                .filter(|m| MODES.iter().any(|(id, ..)| id == m))
                .unwrap_or("default")
                .into(),
            model: meta["model"].as_str().map(String::from),
            effort: meta["thinkingOptionId"]
                .as_str()
                .unwrap_or("default")
                .into(),
            relaunch: false,
            keep_snapshot,
        };
        {
            let mut st = self.st();
            if st.session.is_some() {
                return Err(RpcError::internal("Claude session already open"));
            }
            st.permissions.observe_mode(&session.mode);
            st.session = Some(session);
        }
        if resuming {
            // The runtime keeps its own copy of the conversation, except for one it imports.
            let conversation = params["_meta"]["paseo"]["replay"] != false;
            self.load_history(cwd, &id, conversation).await;
        }
        let response = {
            let mut st = self.st();
            let modes: Vec<_> = MODES
                .iter()
                .map(|(id, name, description)| json!({"id": id, "name": name, "description": description}))
                .collect();
            let models: Vec<_> = ["default", "opus", "sonnet", "haiku"]
                .iter()
                .map(|m| json!({"modelId": m, "name": m}))
                .collect();
            let session = st.session.as_ref();
            let current_model = session
                .and_then(|s| s.model.clone())
                .unwrap_or_else(|| "default".into());
            let current_mode = session.map(|s| s.mode.clone());
            let inventory = Self::inventory(&st);
            st.published = Some(inventory.clone());
            json!({
                "sessionId": id,
                "_meta": {"paseo": {"inventory": inventory}},
                "modes": {"currentModeId": current_mode, "availableModes": modes},
                "models": {"currentModelId": current_model, "availableModels": models},
                "configOptions": Self::options(&st),
            })
        };
        // Sent once Claude runs: before the reply the runtime has no session id to file it under.
        Ok(response)
    }

    /// The running CLI, launching it (again) when needed.
    async fn cli(self: &Arc<Self>) -> Result<Arc<Conn>, RpcError> {
        match self.launch_cli(None).await {
            // agent.ts launchQuery: a CLI too old for MCP servers in initialize starts without them.
            Err(e) => match launch::warnings::match_initialize_version_error(&e.message) {
                Some(version)
                    if self
                        .st()
                        .session
                        .as_ref()
                        .is_some_and(|s| !s.mcp.is_empty()) =>
                {
                    self.launch_cli(Some(version)).await
                }
                _ => Err(normalized(e)),
            },
            ok => ok,
        }
    }

    /// The external servers one launch passes in `initialize`, and whether it passes any:
    /// none when the CLI predates them, or when a retry skips them (agent.ts
    /// resolveMcpServersForLaunch).
    async fn external_for_launch(
        &self,
        skip: Option<Option<String>>,
    ) -> (Vec<launch::Server>, bool) {
        let (servers, cwd) = match self.st().session.as_ref() {
            Some(s) => (s.mcp.clone(), PathBuf::from(&s.cwd)),
            None => return (vec![], false),
        };
        if servers.is_empty() {
            return (vec![], false);
        }
        let version = match skip {
            Some(version) => version,
            None => launch::probe_version(&self.launch, &cwd).await,
        };
        if launch::warnings::supports_mcp_servers_via_initialize(version.as_deref()) {
            return (servers, true);
        }
        let mut names: Vec<String> = servers.iter().map(|(name, _)| name.clone()).collect();
        names.sort();
        tracing::warn!(
            "{}",
            launch::warnings::skipped_external_servers_warning(&names, version.as_deref())
        );
        (vec![], false)
    }

    async fn launch_cli(
        self: &Arc<Self>,
        skip: Option<Option<String>>,
    ) -> Result<Arc<Conn>, RpcError> {
        let mut slot = self.cli.lock().await;
        let relaunch = self.st().session.as_ref().is_some_and(|s| s.relaunch);
        if let Some(cli) = slot.take() {
            if !cli.is_closed() && !relaunch {
                *slot = Some(cli.clone());
                return Ok(cli);
            }
            if !cli.is_closed() {
                // Replaced, not crashed: retire it here, its exit is ignored.
                self.st().generation += 1;
                cli.kill().await;
                self.exited().await;
            }
        }
        // The SDK captures the in-process server before it sends `initialize`.
        let paseo = self.st().session.as_ref().and_then(|s| s.paseo.clone());
        let manifest = match &paseo {
            Some(server) => server.capture_manifest().await,
            None => None,
        };
        let (external, via_initialize) = self.external_for_launch(skip).await;
        let (launch, cwd, generation, keep_snapshot) = {
            let mut st = self.st();
            let s = st
                .session
                .as_mut()
                .ok_or_else(|| RpcError::internal("No open Claude session"))?;
            s.relaunch = false;
            let mut launch = self.launch.clone();
            // External servers go in `initialize` (`mcpServersDelivery: "initialize"`), so they
            // are not on argv.
            launch
                .args
                .extend(launch::args(s, &external, via_initialize));
            launch.env.extend(launch::env());
            let cwd = PathBuf::from(&s.cwd);
            let keep = s.keep_snapshot;
            st.generation += 1;
            (launch, cwd, st.generation, keep)
        };
        let handler = Arc::new(CliSide {
            inner: self.clone(),
            generation,
        });
        let cli =
            Conn::spawn_process_unsetting(&launch, &cwd, handler, launch::UNSET_ENV.as_slice())
                .map_err(|e| RpcError::internal(format!("{e:#}")))?;
        {
            let mut st = self.st();
            st.labels.clear();
            st.metrics.query_started();
            st.tasks.clear();
            st.task_tools.clear();
            st.tool_commands.clear();
            if let Some(s) = st.session.as_mut() {
                // Every later launch continues this conversation.
                s.resume = true;
            }
        }
        self.frame(json!({"type": "reset"})).await;
        self.publish().await;
        let init = launch::initialize(keep_snapshot, paseo.is_some(), manifest, &external);
        let response = match self.control(&cli, init, CONTROL_TIMEOUT).await {
            Ok(r) => r,
            Err(e) => {
                cli.kill().await;
                return Err(e);
            }
        };
        // The CLI must confirm the servers it was sent (sdk.mjs: `mcp_servers_applied`).
        if via_initialize && !response["mcp_servers_applied"].is_boolean() {
            cli.kill().await;
            return Err(RpcError::internal(launch::too_old_error(
                &response["claude_code_version"],
            )));
        }
        self.st().commands = response["commands"].as_array().cloned().unwrap_or_default();
        self.publish_resume_metadata().await;
        *slot = Some(cli.clone());
        Ok(cli)
    }

    async fn control(&self, cli: &Conn, request: Value, wait: Duration) -> Result<Value, RpcError> {
        let (tx, rx) = oneshot::channel();
        let id = {
            let mut st = self.st();
            st.control_seq += 1;
            let id = format!("paseo_{}", st.control_seq);
            st.controls.insert(id.clone(), tx);
            id
        };
        let msg = json!({"type": "control_request", "request_id": id, "request": request});
        if let Err(e) = cli.send_raw(&msg).await {
            self.st().controls.remove(&id);
            return Err(e);
        }
        match tokio::time::timeout(wait, rx).await {
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(e))) => Err(RpcError::internal(e)),
            Ok(Err(_)) => Err(RpcError::internal("Claude exited")),
            Err(_) => {
                self.st().controls.remove(&id);
                Err(RpcError::internal(format!(
                    "Claude did not answer {}",
                    msg["request"]["subtype"]
                )))
            }
        }
    }

    /// A control request to the running CLI, if one runs.
    async fn live_control(self: &Arc<Self>, request: Value) -> Result<bool, RpcError> {
        let cli = self.cli.lock().await.clone().filter(|c| !c.is_closed());
        match cli {
            Some(cli) => self
                .control(&cli, request, CONTROL_TIMEOUT)
                .await
                .map(|_| true),
            None => Ok(false),
        }
    }

    async fn publish_commands(&self) {
        let commands = {
            let mut st = self.st();
            if st.commands_published {
                return;
            }
            st.commands_published = true;
            st.commands.clone()
        };
        let commands: Vec<_> = commands
            .iter()
            .map(|c| {
                json!({
                    "name": c["name"],
                    "description": c["description"].as_str().unwrap_or_default(),
                    "input": {"hint": c["argumentHint"]},
                    "_meta": {"kind": c.get("kind")},
                })
            })
            .collect();
        self.update(
            json!({"sessionUpdate": "available_commands_update", "availableCommands": commands}),
        )
        .await;
    }

    fn user_message(prompt: &Value) -> Result<Value, RpcError> {
        let invalid = || RpcError::internal("Invalid Claude worker parameters");
        let blocks = prompt
            .as_array()
            .filter(|b| !b.is_empty())
            .ok_or_else(invalid)?;
        let mut content = vec![];
        // The last typed slash command (agent.ts sendMessage): Claude Code expands it only as the
        // message's last block, so it moves there when images or attachments follow it.
        let mut typed_slash = None;
        for b in blocks {
            match b["type"].as_str() {
                Some("text") => {
                    let text = b["text"].as_str().ok_or_else(invalid)?;
                    // Attachments rendered as text carry a mimeType; the typed text does not.
                    if b.get("mimeType").is_none() && launch::is_slash_command(text) {
                        typed_slash = Some(content.len());
                    }
                    content.push(json!({"type": "text", "text": text}));
                }
                // Other mime types are dropped, as TypeScript does (isImageMimeType).
                Some("image") if launch::is_image_mime_type(&b["mimeType"]) => content
                    .push(json!({"type": "image", "source": {
                        "type": "base64", "media_type": b["mimeType"], "data": b["data"]}})),
                Some("image") => {}
                _ => return Err(invalid()),
            }
        }
        if let Some(index) = typed_slash.filter(|i| *i + 1 < content.len()) {
            let slash = content.remove(index);
            content.push(slash);
        }
        Ok(json!({
            "type": "user",
            "session_id": "",
            "message": {"role": "user", "content": content},
            "parent_tool_use_id": null,
            "uuid": random_uuid(),
        }))
    }

    async fn prompt(self: &Arc<Self>, params: &Value) -> Result<Value, RpcError> {
        let message = Self::user_message(&params["prompt"])?;
        if self.st().prompt.is_some() {
            return Err(RpcError::internal("Claude prompt already active"));
        }
        let cli = self.cli().await?;
        let (tx, rx) = oneshot::channel();
        {
            let mut st = self.st();
            if st.prompt.is_some() {
                return Err(RpcError::internal("Claude prompt already active"));
            }
            st.prompt = Some(tx);
            st.timeline.begin_turn();
            st.cancelled = false;
            st.timeline.error_kind = None;
            st.metrics.begin_turn();
        }
        self.publish().await;
        self.frame(json!({"type": "prompt_sent"})).await;
        self.publish_commands().await;
        if let Err(e) = cli.send_raw(&message).await {
            self.st().prompt = None;
            self.publish().await;
            return Err(e);
        }
        rx.await
            .unwrap_or_else(|_| Err(RpcError::internal("Claude session closed")))
    }

    async fn cancel(self: &Arc<Self>) {
        let (prompt, permissions, autonomous, flushed) = {
            let mut st = self.st();
            st.cancelled = true;
            if st.in_turn || st.prompt.is_some() || st.autonomous.is_some() {
                st.drain = true;
            }
            st.in_turn = false;
            // The calls still running are cancelled before the turn's terminal update.
            let flushed = if st.drain {
                st.timeline.flush_turn()
            } else {
                vec![]
            };
            let permissions = st.permissions.withdraw_all();
            if st.prompt.is_some() || st.autonomous.is_some() {
                st.children.cancel_foreground(now_ms());
            }
            (st.prompt.take(), permissions, st.autonomous.take(), flushed)
        };
        for update in flushed {
            self.update(update).await;
        }
        let cli = self.cli.lock().await.clone().filter(|c| !c.is_closed());
        if let Ok(acp) = self.acp() {
            for (_, acp_id) in &permissions {
                let _ = acp
                    .notify("$/cancel_request", json!({"requestId": acp_id}))
                    .await;
            }
        }
        if let Some(cli) = &cli
            && (prompt.is_some() || autonomous.is_some())
            && let Err(e) = self
                .control(cli, json!({"subtype": "interrupt"}), INTERRUPT_TIMEOUT)
                .await
        {
            tracing::debug!("claude interrupt: {e}");
        }
        // After the interrupt, as the worker answers: each ask the CLI still holds is refused.
        if let Some(cli) = &cli {
            for (request_id, _) in &permissions {
                let _ = cli
                    .send_raw(&control_error(request_id, permissions::CANCELED))
                    .await;
            }
        }
        if let Some(id) = autonomous {
            self.update(json!({"sessionUpdate": "async_task_state_update", "asyncTaskId": id, "state": "stopped"}))
                .await;
        }
        self.publish().await;
        if let Some(tx) = prompt {
            let _ = tx.send(Ok(json!({"stopReason": "cancelled"})));
        }
    }

    async fn steer(self: &Arc<Self>, params: &Value) -> Result<Value, RpcError> {
        let message = Self::user_message(&params["prompt"]);
        let active = {
            let st = self.st();
            st.prompt.is_some() || st.autonomous.is_some()
        };
        let cli = self.cli.lock().await.clone().filter(|c| !c.is_closed());
        match (active, cli, message) {
            (true, Some(cli), Ok(mut message)) => {
                // Claude Code holds a `next` message until the current step ends.
                message["priority"] = json!("next");
                cli.send_raw(&message).await?;
                Ok(json!({"outcome": "injected"}))
            }
            // RS owns fallback delivery.
            _ => Ok(json!({"outcome": "promptRequired"})),
        }
    }

    async fn set_mode(self: &Arc<Self>, params: &Value) -> Result<Value, RpcError> {
        let mode = params["modeId"]
            .as_str()
            .filter(|m| MODES.iter().any(|(id, ..)| id == m))
            .ok_or_else(|| RpcError::internal("Invalid Claude mode"))?
            .to_string();
        self.apply_mode(&mode).await?;
        Ok(json!({}))
    }

    /// Switches the CLI's permission mode and tells the runtime. Used by the mode RPC and by
    /// a plan approval that enters a mode (`setMode` in agent.ts).
    async fn apply_mode(self: &Arc<Self>, mode: &str) -> Result<(), RpcError> {
        let previous = self.st().session.as_ref().map(|s| s.mode.clone());
        if let Some(s) = self.st().session.as_mut() {
            s.mode = mode.into();
        }
        // TypeScript's setMode (agent.ts): ensureQuery launches the CLI in the mode when none
        // runs, then the mode is sent to it. A failure keeps the previous mode.
        let sent = match self.cli().await {
            Ok(cli) => {
                self.control(
                    &cli,
                    json!({"subtype": "set_permission_mode", "mode": mode}),
                    CONTROL_TIMEOUT,
                )
                .await
            }
            Err(e) => Err(e),
        };
        if let Err(e) = sent {
            if let (Some(previous), Some(s)) = (&previous, self.st().session.as_mut()) {
                s.mode = previous.clone();
            }
            return Err(e);
        }
        {
            let mut st = self.st();
            st.permissions.set_mode(previous.as_deref(), mode);
        }
        self.update(json!({"sessionUpdate": "current_mode_update", "currentModeId": mode}))
            .await;
        self.publish_resume_metadata().await;
        Ok(())
    }

    async fn set_model(self: &Arc<Self>, params: &Value) -> Result<Value, RpcError> {
        let model = match params["modelId"].as_str() {
            Some("default") => None,
            Some(m) if !m.is_empty() => Some(m.to_string()),
            _ => return Err(RpcError::internal("Invalid Claude worker parameters")),
        };
        let mut request = json!({"subtype": "set_model"});
        if let Some(m) = &model {
            request["model"] = json!(m);
        }
        self.live_control(request).await?;
        if let Some(s) = self.st().session.as_mut() {
            s.model = model;
        }
        self.publish_resume_metadata().await;
        Ok(json!({"configOptions": Self::options(&self.st())}))
    }

    async fn set_option(self: &Arc<Self>, params: &Value) -> Result<Value, RpcError> {
        let value = params["value"].as_str().unwrap_or_default();
        match params["configId"].as_str() {
            Some("effort" | "thought_level")
                if value == "default"
                    || value == "off"
                    || EFFORTS.iter().any(|(v, _)| *v == value) =>
            {
                if let Some(s) = self.st().session.as_mut()
                    && s.effort != value
                {
                    s.effort = value.into();
                    // A launch flag: the next prompt starts a new process.
                    s.relaunch = true;
                }
                self.publish_resume_metadata().await;
            }
            Some("fast-mode") if value == "off" => {}
            _ => return Err(RpcError::internal("Unknown Claude option")),
        }
        Ok(json!({"configOptions": Self::options(&self.st())}))
    }

    async fn stop_task(self: &Arc<Self>, params: &Value) -> Result<Value, RpcError> {
        let id = params["asyncTaskId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| RpcError::internal("Invalid Claude worker parameters"))?;
        if !self
            .live_control(json!({"subtype": "stop_task", "task_id": id}))
            .await?
        {
            return Err(RpcError::internal("Stopping tasks unavailable"));
        }
        Ok(json!({}))
    }

    /// The CLI exited (or was replaced): what TypeScript does when its query ends.
    async fn exited(&self) {
        let (prompt, cancelled, autonomous) = {
            let mut st = self.st();
            for (_, tx) in st.controls.drain() {
                let _ = tx.send(Err("Claude exited".into()));
            }
            drop(st.permissions.withdraw_all());
            st.tasks.clear();
            // The children first: none of them outlives the process.
            st.children.fail_running(now_ms());
            st.children.cancel_foreground(now_ms());
            st.in_turn = false;
            st.drain = false;
            (st.prompt.take(), st.cancelled, st.autonomous.take())
        };
        self.frame(json!({"type": "retire"})).await;
        if let Some(id) = autonomous {
            self.update(json!({"sessionUpdate": "async_task_state_update", "asyncTaskId": id, "state": "failed"}))
                .await;
        }
        self.publish().await;
        if let Some(tx) = prompt {
            let _ = tx.send(if cancelled {
                Ok(json!({"stopReason": "cancelled"}))
            } else {
                // The exit status is not known here: Claude Code stops its background
                // work when it exits on its own, not when a signal kills it.
                Err(RpcError::internal(
                    "Claude stopped unexpectedly. If it was killed, background shells, monitors or other work it had running may still be running.",
                ))
            });
        }
    }

    /// One control request from the CLI. The SDK answers what Paseo sets no callback for
    /// itself, as `processControlRequest` does: `elicitation` declines, and a dialog nothing
    /// answers is left silent for the CLI to settle.
    async fn on_control_request(self: &Arc<Self>, cli: &Arc<Conn>, msg: Value) {
        let request_id = msg["request_id"].as_str().unwrap_or_default().to_string();
        let request = &msg["request"];
        match request["subtype"].as_str().unwrap_or_default() {
            "can_use_tool" => self.can_use_tool(cli, request_id, request.clone()).await,
            "mcp_message" => self.mcp_message(cli, request_id, request).await,
            "hook_callback" => {
                if EFFORT_HOOKS.contains(&request["callback_id"].as_str().unwrap_or_default()) {
                    self.st().children.observe_hook(&request["input"], now_ms());
                    self.publish().await;
                }
                if request["callback_id"] == STOP_HOOK
                    && request["input"]["hook_event_name"] == "Stop"
                {
                    let input = self.st().labels.stop(&request["input"]);
                    self.frame(input).await;
                }
                let _ = cli.send_raw(&control_success(&request_id, json!({}))).await;
            }
            "elicitation" => {
                let _ = cli
                    .send_raw(&control_success(&request_id, json!({"action": "decline"})))
                    .await;
            }
            "request_user_dialog"
            | "remote_tool_call"
            | "remote_plumbing_call"
            | "remote_tools_probe"
            | "remote_tools_reannounce" => {}
            "oauth_token_refresh" => {
                let _ = cli
                    .send_raw(&control_error(
                        &request_id,
                        "getOAuthToken callback is not provided.",
                    ))
                    .await;
            }
            "host_auth_token_refresh" => {
                let _ = cli
                    .send_raw(&control_error(
                        &request_id,
                        "getHostAuthToken callback is not provided.",
                    ))
                    .await;
            }
            other => {
                let _ = cli
                    .send_raw(&control_error(
                        &request_id,
                        &format!("Unsupported control request subtype: {other}"),
                    ))
                    .await;
            }
        }
    }

    /// A `can_use_tool` ask (`canUseTool` in agent.ts): Bypass approves it, the user decides
    /// it over ACP, or it is denied.
    async fn can_use_tool(self: &Arc<Self>, cli: &Arc<Conn>, cli_id: String, request: Value) {
        let paseo_id = format!("permission-{}", random_uuid());
        let options = permissions::sdk_options(&request);
        let tool_use_id = options.get("toolUseID").cloned();
        let tool = request["tool_name"].as_str().unwrap_or_default();
        let input = if request["input"].is_object() {
            request["input"].clone()
        } else {
            json!({})
        };
        let asked = {
            let mut st = self.st();
            let st = &mut *st;
            let (session_id, mode, cwd, servers) = match &st.session {
                Some(s) => (
                    s.id.clone(),
                    Some(s.mode.clone()),
                    s.cwd.clone(),
                    mcp_server_names(s),
                ),
                None => (String::new(), None, String::new(), vec![]),
            };
            st.permissions.ask(
                permissions::Asking {
                    id: &paseo_id,
                    cli_id: &cli_id,
                    tool,
                    input: &input,
                    options: &options,
                    mode: mode.as_deref(),
                },
                permissions::Scope {
                    session_id: &session_id,
                    servers: &servers,
                    cwd: &cwd,
                },
            )
        };
        match asked {
            Err(error) => {
                let _ = cli.send_raw(&control_error(&cli_id, &error)).await;
            }
            Ok(Asked::Approved(result)) => {
                let result = permissions::sdk_result(result, tool_use_id.as_ref());
                let _ = cli.send_raw(&control_success(&cli_id, result)).await;
            }
            Ok(Asked::Denied {
                result, timeline, ..
            }) => {
                // Denied at once: nothing awaits it, so it is withdrawn here.
                self.st().permissions.withdraw(&cli_id);
                if let Some(row) = timeline {
                    self.update(row).await;
                }
                let result = permissions::sdk_result(result, tool_use_id.as_ref());
                let _ = cli.send_raw(&control_success(&cli_id, result)).await;
            }
            Ok(Asked::Prompt { method, params, .. }) => {
                // The reply, and any mode switch it makes, wait on the CLI's own reader, which is
                // the task that handed us this ask.
                let (inner, cli) = (self.clone(), cli.clone());
                tokio::spawn(async move {
                    inner
                        .prompt_permission(&cli, cli_id, method, params, tool_use_id)
                        .await;
                });
            }
        }
    }

    /// Shows an ask to the runtime and answers the CLI with its reply. A reply that cannot be
    /// delivered shows the ask again, and the ask stays pending until one can be.
    async fn prompt_permission(
        self: &Arc<Self>,
        cli: &Arc<Conn>,
        cli_id: String,
        mut method: &'static str,
        mut params: Value,
        tool_use_id: Option<Value>,
    ) {
        loop {
            let Ok(acp) = self.acp() else { return };
            let Ok((acp_id, reply)) = acp.send_request_with_id(method, params).await else {
                return;
            };
            self.st().permissions.sent(&cli_id, acp_id);
            self.publish().await;
            let reply = reply.await.ok();
            let answer = {
                let mut st = self.st();
                let cwd = st
                    .session
                    .as_ref()
                    .map(|s| s.cwd.clone())
                    .unwrap_or_default();
                st.permissions.answer(&cli_id, reply.as_ref(), &cwd)
            };
            // Withdrawn while it was shown: the CLI has moved on.
            let Some(answer) = answer else { return };
            if answer.outcome.get("error").is_some() {
                let Some(again) = self.st().permissions.reprompt(&cli_id) else {
                    return;
                };
                (method, params) = again;
                continue;
            }
            if let Some(mode) = answer.outcome["mode"].as_str()
                && let Err(e) = self.apply_mode(mode).await
            {
                tracing::debug!("claude plan approval mode: {e}");
            }
            if let Some(row) = answer.timeline {
                self.update(row).await;
            }
            self.publish().await;
            let result =
                permissions::sdk_result(answer.outcome["result"].clone(), tool_use_id.as_ref());
            let _ = cli.send_raw(&control_success(&cli_id, result)).await;
            return;
        }
    }

    /// One stream-json line from the CLI, in order.
    async fn on_message(self: &Arc<Self>, cli: &Arc<Conn>, msg: Value) {
        match msg["type"].as_str().unwrap_or_default() {
            "control_response" => {
                let r = &msg["response"];
                let tx = r["request_id"]
                    .as_str()
                    .and_then(|id| self.st().controls.remove(id));
                if let Some(tx) = tx {
                    let _ = tx.send(if r["subtype"] == "success" {
                        Ok(r["response"].clone())
                    } else {
                        Err(r["error"]
                            .as_str()
                            .unwrap_or("Claude refused the request")
                            .into())
                    });
                }
                return;
            }
            "control_request" => return self.on_control_request(cli, msg).await,
            "control_cancel_request" => {
                let id = msg["request_id"].as_str().unwrap_or_default().to_string();
                let withdrawn = self.st().permissions.withdraw(&id);
                if let Some(acp_id) = withdrawn {
                    let _ = cli
                        .send_raw(&control_error(&id, permissions::ABORTED))
                        .await;
                    if let Ok(acp) = self.acp() {
                        let _ = acp
                            .notify("$/cancel_request", json!({"requestId": acp_id}))
                            .await;
                    }
                    self.publish().await;
                }
                return;
            }
            _ => {}
        }
        let (system, subtype) = (
            msg["type"] == "system",
            msg["subtype"].as_str().unwrap_or_default(),
        );
        // A mode Claude Code reports on its own, such as entering plan mode (`observePermissionMode`).
        if system
            && subtype == "status"
            && let Some(mode) = msg["permissionMode"]
                .as_str()
                .filter(|m| MODES.iter().any(|(id, ..)| id == m))
        {
            let changed = {
                let mut st = self.st();
                st.permissions.observe_mode(mode);
                match st.session.as_mut() {
                    Some(s) if s.mode != mode => {
                        s.mode = mode.into();
                        true
                    }
                    _ => false,
                }
            };
            if changed {
                self.update(json!({"sessionUpdate": "current_mode_update", "currentModeId": mode}))
                    .await;
                self.publish_resume_metadata().await;
            }
        }
        if system && subtype == "session_state_changed" {
            if msg["state"] == "idle" {
                let prompt = {
                    let mut st = self.st();
                    st.in_turn = false;
                    st.drain = false;
                    // The safety net for a prompt whose turn Claude merged into another.
                    let outcome = if st.cancelled {
                        "cancelled"
                    } else {
                        "end_turn"
                    };
                    st.prompt.take().map(|tx| (tx, outcome))
                };
                self.end_autonomous("completed").await;
                self.publish().await;
                if let Some((tx, outcome)) = prompt {
                    let _ = tx.send(Ok(json!({"stopReason": outcome})));
                }
            }
            return;
        }
        // A background child's frames belong to no turn of the main conversation.
        let started = (system && subtype == "init")
            || (children::sidechain_parent(&msg).is_none()
                && (msg["type"] == "assistant" || msg["type"] == "stream_event"));
        let autonomous = {
            let mut st = self.st();
            if system && subtype == "init" {
                st.drain = false;
            }
            let mut spawned = None;
            if started && !st.drain {
                st.in_turn = true;
                st.timeline.begin_turn();
                if st.prompt.is_none() && st.autonomous.is_none() {
                    st.turn_seq += 1;
                    let id = format!("autonomous-{}", st.turn_seq);
                    st.autonomous = Some(id.clone());
                    st.metrics.begin_turn();
                    spawned = Some(id);
                }
            }
            spawned
        };
        if let Some(id) = autonomous {
            self.update(
                json!({"sessionUpdate": "async_task_spawned", "asyncTaskId": id,
                "name": "Claude is working", "taskType": "turn", "showInTranscript": false}),
            )
            .await;
            self.publish().await;
        }
        // Runtime safety first, then the inventory it describes, then the timeline.
        let (input, cards, updates) = {
            let mut st = self.st();
            let input = st.labels.input(&msg);
            let cwd = st
                .session
                .as_ref()
                .map(|s| s.cwd.clone())
                .unwrap_or_default();
            if msg["type"] == "assistant" && msg["parent_tool_use_id"].is_null() {
                for b in msg["message"]["content"].as_array().into_iter().flatten() {
                    if b["type"] == "tool_use"
                        && let Some(id) = b["id"].as_str()
                    {
                        let name = b["name"].as_str().unwrap_or_default().to_string();
                        let command = b["input"]["command"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string();
                        st.tool_commands.insert(id.into(), (name, command));
                    }
                }
            }
            if system
                && subtype == "task_started"
                && let (Some(task), Some(tool)) =
                    (msg["task_id"].as_str(), msg["tool_use_id"].as_str())
            {
                st.task_tools.insert(task.into(), tool.into());
            }
            let tasks_changed = system && subtype == "background_tasks_changed";
            if tasks_changed {
                let mut next = vec![];
                for t in msg["tasks"].as_array().into_iter().flatten() {
                    let kind = t["task_type"].as_str().unwrap_or_default();
                    let Some(id) = t["task_id"].as_str() else {
                        continue;
                    };
                    if kind == "local_agent" || kind == "local_workflow" {
                        continue;
                    }
                    let tool = st
                        .task_tools
                        .get(id)
                        .and_then(|tool| st.tool_commands.get(tool))
                        .cloned();
                    let started_at = st
                        .tasks
                        .iter()
                        .find(|p| p["id"] == id)
                        .and_then(|p| p["startedAt"].as_i64())
                        .unwrap_or_else(now_ms);
                    let monitor = tool.as_ref().is_some_and(|(name, _)| name == "Monitor");
                    let mut task = json!({
                        "id": id,
                        "kind": if monitor { "monitor" } else if kind == "local_bash" { "shell" } else { "other" },
                        "startedAt": started_at,
                        "canStop": kind == "local_bash",
                        "safetyId": st.labels.label(id),
                    });
                    if let Some(d) = t["description"].as_str() {
                        task["description"] = json!(d);
                    }
                    if let Some((_, c)) = tool.filter(|(_, c)| !c.is_empty()) {
                        task["command"] = json!(c);
                    }
                    next.push(task);
                }
                st.tasks = next;
            }
            let cards = st.children.observe(&msg, now_ms());
            let cards: Vec<_> = cards
                .into_iter()
                .map(|card| st.timeline.child_card(card))
                .collect();
            if system && subtype == "init" {
                // The catalog's window for the model seeds the first turn's usage; the catalog
                // is not ported yet, so the seed is absent and the first result sets it.
                st.metrics
                    .observe_init(msg["model"].as_str().unwrap_or_default(), None);
            }
            // An interrupted turn's late output stays out of the timeline.
            let timeline = if st.drain {
                vec![]
            } else {
                st.timeline.updates(&msg, &cwd)
            };
            // The worker drops a canceled turn's late messages before they reach its usage, so
            // they do not count either.
            let configured = st.session.as_ref().and_then(|s| s.model.clone());
            let usage = if st.drain {
                vec![]
            } else {
                st.metrics
                    .updates(&msg, configured.as_deref())
                    .unwrap_or_else(|e| {
                        tracing::warn!("claude usage: {e}");
                        vec![]
                    })
            };
            // A stream event's usage comes before its rows; other messages' comes after (agent.ts).
            let updates: Vec<Value> = if msg["type"] == "stream_event" {
                usage.into_iter().chain(timeline).collect()
            } else {
                timeline.into_iter().chain(usage).collect()
            };
            (input, cards, updates)
        };
        if let Some(input) = input {
            self.frame(input).await;
        }
        self.publish().await;
        for update in cards.into_iter().chain(updates) {
            self.update(update).await;
        }
        if msg["type"] == "result" {
            self.on_result(&msg).await;
        }
    }

    async fn end_autonomous(&self, state: &str) {
        let id = self.st().autonomous.take();
        if let Some(id) = id {
            self.publish().await;
            self.update(json!({"sessionUpdate": "async_task_state_update", "asyncTaskId": id, "state": state}))
                .await;
        }
    }

    async fn on_result(&self, msg: &Value) {
        let failed =
            msg["is_error"] == true || msg["subtype"].as_str().is_some_and(|s| s != "success");
        let (prompt, outcome) = {
            let mut st = self.st();
            st.in_turn = false;
            st.timeline.end_turn();
            let status = if failed { "failed" } else { "completed" };
            st.children.finish_all(status, now_ms());
            if failed && st.prompt.is_some() && st.autonomous.is_none() && !st.drain {
                st.children.cancel_foreground(now_ms());
            }
            if std::mem::take(&mut st.drain) {
                (None, None)
            } else if st.autonomous.is_some() {
                // A prompt sent during Claude's own turn runs after it.
                (None, Some(Ok(Value::Null)))
            } else {
                let kind = st.timeline.error_kind.take();
                let outcome = if st.cancelled {
                    Ok(json!({"stopReason": "cancelled"}))
                } else if failed {
                    let message = msg["result"]
                        .as_str()
                        .filter(|r| !r.is_empty())
                        .map(String::from)
                        .or_else(|| {
                            msg["errors"].as_array().map(|e| {
                                e.iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                        })
                        .unwrap_or_else(|| "Claude turn failed".into());
                    Err(turn_error(message, kind))
                } else {
                    Ok(json!({"stopReason": "end_turn"}))
                };
                (st.prompt.take(), Some(outcome))
            }
        };
        if prompt.is_none() && outcome.is_some() {
            self.end_autonomous(if failed { "failed" } else { "completed" })
                .await;
        }
        // Send the complete inventory before Rust is free to release the runtime.
        self.publish().await;
        if let (Some(tx), Some(outcome)) = (prompt, outcome) {
            let _ = tx.send(outcome);
        }
    }

    async fn close(&self) {
        self.st().closed = true;
        let cli = self.cli.lock().await.take();
        if let Some(cli) = cli {
            cli.kill().await;
        }
    }
}

fn control_success(request_id: &str, response: Value) -> Value {
    json!({"type": "control_response", "response": {"subtype": "success", "request_id": request_id, "response": response}})
}

/// `mcpServerNames` in agent.ts: the configured servers, and the built-in Paseo server.
fn mcp_server_names(s: &Session) -> Vec<String> {
    let mut names: Vec<String> = s.mcp.iter().map(|(name, _)| name.clone()).collect();
    if s.paseo.is_some() {
        names.push("paseo".into());
    }
    names
}

fn control_error(request_id: &str, error: &str) -> Value {
    json!({"type": "control_response", "response": {"subtype": "error", "request_id": request_id, "error": error}})
}

/// The runtime's requests.
struct AcpSide(Arc<Inner>);

#[async_trait]
impl Handler for AcpSide {
    async fn notification(&self, _conn: &Arc<Conn>, method: &str, _params: Value) {
        if method == "session/cancel" {
            self.0.cancel().await;
        }
    }

    async fn request(
        &self,
        _conn: &Arc<Conn>,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        let i = &self.0;
        match method {
            "initialize" => {
                return Ok(json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "agentCapabilities": {
                        "loadSession": true,
                        "mcpCapabilities": {"http": true},
                        "promptCapabilities": {"image": true},
                    },
                    "_meta": {"paseo": {"claudeSdkWorker": 1, "claudeNative": 1}, "steering": {"supported": true}},
                }));
            }
            "session/new" => return i.open(&params, false).await,
            "session/load" => return i.open(&params, true).await,
            _ => {}
        }
        if i.st().closed || params["sessionId"] != i.session_id().as_str() {
            return Err(RpcError::internal("Unknown Claude session"));
        }
        match method {
            "session/prompt" => i.prompt(&params).await,
            "session/cancel" => {
                i.cancel().await;
                Ok(json!({}))
            }
            STEER_METHOD => i.steer(&params).await,
            "_session/async_task/stop" => i.stop_task(&params).await,
            "session/set_mode" => i.set_mode(&params).await,
            "session/set_model" => i.set_model(&params).await,
            "session/set_config_option" => i.set_option(&params).await,
            _ => Err(RpcError::internal("Unsupported Claude worker method")),
        }
    }

    async fn closed(&self, _conn: &Arc<Conn>) {
        self.0.close().await;
    }
}

/// One CLI process's output.
struct CliSide {
    inner: Arc<Inner>,
    generation: u64,
}

impl CliSide {
    fn current(&self) -> bool {
        self.inner.st().generation == self.generation
    }
}

#[async_trait]
impl Handler for CliSide {
    async fn notification(&self, _conn: &Arc<Conn>, _method: &str, _params: Value) {}

    async fn request(
        &self,
        _conn: &Arc<Conn>,
        method: &str,
        _params: Value,
    ) -> Result<Value, RpcError> {
        Err(RpcError::method_not_found(method))
    }

    async fn message(&self, conn: &Arc<Conn>, msg: Value) {
        if self.current() {
            self.inner.on_message(conn, msg).await;
        }
    }

    async fn closed(&self, _conn: &Arc<Conn>) {
        if self.current() {
            self.inner.exited().await;
        }
    }
}
