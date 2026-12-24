//! The native Codex adapter (V3 W6, DESIGN D4): drives `codex app-server`
//! (newline-delimited JSON-RPC on stdio) and presents it to the runtime as
//! an ACP agent, the agent end of a [`Conn::in_process`] pair. The runtime
//! is unchanged: it sends the ACP requests it sends every adapter, plus the
//! Paseo task extension ([`TASKS_METHOD`], [`TASK_STOP_METHOD`]) this
//! adapter advertises, because Codex names its background terminals.
//!
//! One app-server process serves one session (thread). The ACP session id
//! is the Codex thread id, so `session/load` resumes the thread.

mod compaction;
pub mod items;
pub mod plans;
pub mod release;
mod skills;
mod terminals;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use paseo_provider::acp::{
    Conn, FORCE_CANCEL_METHOD, Handler, Launch, PROTOCOL_VERSION, RpcError, STEER_CONSUMED,
    STEER_METHOD, TASK_NOT_FOUND, TASK_STOP_METHOD, TASKS_CHANGED_METHOD, TASKS_METHOD,
};

use paseo_provider::instances::codex::API_KEY_PROVIDER_NAME;

/// Private to the in-process pair. The normal task list is a presentation
/// of commands in the root thread, not proof all loaded threads are idle.
pub const CAN_STOP: &str = "_paseo/codex/canStopRuntime";

/// How often a running command's output is re-sent, at most.
const OUTPUT_EVERY: Duration = Duration::from_millis(250);
/// The tail of a running command's output the timeline is sent.
const OUTPUT_TAIL: usize = 64 * 1024;
/// How long a steer waits for `turn/start` to name the turn.
const TURN_ID_WAIT: Duration = Duration::from_secs(5);
/// Pages read of a paginated list, at most (TS `readCodexModelPages`).
const MAX_PAGES: usize = 100;
/// A forced stop's SIGTERM grace before SIGKILL, and then how long it waits
/// for the app-server to exit (TS `APP_SERVER_*_SHUTDOWN_TIMEOUT_MS`).
const FORCE_GRACE: Duration = Duration::from_secs(2);
const FORCE_EXIT_WAIT: Duration = Duration::from_secs(2);
const DEFAULT_HOOK_REJECTION: &str = "Prompt rejected by a UserPromptSubmit hook.";

/// `codex app-server`: the agent's own command when it runs one, else `codex` on PATH.
pub fn launch_app_server(l: &paseo_plugin::ProviderLaunch) -> Launch {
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
        unset_env: l.unset_env.clone(),
        env: l.env.clone(),
        adapter: paseo_provider::acp::Adapter::Native(spawn),
    }
}

async fn initialize_app(app: &Conn) -> Result<Value, RpcError> {
    let init = app
            .request(
                "initialize",
                json!({
                    "clientInfo": {"name": "paseo", "title": "Paseo", "version": env!("CARGO_PKG_VERSION")},
                    "capabilities": {"experimentalApi": true},
                }),
            )
            .await?;
    app.notify("initialized", json!({})).await?;
    Ok(init)
}

pub async fn one_shot<T, F: Future<Output = anyhow::Result<T>>>(
    launch: &paseo_plugin::ProviderLaunch,
    cwd: &Path,
    run: impl FnOnce(Arc<Conn>) -> F,
) -> anyhow::Result<T> {
    let conn = Conn::spawn_process(&launch_app_server(launch), cwd, Arc::new(Quiet))?;
    let result = async {
        initialize_app(&conn).await?;
        run(conn.clone()).await
    }
    .await;
    conn.kill().await;
    result
}

pub struct Archive;

#[async_trait]
impl paseo_plugin::SessionArchive for Archive {
    async fn set_archived(
        &self,
        launch: &paseo_plugin::ProviderLaunch,
        cwd: &Path,
        session_id: &str,
        archived: bool,
    ) -> anyhow::Result<()> {
        one_shot(launch, cwd, |conn| async move {
            let params = json!({"threadId": session_id});
            if archived {
                conn.request("thread/archive", params).await?;
            } else if let Err(err) = conn.request("thread/unarchive", params.clone()).await {
                // An already active thread also has no archived rollout. Verify it still exists.
                if !err.message.contains(&format!(
                    "no archived rollout found for thread id {session_id}"
                )) || conn.request("thread/read", params).await.is_err()
                {
                    return Err(err.into());
                }
            }
            Ok(())
        })
        .await
    }
}

/// The side of the one-shot app-server: it answers no requests and keeps no state.
struct Quiet;

#[async_trait]
impl Handler for Quiet {
    async fn notification(&self, _conn: &Arc<Conn>, _method: &str, _params: Value) {}

    async fn request(
        &self,
        _conn: &Arc<Conn>,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        if method.ends_with("/requestApproval") {
            return Ok(crate::codex::items::approval_reply(
                method,
                &params,
                Some("decline"),
            ));
        }
        Err(RpcError::internal(format!(
            "{method} is not used by a one-shot request"
        )))
    }

    async fn closed(&self, _conn: &Arc<Conn>) {}
}

/// Start `codex app-server` and return the runtime's end of the ACP pair.
pub fn spawn(launch: &Launch, cwd: &Path, client: Arc<dyn Handler>) -> anyhow::Result<Arc<Conn>> {
    let launch = app_server_launch(launch);
    let inner = Arc::new(Inner {
        custom_provider: CustomProvider::of(&launch.args),
        ..Inner::default()
    });
    let app = Conn::spawn_process(&launch, cwd, Arc::new(AppSide(inner.clone())))?;
    let (ours, agent) =
        Conn::in_process(client, Arc::new(AcpSide(inner.clone())), Some(app.clone()));
    let _ = inner.app.set(app);
    let _ = inner.acp.set(agent);
    let _ = inner.runtime.set(Arc::downgrade(&ours));
    Ok(ours)
}

/// `launch` with the agent's `PASEO_AGENT_ID` pinned in Codex's shell
/// policy: Codex's shell inheritance can filter it out of tool shells, and the
/// `paseo` CLI uses it to recognise (and refuse some commands from) agent
/// shells. TS passes the same `-c` override.
fn app_server_launch(launch: &Launch) -> Launch {
    let mut launch = launch.clone();
    if let Some(id) = launch.env.get("PASEO_AGENT_ID") {
        let quoted = serde_json::to_string(id).expect("a string serializes");
        launch.args.push("-c".into());
        launch.args.push(format!(
            "shell_environment_policy.set.PASEO_AGENT_ID={quoted}"
        ));
    }
    launch
}

/// The model provider of an instance with its own endpoint (`customCodexConfig`).
struct CustomProvider {
    selected: String,
    /// Every key the launch defines, the selected one included.
    keys: Vec<String>,
}

impl CustomProvider {
    /// Read back from the arguments the launch was given.
    fn of(args: &[String]) -> Option<Self> {
        let string = |value: &str| serde_json::from_str::<String>(value).ok();
        let mut selected = None;
        let mut names = HashMap::new();
        for setting in args.iter().filter_map(|arg| arg.split_once('=')) {
            if setting.0 == "model_provider" {
                selected = string(setting.1);
            } else if let Some(key) = setting
                .0
                .strip_prefix("model_providers.")
                .and_then(|rest| rest.strip_suffix(".name"))
            {
                names.insert(key.to_owned(), string(setting.1));
            }
        }
        let selected = selected?;
        // An API key alone selects a provider too, but leaves a thread the one it was saved with.
        let name = names.get(&selected)?.as_deref()?;
        (name != API_KEY_PROVIDER_NAME).then(|| Self {
            selected,
            keys: names.into_keys().collect(),
        })
    }
}

