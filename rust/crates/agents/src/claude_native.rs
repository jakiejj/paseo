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
mod children;
mod events;
mod history;
mod launch;
mod mcp;
mod metrics;
mod permissions;
mod rewind;
mod timeline;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

use crate::acp::{Conn, Handler, Launch, PROTOCOL_VERSION, RpcError, STEER_METHOD};

/// How long a control request may take before the transport gives up on it.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a cancel waits for the CLI to acknowledge the interrupt.
const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(5);
/// The Stop hook's callback id in `initialize`.
const STOP_HOOK: &str = "hook_0";
/// The append the worker launches with: RS sends the system prompt itself.
const APPEND_SYSTEM_PROMPT: &str = "";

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
    let inner = Arc::new(Inner {
        launch: launch.clone(),
        acp: OnceLock::new(),
        cli: tokio::sync::Mutex::new(None),
        st: Mutex::new(St::default()),
    });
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
    /// `can_use_tool` requests awaiting the runtime, by CLI request id.
    permissions: HashMap<String, (u64, Arc<permissions::Permission>)>,
    /// Our control requests awaiting the CLI.
    controls: HashMap<String, oneshot::Sender<Result<Value, String>>>,
    control_seq: u64,
    /// Background tasks with their real fields, by task id, in CLI order.
    tasks: Vec<Value>,
    task_tools: HashMap<String, String>,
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
    mcp: Value,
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

