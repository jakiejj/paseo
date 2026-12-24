//! The native Claude transport (the default for Claude): drives the
//! `claude` CLI over its stream-json protocol, the one the Claude Agent SDK
//! speaks (`--input-format stream-json --output-format stream-json`, control
//! requests for initialize, `can_use_tool`, hooks, interrupt and settings), and
//! presents it to the runtime as an ACP agent that also sends
//! `paseo_claude_runtime_safety` frames and `paseo_background_tasks` inventories.
//!
//! Its behavior is ported from `claude/agent.ts` and from the TypeScript worker that ran
//! it for Paseo RS before. The worker's files (`rs-*.ts` beside agent.ts) are deleted;
//! comments that name one refer to its last version in the repository history.
//!
//! The CLI starts with the session's first prompt or setting, so a
//! catalog probe starts no Claude process. This file opens the session, serves the
//! runtime's requests and changes settings; `turns.rs` runs the turns and the process.

mod catalog;
pub mod children;
mod events;
pub mod history;
pub(crate) mod js;
mod launch;
mod load;
mod mcp;
mod metrics;
pub(crate) mod notification;
mod partial_json;
pub(crate) mod permissions;
mod presentation;
mod rewind;
mod runs;
mod timeline;
#[allow(dead_code)]
mod tool_detail;
mod tool_mapper;
mod turn_text;
mod turns;
mod worker_events;

#[cfg(test)]
mod ask_tests;
#[cfg(test)]
mod order_tests;
#[cfg(test)]
mod parity_tests;

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use crate::safety::Decisions;
use paseo_provider::acp::{Conn, Handler, Launch, PROTOCOL_VERSION, RpcError, STEER_METHOD};
use permissions::Asked;
use turns::{Arrived, Out, Reply, Turns};
use worker_events::{Event, WorkerEvents};

/// The callback ids in `initialize`, numbered as the SDK numbers them: the hooks
/// that name a subagent's effort (`buildSubagentEffortHooks`), then Stop.
const EFFORT_HOOKS: [&str; 3] = ["hook_0", "hook_1", "hook_2"];
const STOP_HOOK: &str = "hook_3";

/// The pause before a plan whose mode change failed is shown again. A tool policy can approve
/// it at once each time, so this keeps the two from spinning.
const ASK_AGAIN: std::time::Duration = std::time::Duration::from_secs(1);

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

/// Start the transport and return the runtime's end of the ACP pair.
pub fn spawn(launch: &Launch, _cwd: &Path, client: Arc<dyn Handler>) -> anyhow::Result<Arc<Conn>> {
    let inner = Inner::new(launch);
    let (ours, agent) = Conn::in_process_as(client, Arc::new(AcpSide(inner.clone())), None, true);
    let _ = inner.client.set(Arc::downgrade(&ours));
    let _ = inner.acp.set(agent);
    Ok(ours)
}

struct Inner {
    launch: Launch,
    /// Claude's model catalog for this transport (`catalog.rs`).
    catalog: catalog::Catalog,
    /// The first turn asks once for an outdated catalog (`refreshCatalog` in rs-worker.ts).
    catalog_refresh_requested: std::sync::atomic::AtomicBool,
    /// The agent end of the ACP pair: to the runtime.
    acp: OnceLock<Arc<Conn>>,
    /// The runtime's end, which reports the CLI's pid.
    client: OnceLock<Weak<Conn>>,
    /// The ids of the requests that arrived and have not begun, in order ([`Arrived`]).
    arriving: watch::Sender<VecDeque<Value>>,
    st: Mutex<St>,
}

/// The session's state. Each area owns its field; `turns` holds the rest of
/// `ClaudeAgentSession`. Change it in one step at a time, through [`Inner::with`].
#[derive(Default)]
struct St {
    /// The runtime's queue. None before the session opens and after it closed.
    out: Option<mpsc::UnboundedSender<Out>>,
    session: Option<Session>,
    turns: Turns,
    events: WorkerEvents,
    /// What may be stopped (runtime-safety.ts).
    decisions: Decisions,
    labels: events::Labels,
    timeline: timeline::Timeline,
    /// Context usage and session metrics (`usage_update`, `paseo_session_metrics`).
    metrics: metrics::Usage,
    /// What Claude asks the user, and what it may do without asking.
    permissions: permissions::Ledger,
    /// Where each pending ask came from, by its Paseo request id.
    asks: HashMap<String, AskSource>,
    children: children::Children,
    /// Numbers CLI processes; a late exit of a replaced one is ignored.
    generation: u64,
    /// Our control requests awaiting the CLI, with the process they went to.
    controls: HashMap<String, (u64, oneshot::Sender<Result<Value, String>>)>,
    control_seq: u64,
    config_dir: String,
    closed: bool,
}