#[derive(Default)]
struct Inner {
    custom_provider: Option<CustomProvider>,
    /// To `codex app-server`.
    app: OnceLock<Arc<Conn>>,
    /// The agent end of the ACP pair: to the runtime.
    acp: OnceLock<Arc<Conn>>,
    /// The runtime's end of that pair.
    runtime: OnceLock<Weak<Conn>>,
    /// Approval requests awaiting a decision in the Paseo client, keyed by
    /// Codex's JSON-RPC request id.
    pending_approvals: Mutex<HashMap<String, tokio_util::sync::CancellationToken>>,
    st: Mutex<St>,
    terminals: Arc<terminals::Terminals>,
    /// Woken when the turn is named by `turn/started` or ends: an interrupt
    /// Codex refused before `turn/started` waits for it.
    turn_changed: tokio::sync::Notify,
}

#[derive(Default)]
struct St {
    thread: Option<String>,
    mode: String,
    model: Option<String>,
    effort: Option<String>,
    service_tier: Option<String>,
    supports_flex: bool,
    supports_auto_review: bool,
    modes: plans::Modes,
    compactions: compaction::Compactions,
    /// `model/list`, for the config options.
    models: Vec<Value>,
    /// The `session/prompt` being answered.
    turn: Option<Turn>,
    /// Numbers the turns, so an interrupt can tell its turn ended.
    turn_seq: u64,
    /// The session's working directory: `skills/list` is scoped to it.
    cwd: Option<String>,
    /// Items whose text arrived as deltas: their completion adds nothing.
    streamed: HashSet<String>,
    /// Commands of the running turn, by item id and process id: those are
    /// not background tasks (yet).
    fg_items: HashSet<String>,
    fg_procs: HashSet<String>,
    /// Running commands' output so far and when it was last sent.
    output: HashMap<String, (String, Instant)>,
    /// Commands and file changes the user denied, by item id, until Codex
    /// settles them as `declined` (TS `deniedItemErrors`).
    denied: HashMap<String, String>,
}

impl St {
    fn accept_work(&mut self, thread: Option<&Value>, turn: Option<&Value>, item: &Value) {
        // Pre-prompt compaction and hook context can precede a rejected input.
        if !item.is_object()
            || ["id", "type"]
                .iter()
                .any(|key| item.get(*key).is_some_and(|v| !v.is_string()))
            || matches!(
                item["type"].as_str(),
                Some("contextCompaction" | "hookPrompt")
            )
        {
            return;
        }
        let Some(current) = self.thread.as_deref() else {
            return;
        };
        let Some(t) = self.turn.as_mut() else { return };
        let Some(id) = t.started.as_deref() else {
            return;
        };
        if thread.is_some_and(|v| v == current) && turn.is_none_or(|v| v == id) {
            t.prompt = PromptOutcome::Accepted;
        }
    }

    // Same choices as codex-feature-definitions.ts. The catalog can name
    // Fast "priority", and 0.156+ accepts Flex without advertising it.
    fn speed_tiers(&self) -> Vec<(&str, &str)> {
        let selected = match &self.model {
            Some(id) => self
                .models
                .iter()
                .find(|m| m["id"] == *id || m["model"] == *id),
            None => self
                .models
                .iter()
                .find(|m| m["isDefault"] == true)
                .or_else(|| self.models.first()),
        };
        let mut tiers: Vec<_> = selected
            .and_then(|m| m["serviceTiers"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|t| Some((t["id"].as_str()?, t["name"].as_str()?)))
            .collect();
        if self.supports_flex && !tiers.iter().any(|(id, _)| *id == "flex") {
            tiers.insert(0, ("flex", "Flex"));
        }
        tiers
    }

    fn resolve_speed(&self, requested: &str) -> Option<String> {
        if requested == "default" {
            return Some("default".into());
        }
        let tiers = self.speed_tiers();
        tiers
            .iter()
            .find(|(id, _)| *id == requested)
            .or_else(|| {
                tiers
                    .iter()
                    .find(|(_, name)| requested == "fast" && name.eq_ignore_ascii_case("Fast"))
            })
            .map(|(id, _)| (*id).into())
    }
}

struct Turn {
    seq: u64,
    /// Codex's turn id, once `turn/start` or `turn/started` named it.
    id: Option<String>,
    /// The id `turn/started` reported. Until then `turn/interrupt` names no
    /// turn (TS `currentTurnId`).
    started: Option<String>,
    done: oneshot::Sender<Result<Value, RpcError>>,
    /// The runtime sent `session/cancel`: the turn ends as cancelled.
    cancel: bool,
    /// The cancel came before `turn/start` was answered: interrupt once it is.
    deferred: bool,
    /// An interrupt request is under way (TS `activeInterrupt`).
    interrupting: bool,
    /// An `error` notification Codex will not retry.
    error: Option<String>,
    proposal: Option<String>,
    // A steer acknowledgement can precede the last output of the previous model call.
    // Bind echoed input to the next message at item start, before its first delta.
    consumed: Vec<String>,
    answers: HashMap<String, Vec<String>>,
    prompt: PromptOutcome,
}

// One native turn can contain accepted input and rejected follow-ups in either order.
enum PromptOutcome {
    Unobserved,
    Accepted,
    Rejected(String),
}

impl Turn {
    fn new(seq: u64, done: oneshot::Sender<Result<Value, RpcError>>) -> Self {
        Self {
            seq,
            id: None,
            started: None,
            done,
            cancel: false,
            deferred: false,
            interrupting: false,
            error: None,
            proposal: None,
            consumed: Vec::new(),
            answers: HashMap::new(),
            prompt: PromptOutcome::Unobserved,
        }
    }
}

impl Inner {
    fn app(&self) -> Result<&Arc<Conn>, RpcError> {
        self.app
            .get()
            .ok_or_else(|| RpcError::internal("codex app-server not started"))
    }

    fn st(&self) -> std::sync::MutexGuard<'_, St> {
        paseo_core::lock(&self.st)
    }

    fn thread(&self) -> Result<String, RpcError> {
        self.st()
            .thread
            .clone()
            .ok_or_else(|| RpcError::internal("no codex thread: call session/new first"))
    }

    fn config_options(&self) -> Value {
        let st = self.st();
        let mut options = items::config_options(
            &st.models,
            st.supports_auto_review,
            &st.mode,
            st.model.as_deref(),
            st.effort.as_deref(),
        );
        if let (Some(opts), Some(plan)) = (options.as_array_mut(), st.modes.config()) {
            opts.push(plan);
        }
        let tiers = st.speed_tiers();
        if !tiers.is_empty()
            && let Some(opts) = options.as_array_mut()
        {
            let mut choices = vec![json!({"value":"default","name":"Normal"})];
            choices.extend(
                tiers
                    .into_iter()
                    .map(|(id, name)| json!({"value":id,"name":name})),
            );
            opts.push(json!({"id":"service_tier","name":"Speed","type":"select",
                "currentValue":st.service_tier.as_deref().unwrap_or("default"),"options":choices}));
        }
        options
    }

    /// Send the runtime a `session/update`.
    async fn update(&self, update: Value) {
        let Some(acp) = self.acp.get() else { return };
        let sid = self.st().thread.clone().unwrap_or_default();
        let _ = acp
            .notify(
                "session/update",
                json!({"sessionId": sid, "update": update}),
            )
            .await;
    }