fn append_hash() -> String {
    format!("{:x}", Sha256::digest(APPEND_SYSTEM_PROMPT.as_bytes()))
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

fn turn_error(message: impl Into<String>, kind: Option<String>) -> RpcError {
    RpcError {
        code: -32000,
        message: message.into(),
        data: kind.map(|k| json!({"errorKind": k})),
    }
}

/// The worker's `pairs`: `[{name, value}]` to an object.
fn pairs(v: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for p in v.as_array().into_iter().flatten() {
        if let (Some(n), Some(val)) = (p["name"].as_str(), p["value"].as_str()) {
            out.insert(n.into(), json!(val));
        }
    }
    Value::Object(out)
}

/// The session's MCP servers as `--mcp-config` names them. The Paseo server
/// goes as plain HTTP: an in-process SDK server needs the TypeScript SDK.
fn mcp_config(servers: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for s in servers.as_array().into_iter().flatten() {
        let Some(name) = s["name"].as_str() else {
            continue;
        };
        let server = if s["type"] == "http" {
            json!({"type": "http", "url": s["url"], "headers": pairs(&s["headers"])})
        } else {
            json!({"type": "stdio", "command": s["command"], "args": s.get("args").cloned().unwrap_or(json!([])), "env": pairs(&s["env"])})
        };
        out.insert(name.into(), server);
    }
    Value::Object(out)
}

impl Inner {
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
            && !st.in_turn;
        json!({
            "sessionUpdate": "paseo_background_tasks",
            "tasks": st.tasks,
            "subagents": [],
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
                json!({"sessionId": s.id, "appendHash": append_hash()})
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
                && receipt["appendHash"] == append_hash().as_str());
        let session = Session {
            id: id.clone(),
            cwd: cwd.into(),
            mcp: mcp_config(&params["mcpServers"]),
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
        let response = {
            let mut st = self.st();
            if st.session.is_some() {
                return Err(RpcError::internal("Claude session already open"));
            }
            let modes: Vec<_> = MODES
                .iter()
                .map(|(id, name, description)| json!({"id": id, "name": name, "description": description}))
                .collect();
            let models: Vec<_> = ["default", "opus", "sonnet", "haiku"]
                .iter()
                .map(|m| json!({"modelId": m, "name": m}))
                .collect();
            let current_model = session.model.clone().unwrap_or_else(|| "default".into());
            let current_mode = session.mode.clone();
            st.session = Some(session);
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

    /// The CLI's arguments for this session, after the launch's own.
    fn args(s: &Session) -> Vec<String> {
        let mut args: Vec<String> = [
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format",
            "stream-json",
        ]
        .map(String::from)
        .into();
        match s.effort.as_str() {
            "default" => {}
            "off" => args.push("--thinking=disabled".into()),
            effort => args.extend([
                "--thinking=adaptive".into(),
                "--thinking-display=summarized".into(),
                format!("--effort={effort}"),
            ]),
        }
        if let Some(m) = &s.model {
            args.push(format!("--model={m}"));
        }
        args.push("--permission-prompt-tool=stdio".into());
        if s.resume {
            args.push(format!("--resume={}", s.id));
        }
        if s.mcp.as_object().is_some_and(|m| !m.is_empty()) {
            args.push("--mcp-config".into());
            args.push(json!({"mcpServers": s.mcp}).to_string());
        }
        args.push("--setting-sources=user,project,local".into());
        args.push(format!("--permission-mode={}", s.mode));
        args.push("--allow-dangerously-skip-permissions".into());
        args.push("--include-partial-messages".into());
        if !s.resume {
            args.push(format!("--session-id={}", s.id));
        }
        args
    }

    /// The running CLI, launching it (again) when needed.
    async fn cli(self: &Arc<Self>) -> Result<Arc<Conn>, RpcError> {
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
        let (launch, cwd, generation, keep_snapshot) = {
            let mut st = self.st();
            let s = st
                .session
                .as_mut()
                .ok_or_else(|| RpcError::internal("No open Claude session"))?;
            s.relaunch = false;
            let mut launch = self.launch.clone();
            launch.args.extend(Self::args(s));
            launch.env.extend(
                [
                    ("CLAUDE_CODE_ENTRYPOINT", "sdk-ts"),
                    // Its "idle" closes an autonomous turn, as in TypeScript.
                    ("CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS", "1"),
                    ("CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING", "true"),
                ]
                .map(|(k, v)| (k.to_string(), v.to_string())),
            );
            let cwd = PathBuf::from(&s.cwd);
            let keep = s.keep_snapshot;
            st.generation += 1;
            (launch, cwd, st.generation, keep)
        };
        let handler = Arc::new(CliSide {
            inner: self.clone(),
            generation,
        });
        let cli = Conn::spawn_process(&launch, &cwd, handler)
            .map_err(|e| RpcError::internal(format!("{e:#}")))?;
        {
            let mut st = self.st();
            st.labels.clear();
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
        let mut init = json!({
            "subtype": "initialize",
            "hooks": {"Stop": [{"hookCallbackIds": [STOP_HOOK]}]},
            "appendSystemPrompt": APPEND_SYSTEM_PROMPT,
            "forwardSubagentText": true,
            "perTaskStopAffordance": true,
        });
        if !keep_snapshot {
            init["systemPromptSnapshot"] = json!(false);
        }
        let response = match self.control(&cli, init, CONTROL_TIMEOUT).await {
            Ok(r) => r,
            Err(e) => {
                cli.kill().await;
                return Err(e);
            }
        };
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
        for b in blocks {
            match b["type"].as_str() {
                Some("text") => content
                    .push(json!({"type": "text", "text": b["text"].as_str().ok_or_else(invalid)?})),
                Some("image") => content.push(json!({"type": "image", "source": {
                    "type": "base64", "media_type": b["mimeType"], "data": b["data"]}})),
                _ => return Err(invalid()),
            }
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
            st.cancelled = false;
            st.timeline.error_kind = None;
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
        let (prompt, permissions, autonomous) = {
            let mut st = self.st();
            st.cancelled = true;
            if st.in_turn || st.prompt.is_some() || st.autonomous.is_some() {
                st.drain = true;
            }
            st.in_turn = false;
            let permissions: Vec<_> = st.permissions.drain().collect();
            (st.prompt.take(), permissions, st.autonomous.take())
        };
        let cli = self.cli.lock().await.clone().filter(|c| !c.is_closed());
        if let Some(cli) = &cli {
            for (request_id, (_, p)) in &permissions {
                let _ = cli
                    .send_raw(&control_success(request_id, p.cancelled()))
                    .await;
            }
        }
        if let Ok(acp) = self.acp() {
            for (_, (acp_id, _)) in &permissions {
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
        self.live_control(json!({"subtype": "set_permission_mode", "mode": mode}))
            .await?;
        if let Some(s) = self.st().session.as_mut() {
            s.mode = mode.clone();
        }
        self.update(json!({"sessionUpdate": "current_mode_update", "currentModeId": mode}))
            .await;
        self.publish_resume_metadata().await;
        Ok(json!({}))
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
            st.permissions.clear();
            st.tasks.clear();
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

    async fn on_control_request(self: &Arc<Self>, cli: &Arc<Conn>, msg: Value) {
        let request_id = msg["request_id"].as_str().unwrap_or_default().to_string();
        let request = &msg["request"];
        match request["subtype"].as_str().unwrap_or_default() {
            "can_use_tool" => {
                let permission = permissions::Permission::new(&self.session_id(), request);
                let permission = match permission {
                    Ok(p) => Arc::new(p),
                    Err(e) => {
                        let _ = cli
                            .send_raw(&control_success(&request_id, json!({"behavior": "deny", "message": e, "toolUseID": request["tool_use_id"]})))
                            .await;
                        return;
                    }
                };
                let Ok(acp) = self.acp() else { return };
                let Ok((acp_id, reply)) = acp
                    .send_request_with_id(permission.method, permission.params.clone())
                    .await
                else {
                    return;
                };
                self.st()
                    .permissions
                    .insert(request_id.clone(), (acp_id, permission.clone()));
                self.publish().await;
                let (inner, cli) = (self.clone(), cli.clone());
                tokio::spawn(async move {
                    let result = reply.await;
                    let pending = inner.st().permissions.remove(&request_id);
                    if pending.is_none() {
                        return;
                    }
                    inner.publish().await;
                    let _ = cli
                        .send_raw(&control_success(&request_id, permission.answer(&result)))
                        .await;
                });
            }
            "hook_callback" => {
                if request["callback_id"] == STOP_HOOK
                    && request["input"]["hook_event_name"] == "Stop"
                {
                    let input = self.st().labels.stop(&request["input"]);
                    self.frame(input).await;
                }
                let _ = cli.send_raw(&control_success(&request_id, json!({}))).await;
            }
            other => {
                let error = json!({"type": "control_response", "response": {
                    "subtype": "error", "request_id": request_id,
                    "error": format!("Paseo does not handle {other}"),
                }});
                let _ = cli.send_raw(&error).await;
            }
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
                let withdrawn = msg["request_id"]
                    .as_str()
                    .and_then(|id| self.st().permissions.remove(id));
                if let Some((acp_id, _)) = withdrawn {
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
        let started = (system && subtype == "init")
            || msg["type"] == "assistant"
            || msg["type"] == "stream_event";
        let autonomous = {
            let mut st = self.st();
            if system && subtype == "init" {
                st.drain = false;
            }
            let mut spawned = None;
            if started && !st.drain {
                st.in_turn = true;
                if st.prompt.is_none() && st.autonomous.is_none() {
                    st.turn_seq += 1;
                    let id = format!("autonomous-{}", st.turn_seq);
                    st.autonomous = Some(id.clone());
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
        let (input, updates, tasks_changed) = {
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
            // An interrupted turn's late output stays out of the timeline.
            let updates = if st.drain {
                vec![]
            } else {
                st.timeline.updates(&msg, &cwd)
            };
            (input, updates, tasks_changed)
        };
        if let Some(input) = input {
            self.frame(input).await;
        }
        if tasks_changed {
            self.publish().await;
        }
        for update in updates {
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