/// The control request a pending ask answers. An ask ends with the process that sent it
/// ([`St::withdraw_asks`]).
struct AskSource {
    generation: u64,
    cli_id: String,
    tool_use_id: Option<Value>,
    /// Claude refused the mode of an approval before, and the user was asked again.
    mode_refused: bool,
}

struct Session {
    /// The runtime's id for the session.
    id: String,
    /// `claudeSessionId`: the conversation, once Claude reported it.
    claude_id: Option<String>,
    /// `pendingFreshSessionId`: the id the next launch starts a conversation with.
    fresh_id: Option<String>,
    cwd: String,
    /// The external MCP servers, in request order.
    mcp: Vec<launch::Server>,
    /// The builtin Paseo server, served in process (`mcp.rs`).
    paseo: Option<Arc<mcp::PaseoServer>>,
    mode: String,
    /// A stored mode Claude does not have fails the launch, not the resume.
    invalid_mode: Option<String>,
    /// The model, thinking level and fast mode (`catalog::OptionState`).
    opts: catalog::OptionState,
    /// `queryRestartNeeded`: the next launch replaces the running process.
    restart_needed: bool,
    /// The receipt of Claude Code's recorded system prompt (`promptSnapshot`).
    prompt_snapshot: Option<Value>,
    /// The session config the handle's metadata keeps.
    config: Map<String, Value>,
    /// `persistence`: the metadata as last built. None after a change.
    persisted: Option<Value>,
}

impl Session {
    /// Sets one config key. `None` is JavaScript's `undefined`.
    fn set_config(&mut self, key: &str, value: Option<Value>) {
        match value {
            Some(value) => self.config.insert(key.into(), value),
            None => self.config.remove(key),
        };
    }

    /// The config keeps the model and thinking level the options hold.
    fn sync_model_config(&mut self) {
        self.set_config("model", self.opts.model.as_ref().map(|m| json!(m)));
        self.set_config(
            "thinkingOptionId",
            self.opts.thinking.as_ref().map(|t| json!(t)),
        );
    }

    /// Port of `currentResumeMetadata` (rs-worker.ts) and `describePersistence` (agent.ts).
    ///
    /// TypeScript compares the metadata as text. Here it is compared as a value, because the
    /// runtime does not keep the key order.
    fn resume_metadata(&mut self) -> Value {
        let Some(claude_id) = self.claude_id.as_deref().filter(|id| *id == self.id) else {
            return json!({});
        };
        if let Some(metadata) = &self.persisted {
            return metadata.clone();
        }
        let mut fields = self.config.clone();
        if let Some(r) = self
            .prompt_snapshot
            .as_ref()
            .filter(|r| r["sessionId"] == claude_id)
        {
            let mut receipt = json!({"sessionId": r["sessionId"]});
            match r.get("appendHash") {
                Some(hash) => receipt["appendHash"] = hash.clone(),
                None => receipt["detached"] = json!(true),
            }
            fields.insert("claudePromptSnapshot".into(), receipt);
        }
        self.persisted.insert(Value::Object(fields)).clone()
    }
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

fn is_mode(mode: &str) -> bool {
    MODES.iter().any(|(id, ..)| *id == mode)
}

/// `assertValidClaudeMode`'s error (agent.ts).
fn invalid_mode(mode: &str) -> String {
    let valid = MODES.map(|(id, ..)| id).join(", ");
    format!("Invalid mode '{mode}' for Claude provider. Valid modes: {valid}")
}

/// `kind` alone says why Claude cannot run turns ([`RpcError::unavailable`]). The TypeScript
/// worker answered every failure with -32000, ACP's `authRequired`, so any of them looked like a
/// signed-out account.
fn turn_error(message: impl Into<String>, kind: Option<String>) -> RpcError {
    RpcError {
        code: -32603,
        message: message.into(),
        data: kind.map(|k| json!({"errorKind": k})),
    }
}

impl Inner {
    fn new(launch: &Launch) -> Arc<Self> {
        Arc::new(Self {
            launch: launch.clone(),
            catalog: catalog::Catalog::new(launch),
            catalog_refresh_requested: std::sync::atomic::AtomicBool::new(false),
            acp: OnceLock::new(),
            client: OnceLock::new(),
            arriving: watch::Sender::new(VecDeque::new()),
            st: Mutex::new({
                let mut st = St {
                    config_dir: turns::config_dir(&launch.env),
                    ..St::default()
                };
                st.timeline.set_home_from_env(&launch.env);
                st
            }),
        })
    }