    /// TS `canStopRuntime`: `false` while the session is in use; an error
    /// when safety could not be established (a failed or malformed probe).
    async fn can_stop(&self) -> Result<bool, RpcError> {
        let (Ok(app), Ok(root)) = (self.app(), self.thread()) else {
            return Ok(false);
        };
        if app.has_pending_requests()
            || self.st().turn.is_some()
            || !paseo_core::lock(&self.pending_approvals).is_empty()
        {
            return Ok(false);
        }
        let malformed = |method: &str| RpcError::internal(format!("malformed {method} response"));
        let loaded = app.request("thread/loaded/list", json!({})).await?;
        let threads = loaded["data"]
            .as_array()
            .and_then(|data| data.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
            .ok_or_else(|| malformed("thread/loaded/list"))?;
        let mut seen = HashSet::new();
        for thread in std::iter::once(root.as_str()).chain(threads) {
            if !seen.insert(thread) {
                continue;
            }
            let page = app
                .request(
                    "thread/backgroundTerminals/list",
                    json!({"threadId": thread}),
                )
                .await?;
            let (Some(data), Some(cursor)) = (page["data"].as_array(), page.get("nextCursor"))
            else {
                return Err(malformed("thread/backgroundTerminals/list"));
            };
            if !cursor.is_null() && !cursor.is_string() {
                return Err(malformed("thread/backgroundTerminals/list"));
            }
            if !data.is_empty() || !cursor.is_null() {
                return Ok(false);
            }
        }
        Ok(!app.has_pending_requests()
            && self.st().turn.is_none()
            && paseo_core::lock(&self.pending_approvals).is_empty())
    }
}

/// A failed turn's error: its message, with the failure variant as its code
/// the way TS `formatTurnFailedMessage` shows a `turn_failed` code, and the
/// turn's error object as the data, which keeps `codexErrorInfo` for
/// [`RpcError::unavailable`], as codex-acp does.
fn failed_turn(error: &Value, notified: Option<String>) -> RpcError {
    let mut msg = error["message"]
        .as_str()
        .map(String::from)
        .or(notified)
        .unwrap_or_else(|| "Codex turn failed".into());
    if let Some(code) = turn_error_code(&error["codexErrorInfo"]) {
        msg = format!("{msg}\n\ncode: {code}");
    }
    let mut e = RpcError::internal(msg);
    if error.get("codexErrorInfo").is_some_and(|i| !i.is_null()) {
        e.data = Some(error.clone());
    }
    e
}

/// The variant of a turn's `codexErrorInfo` (TS `codexTurnErrorCode`).
/// Codex serializes unit variants as strings and data-bearing variants as
/// single-key objects; only the variant name is the code.
fn turn_error_code(info: &Value) -> Option<&str> {
    match info {
        Value::String(s) => Some(s.as_str()).filter(|s| !s.is_empty()),
        Value::Object(o) if o.len() == 1 => o.keys().next().map(String::as_str),
        _ => None,
    }
}

fn invalid(msg: impl Into<String>) -> RpcError {
    RpcError {
        code: -32602,
        message: msg.into(),
        data: None,
    }
}

/// Codex refused `turn/interrupt` because no turn is active.
fn already_idle(e: &RpcError) -> bool {
    e.code == -32600 && e.message == "no active turn to interrupt"
}

/// The turn Codex says is active when `turn/interrupt` named another:
/// `expected active turn id <ours> but found <actual>`.
fn active_turn_mismatch(e: &RpcError) -> Option<String> {
    if e.code != -32600 {
        return None;
    }
    let rest = e.message.strip_prefix("expected active turn id ")?;
    let (_, actual) = rest.rsplit_once(" but found ")?;
    Some(actual.trim().to_string()).filter(|a| !a.is_empty())
}

/// Every page of a cursor-paginated list, each entry with an `id` once (a
/// later page's copy replaces it in place), as TS `readCodexModelPages`
/// reads `model/list`. A repeated cursor or more than [`MAX_PAGES`] pages
/// fails rather than loops or drops the rest.
async fn paged(app: &Conn, method: &str, mut params: Value) -> Result<Vec<Value>, RpcError> {
    let mut out: Vec<Value> = vec![];
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut cursors: HashSet<String> = HashSet::new();
    for _ in 0..MAX_PAGES {
        let r = app.request(method, params.clone()).await?;
        for entry in r["data"].as_array().cloned().unwrap_or_default() {
            match entry["id"].as_str().map(String::from) {
                Some(id) => match at.get(&id) {
                    Some(&i) => out[i] = entry,
                    None => {
                        at.insert(id, out.len());
                        out.push(entry);
                    }
                },
                None => out.push(entry),
            }
        }
        let next = match r["nextCursor"].as_str() {
            Some(c) if !c.is_empty() => c.to_string(),
            _ => return Ok(out),
        };
        if !cursors.insert(next.clone()) {
            return Err(RpcError::internal(format!(
                "Codex {method} repeated a cursor"
            )));
        }
        params["cursor"] = json!(next);
    }
    Err(RpcError::internal(format!(
        "Codex {method} exceeded {MAX_PAGES} pages"
    )))
}

// ----- the runtime's side: ACP in, Codex out -----

struct AcpSide(Arc<Inner>);

#[async_trait]
impl Handler for AcpSide {
    async fn notification(&self, _conn: &Arc<Conn>, method: &str, _params: Value) {
        if method != "session/cancel" {
            return;
        }
        let i = &self.0;
        let now = {
            let mut st = i.st();
            match st.turn.as_mut() {
                Some(t) => {
                    t.cancel = true;
                    // TS awaits the pending `turn/start` before interrupting.
                    t.deferred = t.id.is_none();
                    !t.deferred
                }
                None => false,
            }
        };
        if now {
            i.interrupt();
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
            "initialize" => i.initialize().await,
            "session/new" => i.new_session(&params).await,
            "session/load" => i.load_session(&params).await,
            "session/prompt" => i.prompt(&params).await,
            "session/set_config_option" => {
                let id = params["configId"].as_str().unwrap_or_default();
                i.set(id, params["value"].as_str().unwrap_or_default())
            }
            "session/set_mode" => i.set("mode", params["modeId"].as_str().unwrap_or_default()),
            "session/set_model" => i.set("model", params["modelId"].as_str().unwrap_or_default()),
            m if m == STEER_METHOD => i.steer(&params).await,
            FORCE_CANCEL_METHOD => i.force_cancel().await,
            // A failure is not a veto: the idle sweep retries without
            // restarting the idle period.
            CAN_STOP => match tokio::time::timeout(Duration::from_secs(10), i.can_stop()).await {
                Ok(result) => result.map(Value::Bool),
                Err(_) => Err(RpcError::internal("Runtime safety probe timed out")),
            },
            m if m == TASKS_METHOD => i.tasks().await,
            m if m == TASK_STOP_METHOD => {
                i.stop_task(params["taskId"].as_str().unwrap_or_default())
                    .await
            }
            other => Err(RpcError::method_not_found(other)),
        }
    }