    fn st(&self) -> std::sync::MutexGuard<'_, St> {
        paseo_core::lock(&self.st)
    }

    fn session_id(&self) -> String {
        self.st()
            .session
            .as_ref()
            .map(|s| s.id.clone())
            .unwrap_or_default()
    }

    async fn open(self: &Arc<Self>, params: &Value, resuming: bool) -> Result<Value, RpcError> {
        let invalid = || turn_error("Invalid Claude request parameters", None);
        let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(String::from);
        if self.st().session.is_some() {
            return Err(turn_error("Claude session already open", None));
        }
        let cwd = text(&params["cwd"]).ok_or_else(invalid)?;
        let id = if resuming {
            text(&params["sessionId"]).ok_or_else(invalid)?
        } else {
            random_uuid()
        };
        let empty = json!({});
        let meta = match &params["_meta"]["paseo"]["resumeMetadata"] {
            meta @ Value::Object(_) if resuming => meta,
            _ => &empty,
        };
        // The runtime sends these on every open, so they stay out of what it stores.
        let stored: Map<_, _> = meta
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(k, _)| !["provider", "cwd", "mcpServers"].contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut config = stored.clone();
        for key in [
            "claudePromptSnapshot",
            "providerOptions",
            "pluginAppendSystemPrompt",
        ] {
            config.remove(key);
        }
        let receipt = Some(&meta["claudePromptSnapshot"])
            .filter(|r| {
                r["sessionId"] == id.as_str()
                    && (r["appendHash"].is_string() || r["detached"] == true)
            })
            .cloned();
        let mode = meta["modeId"].as_str().filter(|m| !m.is_empty());
        // Only a catalog probe (`session/new` without `_meta.paseo`) discovers models. A session
        // opens with the saved catalog (`isCatalogProbe` in rs-worker.ts).
        let probe = !resuming && params["_meta"]["paseo"].is_null();
        self.catalog
            .open(probe)
            .await
            .map_err(|e| turn_error(e, None))?;
        let independent = self.catalog.supports_independent_ultracode().await;
        let mut session = Session {
            id: id.clone(),
            claude_id: resuming.then(|| id.clone()),
            fresh_id: (!resuming).then(|| id.clone()),
            cwd: cwd.clone(),
            mcp: launch::external_servers(&params["mcpServers"]),
            paseo: mcp::builtin_endpoint(&params["mcpServers"])
                .map(mcp::PaseoServer::new)
                .transpose()
                .map_err(|e| turn_error(format!("{e:#}"), None))?
                .map(Arc::new),
            mode: mode.filter(|m| is_mode(m)).unwrap_or("default").into(),
            invalid_mode: mode.filter(|m| !is_mode(m)).map(String::from),
            opts: catalog::OptionState::open(
                text(&meta["model"]),
                text(&meta["thinkingOptionId"]),
                independent,
            ),
            restart_needed: false,
            prompt_snapshot: receipt,
            config,
            persisted: None,
        };
        if resuming {
            // The handle as it was stored, until something changes it.
            session.persisted = Some(Value::Object(stored));
        }
        {
            let mut st = self.st();
            if st.session.is_some() {
                return Err(turn_error("Claude session already open", None));
            }
            st.permissions.observe_mode(&session.mode);
            st.metrics
                .configure_model(self.catalog.context_window(session.opts.model.as_deref()));
            st.session = Some(session);
        }
        self.start_writer();
        if resuming {
            // The runtime keeps its own copy of the conversation, except for one it imports.
            let conversation = params["_meta"]["paseo"]["replay"] != false;
            if let Err(e) = self.load_history(&cwd, &id, conversation).await {
                tracing::warn!(target: "paseo_agents::claude_native", "reading Claude history: {e}");
                // The next `session/load` tries again.
                self.st().session = None;
                return Err(turn_error(e.to_string(), None));
            }
        }
        let catalog_models = self.catalog.available_models();
        let config_options = self.config_options().await;
        let mut st = self.st();
        let modes: Vec<_> = MODES
            .iter()
            .map(|(id, name, description)| json!({"id": id, "name": name, "description": description}))
            .collect();
        let session = st.session.as_ref();
        let current_model = session
            .and_then(|s| s.opts.model.clone())
            .unwrap_or_else(|| "default".into());
        let current_mode = session.map(|s| s.mode.clone());
        st.opened();
        Ok(json!({
            "sessionId": id,
            "_meta": {"paseo": {"inventory": st.events.inventory()}},
            "modes": {"currentModeId": current_mode, "availableModes": modes},
            "models": {"currentModelId": current_model, "availableModels": catalog_models},
            "configOptions": config_options,
        }))
    }

    async fn set_mode(self: &Arc<Self>, params: &Value) -> Result<Value, RpcError> {
        let mode = required(&params["modeId"])?;
        if !is_mode(mode) {
            return Err(turn_error(invalid_mode(mode), None));
        }
        self.apply_mode(mode, None)
            .await
            .map_err(|e| turn_error(e, None))?;
        Ok(json!({}))
    }

    /// Port of `setMode` (agent.ts), for the mode RPC and a plan approval that enters a mode.
    /// Like it, this sends no update for the mode RPC: the runtime knows the mode it asked for.
    /// It does not know the mode of an approved plan, and is told unless Claude's own report of
    /// it came first (`system_status`). TypeScript's AgentManager reads the mode again after the
    /// answer; its worker sends nothing, so there the agent stays shown in plan mode.
    ///
    /// `asked_by` is the process whose plan the user approved. Only it can take the mode: a new
    /// Claude has no such plan, so none is launched for it.
    async fn apply_mode(self: &Arc<Self>, mode: &str, asked_by: Option<u64>) -> Result<(), String> {
        let (previous, previous_mode, previous_invalid) = {
            let mut st = self.st();
            let query = st.turns.query.as_ref().map(|q| q.generation);
            let s = st.session.as_mut().ok_or("No open Claude session")?;
            (query, s.mode.clone(), s.invalid_mode.take())
        };
        let restore = |restart: bool| {
            self.with(|st| {
                if let Some(s) = st.session.as_mut() {
                    s.invalid_mode = previous_invalid.clone();
                    s.restart_needed |= restart;
                }
            });
        };
        let launched = match asked_by {
            Some(generation) => Ok(generation),
            None => self.ensure_query(Some(mode)).await,
        };
        let live = match launched {
            Ok(live) => live,
            Err(e) => {
                restore(false);
                return Err(e);
            }
        };
        if let Err(e) = self
            .control(
                live,
                json!({"subtype": "set_permission_mode", "mode": mode}),
            )
            .await
        {
            // The query was launched in the rejected mode; relaunch in the current one next time.
            restore(asked_by.is_none() && previous != Some(live));
            return Err(launch::warnings::normalize_sdk_error_message(&e));
        }
        self.with(|st| {
            if asked_by.is_some_and(|generation| !st.turns.owns(generation)) {
                return Err("Claude exited before the plan was approved".to_string());
            }
            st.permissions.set_mode(Some(&previous_mode), mode);
            let changed = st.observe_mode(mode);
            if let Some(s) = st.session.as_mut() {
                s.persisted = None;
            }
            if changed && asked_by.is_some() {
                // Not an event of the turn: the saved metadata follows the plan's row, as ever.
                st.send(Out::Update(turns::mode_update(mode)));
            }
            Ok(())
        })
    }

    /// A control request to the query `generation`.
    async fn control(&self, generation: u64, request: Value) -> Result<Value, String> {
        let answer = self.st().request(generation, request);
        answer
            .await
            .unwrap_or_else(|_| Err("Query closed before response received".into()))
    }

    /// `applyFlagSettings` of the SDK's query.
    async fn apply_flag_settings(&self, generation: u64, settings: Value) -> Result<(), String> {
        let request = json!({"subtype": "apply_flag_settings", "settings": settings});
        self.control(generation, request).await.map(|_| ())
    }