    /// The runtime let go of us: stop Codex.
    async fn closed(&self, _conn: &Arc<Conn>) {
        if let Some(app) = self.0.app.get() {
            app.kill().await;
        }
    }
}

impl Inner {
    async fn initialize(&self) -> Result<Value, RpcError> {
        let app = self.app()?;
        let init = initialize_app(app).await?;
        let version = init["userAgent"]
            .as_str()
            .and_then(paseo_plugin::version::parse_semver_triplet);
        {
            let mut st = self.st();
            st.supports_flex = version.is_some_and(|v| v >= [0, 156, 0]);
            st.supports_auto_review = version.is_some_and(|v| v >= [0, 115, 0]);
        }
        Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {"image": true, "embeddedContext": true},
                "mcpCapabilities": {"http": true},
            },
            "agentInfo": {"name": "codex", "title": "Codex", "version": init["userAgent"]},
            "authMethods": [],
            "_meta": {"steering": {"supported": true}, "paseo": {"backgroundTasks": true, "codexAppServer": true}},
        }))
    }

    /// The model catalog; empty when Codex cannot list it.
    async fn load_models(&self) {
        let Ok(app) = self.app() else { return };
        if let Ok(response) = app.request("collaborationMode/list", json!({})).await {
            self.st().modes = plans::Modes::from_list(&response);
        }
        match paged(app, "model/list", json!({})).await {
            Ok(list) => {
                let models = list.into_iter().filter(|m| m["hidden"] != true).collect();
                self.st().models = models;
            }
            Err(e) => tracing::debug!(target: "paseo_agents::codex", "codex model/list: {e}"),
        }
    }

    /// Thread params shared by `thread/start` and `thread/resume`. No `approvalsReviewer`: the
    /// runtime sets the agent's mode after the session opens, and every `turn/start` names the
    /// reviewer.
    fn thread_params(&self, params: &Value) -> Value {
        let mut st = self.st();
        st.cwd = params["cwd"].as_str().map(String::from);
        let (approval, sandbox, _) = items::mode_policy(&st.mode);
        let mut p = json!({
            "cwd": params["cwd"],
            "approvalPolicy": approval,
            "sandbox": sandbox,
            "config": {"mcp_servers": items::mcp_config(&params["mcpServers"])},
        });
        if let Some(m) = &st.model {
            p["model"] = json!(m);
        }
        p
    }

    /// Take the model and effort a thread reports.
    fn adopt(&self, resp: &Value) {
        let mut st = self.st();
        st.thread = resp["thread"]["id"]
            .as_str()
            .map(String::from)
            .or(st.thread.take());
        if let Some(m) = resp["model"].as_str() {
            st.model = Some(m.to_string());
        }
        let fallback = st
            .model
            .as_deref()
            .and_then(|m| items::default_effort(&st.models, m));
        st.effort = resp["reasoningEffort"]
            .as_str()
            .map(String::from)
            .or(fallback);
    }

    /// Keep a resumed thread's Plan mode, as TS `applyImportedThreadSettings`
    /// does on import ([`Self::adopt`] keeps its model and effort). The runtime
    /// then applies the agent's saved options over them and saves what the
    /// session reports.
    fn restore(&self, resp: &Value) {
        let mut st = self.st();
        match resp["collaborationMode"]["mode"].as_str() {
            Some("plan") if st.modes.available() => st.modes.enabled = true,
            Some("default") => st.modes.enabled = false,
            _ => {}
        }
    }

    async fn new_session(&self, params: &Value) -> Result<Value, RpcError> {
        self.st().mode = items::DEFAULT_MODE.to_string();
        self.load_models().await;
        let p = self.thread_params(params);
        let resp = self.app()?.request("thread/start", p).await?;
        if resp["thread"]["id"].as_str().is_none() {
            return Err(RpcError::internal(
                "codex thread/start returned no thread id",
            ));
        }
        self.adopt(&resp);
        {
            // The user's Codex config can choose the reviewer, so report the mode the thread
            // runs in (TS `shouldPromoteThreadResponseToAutoReview`). The thread was started
            // with the policy the two modes share.
            let mut st = self.st();
            if st.supports_auto_review && items::is_auto_reviewer(&resp["approvalsReviewer"]) {
                st.mode = items::AUTO_REVIEW_MODE.to_string();
            }
        }
        Ok(json!({"sessionId": self.thread()?, "configOptions": self.config_options()}))
    }

    async fn load_session(&self, params: &Value) -> Result<Value, RpcError> {
        let sid = params["sessionId"]
            .as_str()
            .ok_or_else(|| invalid("sessionId is required"))?
            .to_string();
        {
            let mut st = self.st();
            st.mode = items::DEFAULT_MODE.to_string();
            st.thread = Some(sid.clone());
        }
        self.load_models().await;
        let mut p = self.thread_params(params);
        p["threadId"] = json!(sid);
        if let Some(custom) = &self.custom_provider {
            let read = json!({"threadId": sid, "includeTurns": false});
            let saved = self.app()?.request("thread/read", read).await?;
            // The thread's provider when it is one of ours. Any other thread gets the explicit
            // selection, so Codex can refuse the mismatch.
            p["modelProvider"] = match saved["thread"]["modelProvider"].as_str() {
                Some(saved) if custom.keys.iter().any(|key| key == saved) => json!(saved),
                _ => json!(custom.selected),
            };
        }
        let resp = self.app()?.request("thread/resume", p).await?;
        self.adopt(&resp);
        self.restore(&resp);
        if let Some(name) = resp["thread"]["name"].as_str() {
            self.update(json!({"sessionUpdate": "session_info_update", "title": name}))
                .await;
        }
        for (item, in_flight) in items::history(&resp["thread"]) {
            for u in items::replay(item, in_flight) {
                self.update(u).await;
            }
        }
        Ok(json!({"configOptions": self.config_options()}))
    }

    async fn prompt(self: &Arc<Self>, params: &Value) -> Result<Value, RpcError> {
        self.terminals.wait().await;
        let blocks = params["prompt"].as_array().cloned().unwrap_or_default();
        let input = self.prompt_input(&blocks).await;
        let (tx, rx) = oneshot::channel();
        let req = {
            let mut st = self.st();
            let thread = st
                .thread
                .clone()
                .ok_or_else(|| invalid("no codex thread"))?;
            if st.turn.is_some() {
                return Err(RpcError::internal("a turn is already running"));
            }
            st.turn_seq += 1;
            st.turn = Some(Turn::new(st.turn_seq, tx));
            st.fg_items.clear();
            st.fg_procs.clear();
            let (approval, _, sandbox) = items::mode_policy(&st.mode);
            let mut req = json!({
                "threadId": thread, "input": input,
                "serviceTier": st.service_tier.as_deref().unwrap_or("default"),
                "approvalPolicy": approval, "sandboxPolicy": sandbox,
                "approvalsReviewer": items::mode_reviewer(&st.mode),
            });
            if let Some(profile) = st.collaboration() {
                req["collaborationMode"] = profile;
            }
            if let Some(m) = &st.model {
                req["model"] = json!(m);
            }
            if let Some(e) = &st.effort {
                req["effort"] = json!(e);
            }
            req
        };
        match self.app()?.request("turn/start", req).await {
            Err(e) => {
                self.st().turn = None;
                return Err(e);
            }
            Ok(r) => {
                if let Some(id) = r["turn"]["id"].as_str() {
                    self.turn_named(id, false);
                }
            }
        }
        rx.await
            .unwrap_or_else(|_| Err(RpcError::internal("codex app-server exited")))
    }

    /// The enabled skills Codex lists for the session's directory. A failed list
    /// leaves the prompt's mentions as written, rather than failing the prompt.
    async fn list_skills(&self) -> Vec<skills::Skill> {
        let cwd = self.st().cwd.clone().unwrap_or_default();
        let Ok(app) = self.app() else { return vec![] };
        match app.request("skills/list", json!({"cwds": [cwd]})).await {
            Ok(resp) => skills::from_list(&resp),
            Err(e) => {
                tracing::debug!(target: "paseo_agents::codex", "codex skills/list: {e}");
                vec![]
            }
        }
    }

    /// Codex's `UserInput`s for a prompt. A skill mention in user text becomes a
    /// `skill` input ahead of the prompt: that is how Codex loads the skill.
    async fn prompt_input(&self, blocks: &[Value]) -> Vec<Value> {
        if !skills::has_candidate(blocks) {
            return items::user_input(blocks);
        }
        let resolved = skills::resolve(blocks, &self.list_skills().await);
        let mut input: Vec<Value> = resolved
            .mentioned
            .iter()
            .map(skills::Skill::to_input)
            .collect();
        input.extend(items::user_input(&resolved.blocks));
        input
    }

    /// Codex named the running turn, in the `turn/start` answer or by
    /// `turn/started`: interrupt it if a cancel was waiting.
    fn turn_named(self: &Arc<Self>, id: &str, started: bool) {
        let deferred = {
            let mut st = self.st();
            let Some(t) = st.turn.as_mut() else { return };
            if t.id.is_none() {
                t.id = Some(id.to_string());
            }
            if started && t.started.is_none() {
                t.started = Some(id.to_string());
            }
            std::mem::take(&mut t.deferred)
        };
        if started {
            self.turn_changed.notify_waiters();
        }
        if deferred {
            self.interrupt();
        }
    }

    /// Interrupt the running turn, once at a time, without waiting on Codex.
    fn interrupt(self: &Arc<Self>) {
        let Ok(app) = self.app().cloned() else { return };
        let (thread, seq) = {
            let mut st = self.st();
            let Some(thread) = st.thread.clone() else {
                return;
            };
            let Some(t) = st.turn.as_mut().filter(|t| !t.interrupting) else {
                return;
            };
            t.interrupting = true;
            (thread, t.seq)
        };
        let this = self.clone();
        // Tracked, so the next prompt waits for the interrupted turn's cleanup.
        self.terminals.track(async move {
            this.interrupt_turn(&app, &thread, seq).await;
            if let Some(t) = this.st().turn.as_mut().filter(|t| t.seq == seq) {
                t.interrupting = false;
            }
        });
    }

    /// The running turn's `(started, id)` while it is turn `seq`.
    fn turn_ids(&self, seq: u64) -> Option<(Option<String>, Option<String>)> {
        let st = self.st();
        let t = st.turn.as_ref().filter(|t| t.seq == seq)?;
        Some((t.started.clone(), t.id.clone()))
    }

    /// Port of `requestForegroundInterrupt`. Codex answers `turn/interrupt`
    /// when the turn aborts, so the request has no timeout; the turn ends
    /// with `turn/completed`, which answers the prompt.
    async fn interrupt_turn(&self, app: &Arc<Conn>, thread: &str, seq: u64) {
        let mut named: Option<String> = None;
        let mut mismatch_retried = false;
        let mut startup_retried = false;
        loop {
            let Some((started, _)) = self.turn_ids(seq) else {
                return;
            };
            let saw_started = named.is_some() || started.is_some();
            let turn = named.clone().or(started).unwrap_or_default();
            let result = app
                .request(
                    "turn/interrupt",
                    json!({"threadId": thread, "turnId": turn}),
                )
                .await;
            let error = match result {
                Ok(_) => {
                    let target = Some(turn)
                        .filter(|t| !t.is_empty())
                        .or_else(|| self.turn_ids(seq).and_then(|(s, id)| s.or(id)));
                    if let Some(target) = target {
                        self.terminals.accepted(app, thread, &target);
                    }
                    return;
                }
                Err(e) => e,
            };
            // A Codex exit ends the turn as cancelled (AppSide::closed).
            if self.turn_ids(seq).is_none() || app.is_closed() {
                return;
            }
            if !mismatch_retried
                && let Some(actual) = active_turn_mismatch(&error)
                && actual != turn
            {
                mismatch_retried = true;
                named = Some(actual);
                continue;
            }
            if !already_idle(&error) {
                // A transient failure leaves the app-server running.
                tracing::warn!(target: "paseo_agents::codex", "codex turn/interrupt: {}", error.message);
                return;
            }
            if saw_started {
                // Codex has no turn left to interrupt: it ended.
                self.finish_interrupted(seq);
                return;
            }
            let wait = self.turn_changed.notified();
            tokio::pin!(wait);
            wait.as_mut().enable();
            match self.turn_ids(seq) {
                None => return,
                Some((Some(_), _)) if !mismatch_retried => {
                    mismatch_retried = true;
                    named = None;
                    continue;
                }
                Some((Some(_), _)) => {}
                Some((None, _)) if !startup_retried => {
                    // Older Codex refuses before `turn/started`; that is
                    // not an idle turn. Ask again once Codex names it.
                    wait.await;
                    if let Some((Some(_), _)) = self.turn_ids(seq) {
                        startup_retried = true;
                        named = None;
                        continue;
                    }
                    if self.turn_ids(seq).is_none() {
                        return;
                    }
                }
                Some((None, _)) => {}
            }
            tracing::warn!(target: "paseo_agents::codex", "codex turn/interrupt: {}", error.message);
            return;
        }
    }

    /// The app-server ended. Call before the turn is answered, so that no prompt sent on that
    /// answer reaches this adapter while it closes.
    fn close_runtime_end(&self) {
        if let Some(conn) = self.runtime.get().and_then(Weak::upgrade) {
            conn.mark_closed();
        }
    }

    /// End turn `seq` (any turn when `None`) as cancelled.
    fn finish_interrupted(&self, seq: impl Into<Option<u64>>) {
        let seq = seq.into();
        let t = {
            let mut st = self.st();
            if !st
                .turn
                .as_ref()
                .is_some_and(|t| seq.is_none_or(|s| t.seq == s))
            {
                return;
            }
            st.fg_items.clear();
            st.fg_procs.clear();
            st.output.clear();
            st.turn.take()
        };
        self.turn_changed.notify_waiters();
        if let Some(t) = t {
            let _ = t.done.send(Ok(json!({"stopReason": "cancelled"})));
        }
    }

    /// Port of `forceInterruptForegroundTurn`: stop the app-server's process
    /// group, SIGTERM then SIGKILL, and end the turn as cancelled once the
    /// exit is confirmed. The adapter ends with it; the runtime's next
    /// prompt resumes the thread in a new app-server.
    async fn force_cancel(&self) -> Result<Value, RpcError> {
        let app = self.app()?.clone();
        {
            let mut st = self.st();
            let Some(t) = st.turn.as_mut() else {
                return Ok(json!({}));
            };
            t.cancel = true;
        }
        tracing::debug!(target: "paseo_agents::codex", thread = ?self.st().thread, "force-stopping Codex app-server");
        if let Some(pid) = app.pid() {
            paseo_provider::procs::stop_group(pid, FORCE_GRACE).await;
        }
        app.kill().await;
        if tokio::time::timeout(FORCE_EXIT_WAIT, app.wait_for_process_exit())
            .await
            .is_err()
        {
            // The turn keeps its slot: no prompt may start beside a live turn.
            return Err(RpcError::internal("Codex app-server did not report exit"));
        }
        self.close_runtime_end();
        self.finish_interrupted(None);
        Ok(json!({}))
    }

    /// Answer the `session/prompt` of turn `id`.
    fn turn_done(&self, turn: &Value) {
        let id = turn["id"].as_str();
        let t = {
            let mut st = self.st();
            if !st
                .turn
                .as_ref()
                .is_some_and(|t| t.id.is_none() || t.id.as_deref() == id)
            {
                return;
            }
            st.fg_items.clear();
            st.fg_procs.clear();
            st.output.clear();
            st.denied.clear();
            st.turn.take()
        };
        self.turn_changed.notify_waiters();
        let Some(t) = t else { return };
        let res = match (turn["status"].as_str(), t.prompt) {
            (Some("interrupted"), _) => Ok(json!({"stopReason": "cancelled"})),
            (Some("failed"), _) => Err(failed_turn(&turn["error"], t.error)),
            (_, PromptOutcome::Rejected(reason)) => {
                let mut error = RpcError::internal(if reason.is_empty() {
                    DEFAULT_HOOK_REJECTION.to_owned()
                } else {
                    reason
                });
                error.data = Some(json!({"errorKind": "prompt_rejected"}));
                Err(error)
            }
            (Some("completed"), _) if !t.cancel && self.st().modes.enabled => {
                Ok(json!({"stopReason":"end_turn","codexProposal":t.proposal}))
            }
            _ => Ok(json!({"stopReason": "end_turn"})),
        };
        let _ = t.done.send(res);
    }

    fn set(&self, id: &str, value: &str) -> Result<Value, RpcError> {
        {
            let mut st = self.st();
            match id {
                "mode" => {
                    if !items::modes(st.supports_auto_review).any(|(m, _, _)| *m == value) {
                        return Err(invalid(format!("unknown mode {value}")));
                    }
                    st.mode = value.to_string();
                }
                "model" => {
                    if !st.models.is_empty() {
                        let (model, effort) = items::resolve_model_choice(
                            &st.models,
                            value,
                            st.model.as_deref(),
                            st.effort.as_deref(),
                        )
                        .map_err(invalid)?;
                        st.model = Some(model);
                        st.effort = effort;
                    } else {
                        st.model = Some(value.to_string());
                    }
                    st.service_tier = st.service_tier.as_deref().and_then(|v| st.resolve_speed(v));
                }
                "plan_mode" if st.modes.available() => {
                    st.modes.enabled = value.parse().map_err(|_| invalid("invalid plan_mode"))?;
                }
                "service_tier" => {
                    st.service_tier = Some(st.resolve_speed(value).ok_or_else(|| {
                        invalid(format!("unsupported Codex service tier {value}"))
                    })?);
                }
                "reasoning_effort" => {
                    let model = st.model.clone().unwrap_or_default();
                    if !items::effort_valid(&st.models, &model, value) {
                        return Err(invalid(format!("{model} has no reasoning effort {value}")));
                    }
                    st.effort = Some(value.to_string());
                }
                other => return Err(invalid(format!("unknown config option {other}"))),
            }
        }
        Ok(json!({"configOptions": self.config_options()}))
    }

    async fn steer(&self, params: &Value) -> Result<Value, RpcError> {
        let not_running = Ok(json!({"outcome": "promptRequired"}));
        let blocks = params["prompt"].as_array().cloned().unwrap_or_default();
        // Codex loads skills only at turn start (`turn/steer` ignores them), so a steer that
        // mentions one goes out as the next prompt, which starts a turn that loads it.
        if skills::has_candidate(&blocks) {
            let mentions = skills::resolve(&blocks, &self.list_skills().await).mentioned;
            if !mentions.is_empty() {
                return not_running;
            }
        }
        let input = items::user_input(&blocks);
        let deadline = Instant::now() + TURN_ID_WAIT;
        let (thread, turn) = loop {
            {
                let st = self.st();
                match (&st.thread, &st.turn) {
                    (Some(th), Some(Turn { id: Some(id), .. })) => break (th.clone(), id.clone()),
                    (Some(_), Some(_)) if Instant::now() < deadline => {}
                    _ => return not_running,
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let client_id = params["_meta"]["steering"]["steerId"]
            .as_str()
            .map_or_else(|| paseo_core::ids::new_id("steer"), str::to_owned);
        let req = json!({"threadId": thread, "input": input, "expectedTurnId": turn, "clientUserMessageId": client_id});
        match self.app()?.request("turn/steer", req).await {
            Ok(_) => Ok(json!({"outcome": "injected", "steerId": client_id})),
            // The turn ended (or is ending) under us: it goes as a prompt.
            Err(e) => {
                tracing::debug!(target: "paseo_agents::codex", "codex turn/steer: {e}");
                not_running
            }
        }
    }

    async fn tasks(&self) -> Result<Value, RpcError> {
        let thread = self.thread()?;
        let list = paged(
            self.app()?,
            "thread/backgroundTerminals/list",
            json!({"threadId": thread}),
        )
        .await?;
        let st = self.st();
        let tasks: Vec<Value> = list
            .iter()
            .filter(|t| {
                let item = t["itemId"].as_str().unwrap_or_default();
                let proc_ = t["processId"].as_str().unwrap_or_default();
                !st.fg_items.contains(item) && !st.fg_procs.contains(proc_)
            })
            .filter_map(|t| {
                Some(json!({
                    "id": t["processId"].as_str()?,
                    "kind": "shell",
                    "command": t["command"],
                    "cwd": t["cwd"],
                    "pid": t["osPid"],
                }))
            })
            .collect();
        Ok(json!({"tasks": tasks}))
    }

    async fn stop_task(&self, task: &str) -> Result<Value, RpcError> {
        let thread = self.thread()?;
        let r = self
            .app()?
            .request(
                "thread/backgroundTerminals/terminate",
                json!({"threadId": thread, "processId": task}),
            )
            .await?;
        if r["terminated"] != true {
            return Err(RpcError {
                code: TASK_NOT_FOUND,
                message: format!("no background task {task}"),
                data: None,
            });
        }
        Ok(json!({}))
    }
}

// ----- Codex's side: app-server notifications and requests -----

struct AppSide(Arc<Inner>);

#[async_trait]
impl Handler for AppSide {
    async fn notification(&self, _conn: &Arc<Conn>, method: &str, params: Value) {
        let i = &self.0;
        if method == "serverRequest/resolved" {
            if let Some(id) = params.get("requestId")
                && let Some(cancel) = paseo_core::lock(&i.pending_approvals).remove(&id.to_string())
            {
                cancel.cancel();
            }
            return;
        }
        // One thread per process; anything else (a subagent's) is not ours.
        if let Some(t) = params["threadId"].as_str()
            && i.st().thread.as_deref().is_some_and(|ours| ours != t)
        {
            return;
        }
        if let Some(app) = i.app.get()
            && params["threadId"]
                .as_str()
                .is_some_and(|id| i.st().thread.as_deref() == Some(id))
        {
            i.terminals.observe(app, method, &params);
        }
        // Plan items can be consumed by proposal handling below.
        match method {
            "item/started" | "item/completed" => i.st().accept_work(
                params.get("threadId"),
                params.get("turnId"),
                &params["item"],
            ),
            "codex/event/item_started" | "codex/event/item_completed" => {
                let msg = &params["msg"];
                if matches!(
                    msg["type"].as_str(),
                    Some("item_started" | "item_completed")
                ) {
                    let field = |camel: &str, snake: &str| {
                        params
                            .get(camel)
                            .or_else(|| params.get(snake))
                            .or_else(|| msg.get(camel))
                            .or_else(|| msg.get(snake))
                    };
                    i.st().accept_work(
                        field("threadId", "thread_id"),
                        field("turnId", "turn_id"),
                        &msg["item"],
                    );
                }
            }
            _ => {}
        }
        if i.st().proposal(method, &params) {
            return;
        }
        let compactions = i.st().compactions.observe(method, &params);
        if let Some(updates) = compactions {
            for update in updates {
                i.update(update).await;
            }
            return;
        }
        let may_change_tasks = may_change_tasks(method, &params);
        match method {
            "thread/tokenUsage/updated" => {
                let usage = &params["tokenUsage"];
                let last = &usage["last"];
                let positive = |v: &Value| v.as_u64().filter(|n| *n > 0);
                let used =
                    positive(&last["total_tokens"]).or_else(|| positive(&last["totalTokens"]));
                let size = positive(&usage["model_context_window"])
                    .or_else(|| positive(&usage["modelContextWindow"]));
                if used.is_some() || size.is_some() {
                    i.update(json!({"sessionUpdate":"paseo_codex_usage","usage":paseo_protocol::types::AgentUsage {
                        context_window_used_tokens:used, context_window_max_tokens:size,
                        input_tokens:last["inputTokens"].as_u64(),cached_input_tokens:last["cachedInputTokens"].as_u64(),output_tokens:last["outputTokens"].as_u64(),total_cost_usd:None,
                    }})).await;
                }
            }
            "hook/completed" => i.hook_completed(&params).await,
            "turn/started" => {
                if let Some(id) = params["turn"]["id"].as_str() {
                    i.turn_named(id, true);
                }
            }
            "turn/completed" => {
                let updates = i.st().compactions.finish();
                for update in updates {
                    i.update(update).await;
                }
                i.turn_done(&params["turn"]);
            }
            "error" => {
                if params["willRetry"] != true
                    && let Some(msg) = params["error"]["message"].as_str()
                    && let Some(t) = i.st().turn.as_mut()
                {
                    t.error = Some(msg.to_string());
                }
            }
            "item/agentMessage/delta" => i.delta(&params, "agent_message_chunk").await,
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                i.delta(&params, "agent_thought_chunk").await
            }
            "item/commandExecution/outputDelta" => i.output(&params).await,
            "turn/plan/updated" => i.update(items::plan(&params)).await,
            "item/started" => i.item(&params["item"], true).await,
            "item/completed" => i.item(&params["item"], false).await,
            _ => {}
        }
        // After the match, so the foreground sets it updated are what a re-list sees.
        if may_change_tasks {
            i.tasks_changed().await;
        }
    }

    async fn request(
        &self,
        _conn: &Arc<Conn>,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        let i = &self.0;
        let acp = i
            .acp
            .get()
            .ok_or_else(|| RpcError::internal("not connected"))?;
        let sid = i.st().thread.clone().unwrap_or_default();
        match method {
            "item/commandExecution/requestApproval"
            | "item/fileChange/requestApproval"
            | "item/permissions/requestApproval" => {
                let req = items::approval_request(&sid, method, &params);
                let outcome = i.ask_permission(acp, req).await;
                if method != "item/permissions/requestApproval"
                    && items::picked(&outcome) == Some("decline")
                    && let Some(item) = params["itemId"].as_str()
                {
                    let message = outcome["_meta"]["paseo"]["denyMessage"]
                        .as_str()
                        .unwrap_or(items::DENIED);
                    i.st().denied.insert(item.to_owned(), message.to_owned());
                }
                Ok(items::approval_reply(
                    method,
                    &params,
                    items::picked(&outcome),
                ))
            }
            "item/tool/requestUserInput" => {
                let form = items::user_input_form(&sid, &params);
                let reply = acp
                    .request("elicitation/create", form)
                    .await
                    .unwrap_or(Value::Null);
                Ok(items::user_input_answers(&params, &reply))
            }
            // An MCP approval, such as Computer Use asking to use an app: an allow or deny
            // with the persistence choices Codex offers, as TS's.
            "mcpServer/elicitation/request" => {
                let call_id = params["elicitationId"]
                    .as_str()
                    .map(String::from)
                    .unwrap_or_else(|| paseo_core::ids::new_id("mcp-elicitation"));
                let req = match items::mcp_elicitation_request(&sid, &call_id, &params) {
                    Ok(req) => req,
                    Err(reply) => return Ok(reply),
                };
                let outcome = i.ask_permission(acp, req).await;
                Ok(items::mcp_elicitation_reply(
                    &params,
                    items::picked(&outcome),
                ))
            }
            other => Err(RpcError::method_not_found(other)),
        }
    }

    /// Codex exited: end the turn and the runtime's connection.
    async fn closed(&self, conn: &Arc<Conn>) {
        let i = &self.0;
        i.close_runtime_end();
        let t = i.st().turn.take();
        i.turn_changed.notify_waiters();
        if let Some(t) = t {
            if t.cancel {
                // Stopped: TS settles the interrupted turn when Codex exits.
                let _ = t.done.send(Ok(json!({"stopReason": "cancelled"})));
                if let Some(acp) = i.acp.get() {
                    acp.kill().await;
                }
                return;
            }
            let tail = conn.stderr_tail();
            let msg = if tail.is_empty() {
                "codex app-server exited".to_string()
            } else {
                format!("codex app-server exited: {tail}")
            };
            let _ = t.done.send(Err(RpcError::internal(msg)));
        }
        if let Some(acp) = i.acp.get() {
            acp.kill().await;
        }
    }
}

/// Whether an app-server notification may have changed the background-terminal set: a command
/// started or ended (a foreground one that outlives its turn becomes a task), or a turn ended.
fn may_change_tasks(method: &str, params: &Value) -> bool {
    match method {
        "item/started" | "item/completed" => params["item"]["type"] == "commandExecution",
        "turn/completed" => true,
        _ => false,
    }
}

impl Inner {
    /// Ask the person about `req` (a `session/request_permission`) and return the runtime's
    /// outcome, `Null` when it failed or Codex resolved the request first
    /// (`serverRequest/resolved`).
    async fn ask_permission(&self, acp: &Arc<Conn>, req: Value) -> Value {
        let cancel = tokio_util::sync::CancellationToken::new();
        let request_id = paseo_provider::acp::request_id().map(|id| id.to_string());
        if let Some(id) = &request_id {
            paseo_core::lock(&self.pending_approvals).insert(id.clone(), cancel.clone());
        }
        let outcome = match acp
            .send_request_with_id("session/request_permission", req)
            .await
        {
            Ok((acp_id, reply)) => tokio::select! {
                result = reply => result.unwrap_or(Value::Null),
                _ = cancel.cancelled() => {
                    let _ = acp.notify("$/cancel_request", json!({"requestId": acp_id})).await;
                    Value::Null
                }
            },
            Err(_) => Value::Null,
        };
        if let Some(id) = request_id {
            paseo_core::lock(&self.pending_approvals).remove(&id);
        }
        outcome
    }

    /// Tell the runtime its session's background tasks may have changed.
    async fn tasks_changed(&self) {
        let Some(acp) = self.acp.get() else { return };
        let sid = self.st().thread.clone().unwrap_or_default();
        let _ = acp
            .notify(TASKS_CHANGED_METHOD, json!({"sessionId": sid}))
            .await;
    }

    async fn send_text(&self, id: &str, kind: &str, text: &str) {
        let mut update = items::text_chunk(kind, text);
        if kind == "agent_message_chunk"
            && let Some(turn) = self.st().turn.as_mut()
            && let Some(ids) = turn.answers.remove(id)
            && !ids.is_empty()
        {
            update["answerToSteers"] = json!(ids);
        }
        self.update(update).await;
    }

    async fn delta(&self, params: &Value, kind: &str) {
        let Some(text) = params["delta"].as_str().filter(|t| !t.is_empty()) else {
            return;
        };
        if let Some(id) = params["itemId"].as_str() {
            self.st().streamed.insert(id.to_string());
        }
        self.send_text(params["itemId"].as_str().unwrap_or_default(), kind, text)
            .await;
    }

    async fn output(&self, params: &Value) {
        let (Some(id), Some(delta)) = (params["itemId"].as_str(), params["delta"].as_str()) else {
            return;
        };
        let send = {
            let mut st = self.st();
            let now = Instant::now();
            let (buf, last) = st
                .output
                .entry(id.to_string())
                .or_insert_with(|| (String::new(), now.checked_sub(OUTPUT_EVERY).unwrap_or(now)));
            buf.push_str(delta);
            if buf.len() > OUTPUT_TAIL {
                let mut cut = buf.len() - OUTPUT_TAIL;
                while !buf.is_char_boundary(cut) {
                    cut += 1;
                }
                buf.drain(..cut);
            }
            (now.duration_since(*last) >= OUTPUT_EVERY).then(|| {
                *last = now;
                buf.clone()
            })
        };
        if let Some(out) = send {
            self.update(json!({
                "sessionUpdate": "tool_call_update", "toolCallId": id,
                "status": "in_progress", "content": items::text_content(&out),
            }))
            .await;
        }
    }

    async fn hook_completed(&self, params: &Value) {
        let run = &params["run"];
        if run["eventName"] != "userPromptSubmit"
            || !matches!(run["status"].as_str(), Some("blocked" | "stopped"))
        {
            return;
        }
        let Some(entries) = run["entries"].as_array() else {
            return;
        };
        let mut parts = Vec::new();
        for entry in entries {
            let (Some(kind), Some(text)) = (entry["kind"].as_str(), entry["text"].as_str()) else {
                return;
            };
            let text = text.trim();
            if matches!(kind, "feedback" | "stop" | "error") && !text.is_empty() {
                parts.push(text);
            }
        }
        let feedback = parts.join("\n\n");
        {
            let mut st = self.st();
            let Some(thread) = st.thread.as_deref() else {
                return;
            };
            if params["threadId"] != thread {
                return;
            }
            let Some(t) = st.turn.as_mut() else { return };
            let Some(id) = t.started.as_deref() else {
                return;
            };
            if params["turnId"] != id {
                return;
            }
            match &t.prompt {
                PromptOutcome::Accepted => {}
                PromptOutcome::Rejected(reason) if !reason.is_empty() => {}
                _ => t.prompt = PromptOutcome::Rejected(feedback.clone()),
            }
        }
        let message = if feedback.is_empty() {
            DEFAULT_HOOK_REJECTION
        } else {
            &feedback
        };
        self.update(json!({"sessionUpdate":"paseo_error", "message":message}))
            .await;
    }

    async fn item(&self, item: &Value, started: bool) {
        let id = item["id"].as_str().unwrap_or_default();
        match item["type"].as_str() {
            Some("userMessage") => {
                if !started && let Some(client) = item["clientId"].as_str() {
                    let steered = self.st().turn.as_mut().is_some_and(|turn| {
                        turn.consumed.push(client.to_owned());
                        true
                    });
                    if steered {
                        // TS records the message at Codex's echo of it (`handleUserMessageItem`).
                        self.update(json!({"sessionUpdate": STEER_CONSUMED, "steerId": client}))
                            .await;
                    }
                }
            }
            Some("agentMessage") if started => {
                if let Some(turn) = self.st().turn.as_mut()
                    && !turn.consumed.is_empty()
                {
                    turn.answers
                        .insert(id.to_owned(), std::mem::take(&mut turn.consumed));
                }
            }
            Some("reasoning") if started => {}
            Some(ty @ ("agentMessage" | "reasoning")) => {
                if self.st().streamed.remove(id) {
                    return;
                }
                let (kind, text) = if ty == "agentMessage" {
                    (
                        "agent_message_chunk",
                        item["text"].as_str().unwrap_or_default().to_string(),
                    )
                } else {
                    ("agent_thought_chunk", items::reasoning_text(item))
                };
                if !text.is_empty() {
                    self.send_text(id, kind, &text).await;
                }
            }
            ty => {
                if started && ty == Some("commandExecution") {
                    let mut st = self.st();
                    st.fg_items.insert(id.to_string());
                    if let Some(p) = item["processId"].as_str() {
                        st.fg_procs.insert(p.to_string());
                    }
                }
                let denied = if started {
                    None
                } else {
                    let mut st = self.st();
                    st.output.remove(id);
                    st.denied.remove(id)
                };
                if let Some(mut u) = items::tool_call(item, started) {
                    // Codex settles a declined item without a reason; keep the denial's.
                    if let Some(message) = denied
                        && u["status"] == "failed"
                    {
                        u["rawOutput"]["message"] = json!(message);
                    }
                    self.update(u).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{app_server_launch, failed_turn, may_change_tasks, paged};
    use async_trait::async_trait;
    use paseo_provider::acp::{Conn, Handler, Launch, RpcError};
    use serde_json::{Value, json};
    use std::sync::Arc;

    /// TS `keeps Paseo caller identity in the Codex shell policy` (create and
    /// resume both spawn through [`super::spawn`]).
    #[test]
    fn shell_policy_keeps_the_paseo_agent_id() {
        let id = "00000000-0000-4000-8000-000000000301";
        let launch = Launch {
            command: "codex".into(),
            args: vec!["app-server".into()],
            env: [("PASEO_AGENT_ID".to_string(), id.to_string())].into(),
            ..Default::default()
        };
        assert_eq!(
            app_server_launch(&launch).args,
            [
                "app-server".to_string(),
                "-c".into(),
                format!("shell_environment_policy.set.PASEO_AGENT_ID=\"{id}\""),
            ]
        );
        let side = Launch {
            env: Default::default(),
            ..launch
        };
        assert_eq!(app_server_launch(&side).args, ["app-server"]);
    }

    /// An app-server whose `model/list` answers each request's params.
    struct Pages(fn(&Value) -> Value);

    #[async_trait]
    impl Handler for Pages {
        async fn notification(&self, _: &Arc<Conn>, _: &str, _: Value) {}
        async fn closed(&self, _: &Arc<Conn>) {}
        async fn request(&self, _: &Arc<Conn>, _: &str, params: Value) -> Result<Value, RpcError> {
            Ok((self.0)(&params))
        }
    }

    async fn model_ids(list: fn(&Value) -> Value) -> Result<Vec<String>, RpcError> {
        let (app, _server) = Conn::in_process(
            Arc::new(Pages(|_| Value::Null)),
            Arc::new(Pages(list)),
            None,
        );
        let models = paged(&app, "model/list", json!({})).await?;
        Ok(models
            .iter()
            .map(|m| m["id"].as_str().unwrap_or_default().to_string())
            .collect())
    }

    /// TS `codex-model-pages.test.ts`: "the Codex catalog follows
    /// model/list cursors and includes each model once".
    #[tokio::test]
    async fn model_list_follows_cursors_and_includes_each_model_once() {
        let ids = model_ids(|p| {
            if p["cursor"] == "page-two" {
                json!({"data": [{"id": "first"}, {"id": "second"}], "nextCursor": null})
            } else {
                json!({"data": [{"id": "first"}], "nextCursor": "page-two"})
            }
        })
        .await
        .expect("the pages read");
        assert_eq!(ids, ["first", "second"]);
    }

    /// TS `codex-model-pages.test.ts`: "a repeating model/list cursor fails
    /// instead of looping".
    #[tokio::test]
    async fn a_repeating_model_list_cursor_fails_instead_of_looping() {
        let e = model_ids(|_| json!({"data": [{"id": "first"}], "nextCursor": "again"}))
            .await
            .expect_err("a repeated cursor fails");
        assert!(e.message.contains("repeated a cursor"), "{}", e.message);
    }

    /// TS `codex-app-server-agent.test.ts` "forwards only the failure
    /// variant of $info as the turn_failed code": the variant is the code,
    /// shown as TS `formatTurnFailedMessage` shows it.
    #[test]
    fn a_failed_turn_names_only_its_failure_variant() {
        let cases = [
            (
                json!({"httpConnectionFailed": {"httpStatusCode": 503}}),
                Some("httpConnectionFailed"),
            ),
            (json!("serverOverloaded"), Some("serverOverloaded")),
            (Value::Null, None),
            (json!({}), None),
            (json!({"one": 1, "two": 2}), None),
        ];
        for (info, code) in cases {
            let e = failed_turn(
                &json!({"message": "Request failed.", "codexErrorInfo": info}),
                None,
            );
            let want = match code {
                Some(c) => format!("Request failed.\n\ncode: {c}"),
                None => "Request failed.".into(),
            };
            assert_eq!(e.message, want, "{info}");
        }
    }

    #[test]
    fn a_failed_turn_keeps_codex_error_info() {
        let limit = json!({"message": "You've hit your usage limit.", "codexErrorInfo": "usageLimitExceeded"});
        let e = failed_turn(&limit, None);
        assert_eq!(
            e.message,
            "You've hit your usage limit.\n\ncode: usageLimitExceeded"
        );
        assert_eq!(e.unavailable(), Some("usage_limit"));
        let plain = failed_turn(&json!({"message": "boom", "codexErrorInfo": null}), None);
        assert_eq!((plain.data, plain.message.as_str()), (None, "boom"));
        let notified = failed_turn(&Value::Null, Some("from the error notification".into()));
        assert_eq!(notified.message, "from the error notification");
    }

    #[test]
    fn command_starts_and_ends_and_turn_ends_may_change_tasks() {
        let cmd = json!({"item": {"type": "commandExecution", "id": "c1"}});
        assert!(may_change_tasks("item/started", &cmd));
        assert!(may_change_tasks("item/completed", &cmd));
        assert!(may_change_tasks("turn/completed", &json!({"turn": {}})));
    }

    #[test]
    fn other_items_and_deltas_do_not_change_tasks() {
        let msg = json!({"item": {"type": "agentMessage", "id": "m1"}});
        assert!(!may_change_tasks("item/started", &msg));
        assert!(!may_change_tasks("item/completed", &msg));
        assert!(!may_change_tasks(
            "item/commandExecution/outputDelta",
            &json!({})
        ));
        assert!(!may_change_tasks("turn/started", &json!({})));
    }
}