    /// Port of `setModel` (agent.ts).
    async fn set_model(self: &Arc<Self>, params: &Value) -> Result<Value, RpcError> {
        let model = match params["modelId"].as_str() {
            Some("default") => None,
            _ => {
                Some(js::trim(required(&params["modelId"])?).to_string()).filter(|m| !m.is_empty())
            }
        };
        let no_session = || turn_error("No open Claude session", None);
        let (previous_query, previous_restart, change) = {
            let mut st = self.st();
            let query = st.turns.query.as_ref().map(|q| q.generation);
            let s = st.session.as_mut().ok_or_else(no_session)?;
            let restart = s.restart_needed;
            let change = s
                .opts
                .begin_model_change(model.clone(), |m| self.catalog.capabilities(m));
            s.sync_model_config();
            s.restart_needed |= change.reconciled.is_some();
            (query, restart, change)
        };
        let applied = match self.ensure_query(None).await {
            // A new process was launched with the model.
            Ok(live) if previous_query != Some(live) => Ok(live),
            Ok(live) => {
                let mut request = json!({"subtype": "set_model"});
                if let Some(m) = &model {
                    request["model"] = json!(m);
                }
                self.control(live, request).await.map(|_| live)
            }
            Err(e) => Err(e),
        };
        let live = match applied {
            Ok(live) => live,
            Err(e) => {
                if let Some(s) = self.st().session.as_mut() {
                    s.opts.undo_model_change(change);
                    s.sync_model_config();
                    s.restart_needed = previous_restart;
                }
                let message = launch::warnings::normalize_sdk_error_message(&e);
                return Err(turn_error(message, None));
            }
        };
        // Claude has the model from here, so a failure below leaves it in place.
        let ultracode = {
            let mut st = self.st();
            let s = st.session.as_mut().ok_or_else(no_session)?;
            let caps = self.catalog.capabilities(s.opts.model.as_deref());
            s.opts.model_changed(&change, &caps)
        };
        if let Some(settings) = ultracode {
            self.apply_flag_settings(live, settings)
                .await
                .map_err(|e| turn_error(e, None))?;
        }
        let fast = {
            let st = self.st();
            let s = st.session.as_ref().ok_or_else(no_session)?;
            let caps = self.catalog.capabilities(s.opts.model.as_deref());
            s.opts
                .fast_mode_after_model_change(&caps)
                .map(|settings| (settings, caps.supports_fast_mode))
        };
        if let Some((settings, supported)) = fast {
            self.apply_flag_settings(live, settings)
                .await
                .map_err(|e| turn_error(e, None))?;
            if !supported && let Some(s) = self.st().session.as_mut() {
                s.opts.fast_mode = false;
            }
        }
        {
            let mut st = self.st();
            st.metrics
                .configure_model(self.catalog.context_window(model.as_deref()));
            if let Some(s) = st.session.as_mut() {
                s.opts.last_model = model;
                s.persisted = None;
            }
        }
        Ok(json!({"configOptions": self.config_options().await}))
    }

    /// Port of `setOption` (rs-worker.ts): thinking levels and fast mode.
    async fn set_option(self: &Arc<Self>, params: &Value) -> Result<Value, RpcError> {
        match params["configId"].as_str() {
            Some("effort" | "thought_level") => {
                let value = required(&params["value"])?;
                self.set_thinking(value)
                    .await
                    .map_err(|e| turn_error(e, None))?;
            }
            Some("fast-mode") => {
                let enabled = match params["value"].as_str() {
                    Some("on") => true,
                    Some("off") => false,
                    _ => return Err(turn_error("Invalid Claude request parameters", None)),
                };
                let (query, live) = {
                    let mut st = self.st();
                    let query = st.turns.query.as_ref().map(|q| q.generation);
                    let s = st
                        .session
                        .as_mut()
                        .ok_or_else(|| turn_error("No open Claude session", None))?;
                    let caps = self.catalog.capabilities(s.opts.model.as_deref());
                    let live = s
                        .opts
                        .plan_fast_mode(enabled, &caps)
                        .map_err(|e| turn_error(e, None))?;
                    (query, live)
                };
                if let (Some(query), Some(settings)) = (query, live) {
                    // Also to a process the next prompt replaces, as TypeScript does.
                    self.apply_flag_settings(query, settings)
                        .await
                        .map_err(|e| turn_error(e, None))?;
                }
                if let Some(s) = self.st().session.as_mut() {
                    s.opts.fast_mode = enabled;
                }
            }
            _ => return Err(turn_error("Unknown Claude option", None)),
        }
        Ok(json!({"configOptions": self.config_options().await}))
    }

    /// Port of `setThinkingOption` (agent.ts) and the worker's `effort` option. A change the
    /// running CLI takes as flag settings keeps its process; any other restarts it at the next
    /// prompt.
    async fn set_thinking(self: &Arc<Self>, value: &str) -> Result<(), String> {
        let (live, query) = {
            let mut st = self.st();
            let query = st.turns.query.as_ref().map(|q| q.generation);
            let restart = st.session.as_ref().is_some_and(|s| s.restart_needed);
            let s = st.session.as_mut().ok_or("No open Claude session")?;
            let caps = self.catalog.capabilities(s.opts.model.as_deref());
            let live = s.opts.set_thinking(&caps, value)?;
            s.opts.effort_seen = value.to_string();
            s.set_config(
                "thinkingOptionId",
                s.opts.thinking.as_ref().map(|t| json!(t)),
            );
            s.persisted = None;
            (live, query.filter(|_| !restart))
        };
        let applied = match (live, query) {
            (Some(settings), Some(query)) => {
                match self.apply_flag_settings(query, settings).await {
                    Ok(()) => true,
                    Err(e) => {
                        tracing::warn!(target: "paseo_agents::claude_native", "claude did not take a live effort change: {e}");
                        false
                    }
                }
            }
            _ => false,
        };
        if !applied && let Some(s) = self.st().session.as_mut() {
            s.restart_needed = true;
        }
        Ok(())
    }

    /// The first turn refreshes an outdated catalog beside it. The runtime hears of it only when
    /// the options changed (`refreshCatalog` in rs-worker.ts).
    fn request_catalog_refresh(self: &Arc<Self>) {
        use std::sync::atomic::Ordering;
        if !self.catalog.outdated() || self.catalog_refresh_requested.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = self.clone();
        tokio::spawn(async move {
            let before = inner.config_options().await;
            if !matches!(inner.catalog.refresh().await, Ok(true)) {
                return;
            }
            let after = inner.config_options().await;
            if before != after {
                inner.with(|st| {
                    st.emit(Event::Update(json!({
                        "sessionUpdate": "config_option_update",
                        "configOptions": after,
                    })))
                });
            }
        });
    }

    /// The session's options, reported as the worker reports them.
    async fn config_options(&self) -> Value {
        let opts = match self.st().session.as_ref() {
            Some(session) => session.opts.clone(),
            None => catalog::OptionState::open(None, None, false),
        };
        let caps = self.catalog.capabilities(opts.model.as_deref());
        let levels = self.catalog.thinking_options(opts.shown_model());
        opts.config_options(&levels, &caps)
    }

    /// One control request from the CLI. The SDK answers what Paseo sets no callback for
    /// itself, as `processControlRequest` does: `elicitation` declines, and a dialog nothing
    /// answers is left silent for the CLI to settle.
    async fn on_control_request(self: &Arc<Self>, cli: &Arc<Conn>, generation: u64, msg: Value) {
        // The SDK skips what a process still sends after its query closed.
        if !self.st().turns.owns(generation) {
            return;
        }
        let request_id = msg["request_id"].as_str().unwrap_or_default().to_string();
        let request = &msg["request"];
        match request["subtype"].as_str().unwrap_or_default() {
            "can_use_tool" => self.can_use_tool(generation, &request_id, request),
            "mcp_message" => self.mcp_message(cli, generation, request_id, request).await,
            "hook_callback" => {
                self.with(|st| {
                    if EFFORT_HOOKS.contains(&request["callback_id"].as_str().unwrap_or_default()) {
                        st.children.observe_hook(&request["input"], now_ms());
                        st.emit_children();
                    }
                    if request["callback_id"] == STOP_HOOK
                        && request["input"]["hook_event_name"] == "Stop"
                    {
                        st.stop_hook(generation, &request["input"]);
                    }
                });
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
    fn can_use_tool(&self, generation: u64, cli_id: &str, request: &Value) {
        let paseo_id = format!("permission-{}", random_uuid());
        let options = permissions::sdk_options(request);
        let tool_use_id = options.get("toolUseID").cloned();
        let tool = request["tool_name"].as_str().unwrap_or_default();
        let input = if request["input"].is_object() {
            request["input"].clone()
        } else {
            json!({})
        };
        self.with(|st| {
            // A retired process gets no answer, and one ask is shown once however often it is
            // delivered (the SDK's `handleControlRequest`).
            if st.closed || !st.turns.owns(generation) || st.ask_from(generation, cli_id).is_some()
            {
                return;
            }
            // Work we stopped gets no prompt. A subagent can outlive it, so its ask still counts.
            if st.turns.asks_for_stopped_work() && !request["agent_id"].is_string() {
                let refused = json!({"behavior": "deny", "message": permissions::CANCELED});
                let result = permissions::sdk_result(refused, tool_use_id.as_ref());
                st.to_cli(control_success(cli_id, result));
                return;
            }
            let (session_id, mode, cwd, servers) = match &st.session {
                Some(s) => (
                    s.id.clone(),
                    Some(s.mode.clone()),
                    s.cwd.clone(),
                    mcp_server_names(s),
                ),
                None => (String::new(), None, String::new(), vec![]),
            };
            let asked = st.permissions.ask(
                permissions::Asking {
                    id: &paseo_id,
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
            );
            match asked {
                Err(error) => {
                    st.to_cli(control_error(cli_id, &error));
                }
                Ok(Asked::Approved(result)) => {
                    let result = permissions::sdk_result(result, tool_use_id.as_ref());
                    st.to_cli(control_success(cli_id, result));
                }
                Ok(Asked::Denied {
                    result, timeline, ..
                }) => {
                    // Denied at once: nothing awaits it, so it is withdrawn here.
                    st.permissions.withdraw(&paseo_id);
                    st.emit_answer(timeline);
                    let result = permissions::sdk_result(result, tool_use_id.as_ref());
                    st.to_cli(control_success(cli_id, result));
                }
                Ok(Asked::Prompt { method, params, .. }) => {
                    st.asks.insert(
                        paseo_id.clone(),
                        AskSource {
                            generation,
                            cli_id: cli_id.into(),
                            tool_use_id,
                            mode_refused: false,
                        },
                    );
                    st.send(Out::Ask {
                        id: paseo_id.clone(),
                        method,
                        params,
                    });
                    st.emit(Event::Unseen);
                }
            }
        });
    }

    /// The runtime's reply to an ask (`respondToPermission` in agent.ts). A reply that cannot be
    /// delivered shows the ask again, and the ask stays pending until one can be.
    async fn answered(self: &Arc<Self>, id: String, reply: Option<Value>) {
        let answer = self.with(|st| {
            // None: withdrawn while it was shown, or its Claude is gone.
            let answer = st.permissions.decide(&id, reply.as_ref(), &st.cwd())?;
            if answer.outcome.get("error").is_some() {
                st.show_again(&id);
                return None;
            }
            Some((st.asks.get(&id)?.generation, answer))
        });
        let Some((generation, mut answer)) = answer else {
            return;
        };
        if let Some(mode) = answer.outcome["mode"].as_str()
            && let Err(e) = self.apply_mode(mode, Some(generation)).await
        {
            // TypeScript forgets the ask here and leaves Claude waiting. The plan must not run in
            // a mode the user did not choose, so the user decides again, once. A tool policy
            // would answer the same without end.
            tracing::warn!(target: "paseo_agents::claude_native", "claude refused the mode of an approved plan: {e}");
            let automatic = reply
                .as_ref()
                .is_some_and(|r| r["_meta"]["paseo"]["automatic"] == true);
            let again = self.with(|st| {
                let ask = st.asks.get_mut(&id)?;
                Some(!std::mem::replace(&mut ask.mode_refused, true) && !automatic)
            });
            match again {
                None => return,
                Some(true) => {
                    tokio::time::sleep(ASK_AGAIN).await;
                    self.with(|st| st.show_again(&id));
                    return;
                }
                Some(false) => {}
            }
            let message = format!(
                "The plan was not approved, because the permission mode could not change to {mode}: {e}"
            );
            let denial = json!({
                "outcome": {"outcome": "cancelled"},
                "_meta": {"paseo": {"denyMessage": message}},
            });
            let denied = self.with(|st| st.permissions.decide(&id, Some(&denial), &st.cwd()));
            let Some(denied) = denied else { return };
            answer = denied;
        }
        self.with(|st| {
            // The turn was canceled or Claude exited while the mode changed.
            if !st.permissions.withdraw(&id) {
                return;
            }
            let Some(ask) = st.asks.remove(&id) else {
                return;
            };
            let result =
                permissions::sdk_result(answer.outcome["result"].clone(), ask.tool_use_id.as_ref());
            st.to_cli(control_success(&ask.cli_id, result));
            st.emit_answer(answer.timeline);
        });
    }

    /// One stream-json line from the CLI, in order.
    async fn on_message(self: &Arc<Self>, cli: &Arc<Conn>, generation: u64, msg: Value) {
        match msg["type"].as_str().unwrap_or_default() {
            "control_response" => {
                let r = &msg["response"];
                let answer = if r["subtype"] == "success" {
                    Ok(r["response"].clone())
                } else {
                    Err(r["error"].as_str().unwrap_or_default().to_string())
                };
                let tx = r["request_id"]
                    .as_str()
                    .and_then(|id| self.st().controls.remove(id));
                if let Some((_, tx)) = tx {
                    let _ = tx.send(answer);
                }
            }
            "control_request" => self.on_control_request(cli, generation, msg).await,
            "control_cancel_request" => {
                let cli_id = msg["request_id"].as_str().unwrap_or_default();
                self.with(|st| {
                    if st.turns.owns(generation)
                        && let Some(id) = st.ask_from(generation, cli_id)
                    {
                        st.permissions.withdraw(&id);
                        st.asks.remove(&id);
                        st.to_cli(control_error(cli_id, permissions::ABORTED));
                        st.send(Out::Withdraw(id));
                        st.emit(Event::Unseen);
                    }
                });
            }
            _ => self.with(|st| st.pumped(self, generation, &msg)),
        }
    }
}

/// `value` in rs-worker.ts: a string that is not empty.
fn required(value: &Value) -> Result<&str, RpcError> {
    value
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| turn_error("Invalid Claude request parameters", None))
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

impl AcpSide {
    /// `ClaudeWorker.request` and `WorkerSession.dispatch` (rs-worker.ts).
    async fn dispatch(
        &self,
        method: &str,
        params: &Value,
        arrived: Option<Arrived<'_>>,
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
                    "_meta": {"steering": {"supported": true}},
                }));
            }
            "session/new" => return i.open(params, false).await,
            "session/load" => return i.open(params, true).await,
            _ => {}
        }
        {
            let st = i.st();
            let Some(session) = &st.session else {
                return Err(turn_error("No open Claude session", None));
            };
            if st.closed || params["sessionId"] != session.id.as_str() {
                return Err(turn_error("Unknown Claude session", None));
            }
        }
        match method {
            "session/prompt" => i.prompt(params, arrived).await,
            "session/cancel" => {
                i.interrupt(true, arrived).await;
                Ok(json!({}))
            }
            STEER_METHOD => i.with(|st| st.steer(&params["prompt"])),
            "_session/async_task/stop" => {
                let id = required(&params["asyncTaskId"])?;
                i.stop_background_work(id)
                    .await
                    .map_err(|e| turn_error(e, None))?;
                Ok(json!({}))
            }
            "session/set_mode" => i.set_mode(params).await,
            "session/set_model" => i.set_model(params).await,
            "session/set_config_option" => i.set_option(params).await,
            _ => Err(turn_error("Unsupported Claude method", None)),
        }
    }
}

impl AcpSide {
    async fn handle(&self, id: Option<Value>, method: &str, params: Value) -> Reply {
        let arrived = Arrived::turn(&self.0, id).await;
        let reply = self.dispatch(method, &params, arrived).await;
        self.0.with(St::publish_resume_metadata);
        // What the request sent goes before its reply.
        self.0.flush().await;
        reply
    }
}

#[async_trait]
impl Handler for AcpSide {
    async fn notification(&self, _conn: &Arc<Conn>, method: &str, params: Value) {
        if method == "session/cancel" && params["sessionId"] == self.0.session_id().as_str() {
            let mut arriving = self.0.arriving.subscribe();
            let _ = arriving.wait_for(VecDeque::is_empty).await;
            self.0.interrupt(false, None).await;
        }
    }

    fn arriving(&self, method: &str, id: &Value) {
        if ["session/prompt", "session/cancel", STEER_METHOD].contains(&method) {
            self.0.arriving.send_modify(|q| q.push_back(id.clone()));
        }
    }

    async fn request(
        &self,
        _conn: &Arc<Conn>,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        self.handle(paseo_provider::acp::request_id(), method, params)
            .await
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
        self.inner.on_message(conn, self.generation, msg).await;
    }

    async fn process_exited(&self, _conn: &Arc<Conn>, status: Option<ExitStatus>) {
        self.inner.process_exited(self.generation, status);
    }

    async fn closed(&self, conn: &Arc<Conn>) {
        self.inner.exited(conn, self.generation).await;
    }
}
