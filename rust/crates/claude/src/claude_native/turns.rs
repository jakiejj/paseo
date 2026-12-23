//! The turns of `ClaudeAgentSession` (agent.ts), with the parts of rs-worker.ts that report
//! them: who owns a turn and how it ends, interrupting and steering, the CLI process and its
//! exit, background work, and when the runtime may be stopped.
//!
//! JavaScript runs each of these steps without interruption. Here a step is a function on
//! [`St`], run by [`Inner::with`] under one lock. It queues what it sends ([`Out`], and the
//! CLI's own queue), so frames keep the order of the steps.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::{Arc, Weak};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use super::catalog::Catalog;
use super::launch::warnings;
use super::worker_events::Event;
use super::{CliSide, Inner, St, launch, now_ms, random_uuid, turn_error, turn_text};
use paseo_provider::acp::{Conn, RpcError};

/// How long `awaitWithTimeout` waits for an interrupt.
const INTERRUPT_WAIT: Duration = Duration::from_secs(3);
/// How long `stopBackgroundWork` waits for the task to end.
const STOP_WAIT: Duration = Duration::from_secs(15);
/// `terminateWithTreeKill`'s graceful and forced waits.
const GRACE: Duration = Duration::from_secs(2);
const RETIRE_WAIT: Duration = Duration::from_secs(4);
/// `MAX_RECENT_STDERR_CHARS` and `STDERR_FLUSH_WAIT_MS`.
const RECENT_STDERR: usize = 4000;
const STDERR_FLUSH: Duration = Duration::from_millis(150);
/// What the SDK rejects a control request with when its query closes.
const QUERY_CLOSED: &str = "Query closed before response received";
const SESSION_CLOSED: &str = "Claude session is closed";

pub(super) type Reply = Result<Value, RpcError>;
/// A finished launch, with its generation if that query has already ended.
type Launched = Result<Option<u64>, String>;

pub(super) fn mode_update(mode: &str) -> Value {
    json!({"sessionUpdate": "current_mode_update", "currentModeId": mode})
}
/// The answer to a control request: its response, or the CLI's error.
pub(super) type Answer = oneshot::Receiver<Result<Value, String>>;

/// What goes to the runtime, in order.
pub(super) enum Out {
    Update(Value),
    /// Show a permission ask. Its reply goes to [`Inner::answered`].
    Ask {
        id: String,
        method: &'static str,
        params: Value,
    },
    /// Take back an ask, if it was shown.
    Withdraw(String),
    /// Everything before this was sent.
    Barrier(oneshot::Sender<()>),
}

/// The running CLI and its input queue (`query` and `input` in agent.ts).
pub(super) struct Query {
    pub(super) conn: Arc<Conn>,
    pub(super) generation: u64,
    to_cli: mpsc::UnboundedSender<Value>,
    /// Its setup finished, so its messages are read (`startQueryPump`).
    pumping: bool,
    /// It ended before that, with the error the pump will throw.
    pub(super) ended: Option<Option<String>>,
    /// `supportedCommands`: known once `initialize` is answered.
    commands: Option<Vec<Value>>,
    /// Closes with this query, for [`Inner::exit_handled`].
    gone: watch::Sender<()>,
}

pub(super) struct Foreground {
    id: String,
    /// The prompt's message, which Claude reports through `command_lifecycle`.
    uuid: String,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Unstarted {
    Prompt,
    Steer,
}

/// How the runtime's prompt ended (`runProviderTurn`).
enum Ended {
    Returned,
    Threw(String),
}

/// The turn state of `ClaudeAgentSession` and `WorkerSession`. The names are agent.ts's.
#[derive(Default)]
pub(super) struct Turns {
    pub(super) query: Option<Query>,
    /// The process whose exit still matters (`childProcess`).
    pub(super) child: Option<u64>,
    /// The query that owns the current turn (`activeForegroundQuery`).
    active_query: Option<u64>,
    /// The callers waiting for the launch in flight (`queryStart`).
    launching: Option<Vec<oneshot::Sender<Launched>>>,
    foreground: Option<Foreground>,
    autonomous: Option<String>,
    notification_turn: Option<String>,
    main_in_flight: bool,
    interrupt_abort: bool,
    /// Messages Claude has not started, in the order sent.
    unstarted: Vec<(String, Unstarted)>,
    withheld_reply: Vec<Value>,
    has_assistant_text: bool,
    /// The turn and the code of the error Claude last reported.
    pending_error: Option<(String, String)>,
    namespace: String,
    ordinal: u64,
    /// `backgroundStops`: the stops waiting for their task's end.
    stops: HashMap<String, oneshot::Sender<String>>,
    /// The end of the last process's stderr, once it is gone.
    last_stderr: String,

    // WorkerSession.
    busy: bool,
    /// `startTurn` has not returned, so the prompt cannot be answered yet.
    starting: bool,
    prompt_turn: String,
    ended: Option<Ended>,
    reply: Option<oneshot::Sender<Reply>>,
    failure_code: Option<String>,
    /// An event was sent, so the runtime's idleness is due a look (`refreshSafety`).
    probe: bool,
    commands_requested: bool,
    commands_due: bool,
    /// The resume metadata last published.
    resume_metadata: Value,
    listed_children: Value,
}

impl Turns {
    fn turn_id(&self) -> Option<&str> {
        self.foreground
            .as_ref()
            .map(|f| f.id.as_str())
            .or(self.autonomous.as_deref())
    }

    pub(super) fn owns(&self, generation: u64) -> bool {
        self.query
            .as_ref()
            .is_some_and(|q| q.generation == generation)
    }
}

fn chunk(text: &str) -> Value {
    json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}})
}

/// A result's `errors`, those that are strings.
fn errors(msg: &Value) -> Vec<String> {
    msg["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e.as_str().map(String::from))
        .collect()
}

/// Port of `readClaudeCommandLifecycle` (agent.ts): the message's uuid and state.
fn command_lifecycle(msg: &Value) -> Option<(&str, &str)> {
    let state = msg["state"].as_str()?;
    (msg["type"] == "command_lifecycle"
        && ["queued", "started", "completed", "cancelled"].contains(&state))
    .then_some((msg["command_uuid"].as_str()?, state))
}

/// Port of `extractSessionIdRaw` (agent.ts), trimmed.
fn session_id_of(msg: &Value) -> Option<String> {
    let raw = [&msg["session_id"], &msg["sessionId"], &msg["session"]["id"]]
        .into_iter()
        .find_map(Value::as_str)?;
    Some(super::js::trim(raw).to_string()).filter(|s| !s.is_empty())
}

/// Port of `toSdkUserMessage` (agent.ts). The text and images are the worker's `prompt` schema.
fn user_message(prompt: &Value, session_id: &str) -> Result<(String, Value), RpcError> {
    let invalid = || turn_error("Invalid Claude request parameters", None);
    let given = prompt
        .as_array()
        .filter(|b| !b.is_empty())
        .ok_or_else(invalid)?;
    let mut blocks = vec![];
    for b in given {
        blocks.push(match b["type"].as_str() {
            Some("text") => turn_text::Block::Text(b["text"].as_str().ok_or_else(invalid)?),
            Some("image") if b["data"].is_string() => turn_text::Block::Image {
                mime_type: b["mimeType"].as_str().ok_or_else(invalid)?,
            },
            _ => return Err(invalid()),
        });
    }
    let content: Vec<Value> = turn_text::content_order(&blocks)
        .into_iter()
        .map(|i| match blocks[i] {
            turn_text::Block::Text(text) => json!({"type": "text", "text": text}),
            turn_text::Block::Image { mime_type } => json!({"type": "image", "source": {
                "type": "base64", "media_type": mime_type, "data": given[i]["data"]}}),
        })
        .collect();
    let uuid = random_uuid();
    let message = json!({
        "type": "user",
        "session_id": session_id,
        "message": {"role": "user", "content": content},
        "parent_tool_use_id": null,
        "uuid": uuid,
    });
    Ok((uuid, message))
}

/// Port of `claudeConfigDir` (project-dir.ts), for the CLI's environment.
pub(super) fn config_dir(env: &std::collections::BTreeMap<String, String>) -> String {
    let var = |name: &str| env.get(name).cloned().or_else(|| std::env::var(name).ok());
    var("CLAUDE_CONFIG_DIR")
        .unwrap_or_else(|| format!("{}/.claude", var("HOME").unwrap_or_default()))
}

impl St {
    pub(super) fn send(&self, out: Out) {
        if let Some(tx) = &self.out {
            let _ = tx.send(out);
        }
    }

    /// Queues a line for the running CLI. False without one.
    pub(super) fn to_cli(&self, message: Value) -> bool {
        self.turns
            .query
            .as_ref()
            .is_some_and(|q| q.to_cli.send(message).is_ok())
    }

    /// A control request to the query `generation`, queued now and answered later.
    pub(super) fn request(&mut self, generation: u64, request: Value) -> Answer {
        let (tx, rx) = oneshot::channel();
        // A query that ended during its launch answers nothing either.
        let ended = self.turns.query.as_ref().is_some_and(|q| q.ended.is_some());
        if ended || !self.turns.owns(generation) {
            let _ = tx.send(Err(QUERY_CLOSED.into()));
            return rx;
        }
        self.control_seq += 1;
        let id = format!("paseo_{}", self.control_seq);
        self.controls.insert(id.clone(), (generation, tx));
        self.to_cli(json!({"type": "control_request", "request_id": id, "request": request}));
        rx
    }

    fn fail_controls(&mut self, generation: u64, error: &str) {
        let ids: Vec<_> = self
            .controls
            .iter()
            .filter(|(_, (g, _))| *g == generation)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some((_, tx)) = self.controls.remove(&id) {
                let _ = tx.send(Err(error.into()));
            }
        }
    }

    // ---- What the runtime sees.

    /// Port of `notifySubscribers` (agent.ts) and `WorkerSession.observe` (rs-worker.ts).
    pub(super) fn emit(&mut self, event: Event) {
        let turn = self.turns.turn_id().map(String::from);
        let terminal = event.terminal();
        if terminal {
            self.end_turn_hooks();
            if let Some(id) = &turn {
                for update in self.timeline.finish_run(id) {
                    self.emit(Event::Update(update));
                }
            }
        }
        if event == Event::TurnStarted {
            self.timeline.begin_turn();
            self.request_commands();
        }
        let t = &mut self.turns;
        if let Event::TurnFailed { code, .. } = &event
            && t.busy
            && !(turn.is_some()
                && self.events.active_turn().is_some()
                && turn.as_deref() != self.events.active_turn())
        {
            t.failure_code = code.clone();
        }
        // `runProviderTurn`: the prompt ends with its own turn's first terminal.
        if t.busy && t.ended.is_none() && turn.as_ref().is_none_or(|id| *id == t.prompt_turn) {
            t.ended = match &event {
                Event::TurnCompleted | Event::TurnCanceled => Some(Ended::Returned),
                Event::TurnFailed { error, .. } => Some(Ended::Threw(error.clone())),
                _ => None,
            };
        }
        self.events.observe(event, turn.as_deref(), now_ms());
        // Another turn's end leaves the active turn as it is.
        if terminal && self.events.active_turn().is_none() {
            self.timeline.end_turn();
        }
        self.send_events();
        self.publish_resume_metadata();
        self.turns.probe = true;
    }

    /// `permission_resolved`, with the row a denial or a plan's approval settles its call with.
    pub(super) fn emit_answer(&mut self, row: Option<Value>) {
        if let Some(row) = &row {
            self.timeline.settle(row);
        }
        self.emit(row.map_or(Event::Unseen, Event::Update));
    }

    fn send_events(&mut self) {
        for update in std::mem::take(&mut self.events.sent) {
            self.send(Out::Update(update));
        }
    }

    /// Port of `refreshSafety` (rs-worker.ts), `isRuntimeIdle` and `isRuntimeSafeToStop`.
    fn refresh_safety(&mut self) {
        let idle = self.runtime_idle() && !self.turns.busy;
        self.events
            .set_can_stop(idle && self.decisions.can_stop_runtime(), idle);
        self.send_events();
    }

    fn runtime_idle(&self) -> bool {
        let t = &self.turns;
        t.foreground.is_none()
            && t.autonomous.is_none()
            && !t.main_in_flight
            && t.unstarted.is_empty()
            && self.permissions.is_empty()
    }

    /// The end of a step. JavaScript's `setImmediate` probes once the step's events are out, and
    /// `sendPrompt` answers once its turn ended.
    fn tick(&mut self) {
        if !self.turns.starting
            && let Some(ended) = self.turns.ended.take()
        {
            let reply = self.prompt_reply(ended);
            self.events.set_foreground(false);
            self.turns.busy = false;
            self.turns.probe = false;
            self.refresh_safety();
            self.publish_resume_metadata();
            if let Some(tx) = self.turns.reply.take() {
                let _ = tx.send(reply);
            }
        } else if std::mem::take(&mut self.turns.probe) && !self.closed {
            self.refresh_safety();
        }
    }

    /// `sendPrompt`'s answer (rs-worker.ts), and `run`'s last check (agent.ts).
    fn prompt_reply(&mut self, ended: Ended) -> Reply {
        let bound = self.session.as_ref().is_some_and(|s| s.claude_id.is_some());
        let error = match ended {
            Ended::Threw(error) => Some(error),
            Ended::Returned if !bound => Some("Session ID not set after run completed".into()),
            Ended::Returned => None,
        };
        match error {
            _ if self.events.cancelled() => Ok(json!({"stopReason": "cancelled"})),
            Some(e) => Err(turn_error(
                e,
                self.turns.failure_code.clone().filter(|c| !c.is_empty()),
            )),
            None => Ok(json!({"stopReason": "end_turn"})),
        }
    }

    /// One runtime safety frame. True when the background inventory changed.
    pub(super) fn safety(&mut self, input: Value) -> bool {
        let mut update = json!({
            "sessionUpdate": "paseo_claude_runtime_safety",
            "input": input,
            "at": now_ms(),
        });
        let labels = self.labels.take_fresh();
        if !labels.is_empty() {
            update["labels"] = Value::Object(labels);
        }
        let changed = self.decisions.apply(&update);
        self.send(Out::Update(update));
        changed
    }

    /// The background tasks as `ClaudeWorkerEvents.replaceTasks` lists them.
    fn emit_tasks(&mut self) {
        let items = self
            .decisions
            .inventory()
            .iter()
            .filter_map(|item| {
                let real = self.decisions.detail(item)?;
                let kind = match item.kind.as_str() {
                    kind @ ("shell" | "monitor") => kind,
                    _ => "other",
                };
                let mut task = json!({
                    "id": real.id,
                    "kind": kind,
                    "canStop": item.can_stop,
                    "safetyId": item.id,
                });
                if let Some(d) = real.description {
                    task["description"] = json!(d);
                }
                if let Some(c) = real.command {
                    task["command"] = json!(c);
                }
                Some(task)
            })
            .collect();
        self.emit(Event::Tasks(items));
    }

    /// The children changed: an event with the list the inventory shows now.
    ///
    /// Children hook: call this (or [`St::emit_children`]) after any step that may change
    /// `St::children`. [`WorkerEvents`](super::worker_events::WorkerEvents) holds the runtime
    /// while a listed child runs, and sends the inventory in order with the turn's other frames.
    fn children_event(&mut self) -> Option<Event> {
        let listed = json!(self.children.listed());
        if listed == self.turns.listed_children {
            return None;
        }
        self.turns.listed_children = listed.clone();
        Some(Event::Subagents(match listed {
            Value::Array(list) => list,
            _ => vec![],
        }))
    }

    pub(super) fn emit_children(&mut self) {
        if let Some(event) = self.children_event() {
            self.emit(event);
        }
    }

    // ---- Resume metadata.

    /// Port of `publishResumeMetadata` (rs-worker.ts).
    pub(super) fn publish_resume_metadata(&mut self) {
        if self.closed {
            return;
        }
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let metadata = session.resume_metadata();
        if metadata == self.turns.resume_metadata {
            return;
        }
        self.turns.resume_metadata = metadata.clone();
        self.send(Out::Update(
            json!({"sessionUpdate": "paseo_resume_metadata", "metadata": metadata}),
        ));
    }

    /// What the session opened with, which the runtime already stores.
    pub(super) fn opened(&mut self) {
        if let Some(s) = self.session.as_mut() {
            self.turns.resume_metadata = s.resume_metadata();
        }
        self.turns.namespace = random_uuid();
        let listed = json!(self.children.listed());
        self.events
            .restore(listed.as_array().cloned().unwrap_or_default());
        self.turns.listed_children = listed;
        self.turns.probe = true;
        self.tick();
    }

    // ---- Commands.

    /// Port of `publishCommands` (rs-worker.ts): once, with the first turn.
    fn request_commands(&mut self) {
        if !self.turns.commands_requested {
            self.turns.commands_requested = true;
            self.turns.commands_due = true;
            self.publish_commands();
        }
    }

    /// Port of `listCommands` (agent.ts), once Claude answered `initialize`.
    pub(super) fn publish_commands(&mut self) {
        let t = &mut self.turns;
        let Some(commands) = t.query.as_ref().and_then(|q| q.commands.as_ref()) else {
            return;
        };
        if !t.commands_due {
            return;
        }
        t.commands_due = false;
        let names: Vec<String> = commands
            .iter()
            .filter_map(|c| c["name"].as_str().map(String::from))
            .collect();
        let list: Vec<Value> = turn_text::command_names(&names)
            .iter()
            .map(
                |name| match commands.iter().find(|c| c["name"] == name.as_str()) {
                    Some(c) => {
                        let mut out = json!({
                            "name": name,
                            "input": {},
                            "_meta": {"kind": turn_text::command_kind(name)},
                        });
                        if let Some(d) = c.get("description") {
                            out["description"] = d.clone();
                        }
                        if let Some(hint) = c.get("argumentHint") {
                            out["input"]["hint"] = hint.clone();
                        }
                        out
                    }
                    None => json!({
                        "name": name,
                        "description": "Rewind tracked files to a previous user message",
                        "input": {"hint": "[user_message_uuid]"},
                        "_meta": {},
                    }),
                },
            )
            .collect();
        self.send(Out::Update(
            json!({"sessionUpdate": "available_commands_update", "availableCommands": list}),
        ));
    }

    // ---- Turns.

    fn next_turn_id(&mut self, owner: &str) -> String {
        self.turns.ordinal += 1;
        format!(
            "{owner}-turn-{}-{}",
            self.turns.namespace, self.turns.ordinal
        )
    }

    /// Area hook: a turn begins, before `turn_started`.
    fn begin_turn_hooks(&mut self) {
        self.metrics.begin_turn();
    }

    /// Area hook: a turn ends, before its terminal event.
    fn end_turn_hooks(&mut self) {}

    /// Port of `flushPendingToolCalls` (agent.ts).
    fn flush_pending(&mut self) {
        for update in self.timeline.flush_turn() {
            self.emit(Event::Update(update));
        }
        self.children.cancel_foreground(now_ms());
        self.emit_children();
    }

    pub(super) fn cwd(&self) -> String {
        self.session
            .as_ref()
            .map(|s| s.cwd.clone())
            .unwrap_or_default()
    }

    /// Port of `finishForegroundTurn` (agent.ts).
    fn finish_foreground(&mut self, event: Event) {
        if event != Event::TurnCompleted {
            self.flush_pending();
        }
        self.emit(event);
        self.clear_turn();
    }

    /// The foreground turn is over, or the autonomous one when there is none.
    fn clear_turn(&mut self) {
        let t = &mut self.turns;
        if t.foreground.take().is_none() {
            t.autonomous = None;
        }
        t.active_query = None;
        t.has_assistant_text = false;
    }

    /// Port of `dispatchEvents` (agent.ts).
    fn dispatch(&mut self, events: Vec<Event>) {
        let mut terminal = false;
        for event in events {
            terminal |= event.terminal();
            self.emit(event);
        }
        if terminal {
            self.clear_turn();
        }
    }

    /// Port of `startAutonomousTurn` (agent.ts).
    fn start_autonomous(&mut self) {
        if self.turns.autonomous.is_some() {
            return;
        }
        let id = match self.turns.notification_turn.take() {
            Some(id) => id,
            None => self.next_turn_id("autonomous"),
        };
        let t = &mut self.turns;
        t.autonomous = Some(id);
        t.active_query = t.query.as_ref().map(|q| q.generation);
        t.has_assistant_text = false;
        self.begin_turn_hooks();
        self.emit(Event::TurnStarted);
    }

    /// Port of `completeAutonomousTurn` (agent.ts).
    fn complete_autonomous(&mut self) {
        if self.turns.autonomous.is_none() {
            return;
        }
        self.emit(Event::TurnCompleted);
        let t = &mut self.turns;
        t.autonomous = None;
        t.active_query = None;
        t.has_assistant_text = false;
    }

    /// Port of `buildTurnFailedEvent` (agent.ts).
    fn turn_failed(&mut self, message: &str) -> Event {
        let id = self
            .session
            .as_ref()
            .and_then(|s| s.claude_id.clone())
            .unwrap_or_default();
        let failure =
            turn_text::turn_failure(message, &self.recent_stderr(), &id, &self.config_dir);
        if failure.missing_session {
            self.turns.last_stderr.clear();
        }
        Event::TurnFailed {
            error: failure.error,
            code: failure.code,
        }
    }

    fn recent_stderr(&self) -> String {
        let text = match &self.turns.query {
            Some(q) => q.conn.stderr_text(),
            None => self.turns.last_stderr.clone(),
        };
        let units: Vec<u16> = text.trim().encode_utf16().collect();
        String::from_utf16_lossy(&units[units.len().saturating_sub(RECENT_STDERR)..])
    }

    /// Port of `failActiveTurns` (agent.ts).
    fn fail_active_turns(&mut self, message: &str) {
        let failure = self.turn_failed(message);
        self.flush_pending();
        if self.turns.foreground.is_some() {
            self.finish_foreground(failure);
        } else if self.turns.autonomous.is_some() {
            self.dispatch(vec![failure]);
        }
    }

    /// The start of `sendPrompt` (rs-worker.ts) and `startTurn` (agent.ts). Returns the message
    /// to send once Claude runs.
    fn begin_prompt(&mut self, prompt: &Value) -> Result<(String, Value), RpcError> {
        if self.turns.busy {
            return Err(turn_error("Claude prompt already active", None));
        }
        let session_id = self
            .session
            .as_ref()
            .and_then(|s| s.claude_id.clone())
            .unwrap_or_default();
        let (uuid, message) = user_message(prompt, &session_id)?;
        self.turns.busy = true;
        self.turns.starting = true;
        self.turns.ended = None;
        self.turns.failure_code = None;
        self.events.set_foreground(true);
        self.events.set_can_stop(false, false);
        self.send_events();

        self.turns.prompt_turn.clear();
        self.complete_autonomous();
        let id = self.next_turn_id("foreground");
        let t = &mut self.turns;
        t.prompt_turn = id.clone();
        t.foreground = Some(Foreground {
            id,
            uuid: uuid.clone(),
        });
        t.notification_turn = None;
        t.has_assistant_text = false;
        t.withheld_reply.clear();
        t.unstarted.push((uuid.clone(), Unstarted::Prompt));
        self.begin_turn_hooks();
        self.emit(Event::TurnStarted);
        Ok((uuid, message))
    }

    /// The rest of `startTurn`, once Claude runs or failed to start.
    fn send_prompt(&mut self, uuid: &str, message: Value, launched: Result<u64, String>) {
        self.turns.starting = false;
        let ours = self
            .turns
            .foreground
            .as_ref()
            .is_some_and(|f| f.uuid == uuid);
        let launched = launched.and_then(|generation| {
            if !ours || self.turns.owns(generation) {
                Ok(generation)
            } else {
                Err("Claude session input stream not initialized".into())
            }
        });
        match launched {
            // Stopped while Claude was still starting up: withdrawn by never sending it.
            Ok(_) if !ours => self.forget_unstarted(uuid),
            Ok(generation) => {
                self.turns.active_query = Some(generation);
                self.safety(json!({"type": "prompt_sent"}));
                self.to_cli(message);
                // `emitSubmittedUserMessage`: the runtime saved the prompt itself.
                self.emit(Event::Unseen);
            }
            Err(e) => {
                self.forget_unstarted(uuid);
                let failure = self.turn_failed(&e);
                self.finish_foreground(failure);
            }
        }
    }

    fn forget_unstarted(&mut self, uuid: &str) {
        self.turns.unstarted.retain(|(id, _)| id != uuid);
    }

    /// Port of `steerActiveTurn` and `enqueueSteer` (agent.ts), as the worker calls them. The
    /// worker never sets `clearPendingPermissions`, so a steer leaves the asks pending.
    pub(super) fn steer(&mut self, prompt: &Value) -> Reply {
        // The runtime owns fallback delivery. Starting a new turn here would bypass its queue.
        let unavailable = || Ok(json!({"outcome": "promptRequired"}));
        let Some(expected) = self.events.active_turn().map(String::from) else {
            return unavailable();
        };
        let session_id = self
            .session
            .as_ref()
            .and_then(|s| s.claude_id.clone())
            .unwrap_or_default();
        let (uuid, mut message) = user_message(prompt, &session_id)?;
        let live = self.turns.query.as_ref().map(|q| q.generation);
        if self.turns.turn_id() != Some(expected.as_str())
            || live.is_none()
            || self.turns.active_query != live
        {
            return unavailable();
        }
        // Claude Code holds a `next` message until the current step ends.
        message["priority"] = json!("next");
        self.turns.unstarted.push((uuid, Unstarted::Steer));
        self.to_cli(message);
        Ok(json!({"outcome": "injected"}))
    }

    // ---- The CLI's messages.

    /// `handlePumpedMessage` (agent.ts), in the order the CLI printed them.
    pub(super) fn pumped(self: &mut St, inner: &Arc<Inner>, generation: u64, msg: &Value) {
        if self.closed || !self.turns.owns(generation) {
            return;
        }
        let input = self.labels.input(msg);
        let tasks_changed = input.is_some_and(|input| self.safety(input));
        if msg["type"] == "system"
            && msg["subtype"] == "commands_changed"
            && let Some(commands) = msg["commands"].as_array()
            && let Some(q) = &mut self.turns.query
        {
            q.commands = Some(commands.clone());
        }
        if msg["type"] == "system"
            && msg["subtype"] == "task_notification"
            && let Some(stop) = msg["task_id"]
                .as_str()
                .and_then(|id| self.turns.stops.remove(id))
        {
            let _ = stop.send(msg["status"].as_str().unwrap_or_default().into());
        }
        if self.missing_resumed_conversation(inner, msg) {
            return;
        }
        // Paseo publishes the prompts it submits. The replay stream supplies the prompt of a
        // turn submitted by a Claude Code plugin.
        if !(msg["type"] == "user" && msg["isReplay"] == true && msg["origin"]["kind"] != "plugin")
        {
            self.route(msg, &inner.catalog);
        }
        if tasks_changed {
            self.emit_tasks();
        }
    }

    /// Port of `routeSdkMessage` (agent.ts).
    fn route(&mut self, msg: &Value, catalog: &Catalog) {
        let system = msg["type"] == "system";
        let init = system && msg["subtype"] == "init";
        let result = msg["type"] == "result";
        // consumeSessionStateChange
        if system && msg["subtype"] == "session_state_changed" {
            if msg["state"] == "idle" {
                self.turns.main_in_flight = false;
                self.complete_autonomous();
            }
            return;
        }
        // observeMainTurnBracket
        let started = command_lifecycle(msg).is_some_and(|(_, state)| state == "started");
        if result {
            self.turns.main_in_flight = false;
        } else if init {
            self.turns.main_in_flight = true;
            // An interrupt that landed after its turn had ended gets no result, and the leftover
            // flag would swallow this turn's.
            self.turns.interrupt_abort = false;
        } else if started {
            self.turns.main_in_flight = true;
        }
        // observeNotificationTurn
        if self.turns.turn_id().is_none() {
            if system && msg["subtype"] == "task_notification" {
                if !self
                    .children
                    .owner(msg["task_id"].as_str(), msg["tool_use_id"].as_str())
                {
                    self.turns.notification_turn = Some(self.next_turn_id("autonomous"));
                }
            } else if started {
                self.turns.notification_turn = None;
            }
        }
        // shouldSuppressStaleResult: the cancel already ended the turn.
        if result {
            let failed = msg["subtype"] != "success";
            if std::mem::take(&mut self.turns.interrupt_abort) && failed {
                return;
            }
            if failed && turn_text::is_abort_error(&errors(msg)) {
                return;
            }
        }
        let foreground = self.turns.foreground.is_some();
        if init && !foreground {
            self.start_autonomous();
        }
        if result && !foreground && self.turns.autonomous.is_none() {
            return;
        }
        let events = self.translate(msg, catalog);
        if events
            .iter()
            .any(|e| matches!(e, Event::Update(u) if u["sessionUpdate"] == "agent_message_chunk"))
        {
            self.turns.has_assistant_text = true;
        }
        self.dispatch(events);
    }

    /// Port of `buildPumpedMessageEvents` and `translateMessageToEvents` (agent.ts).
    fn translate(&mut self, msg: &Value, catalog: &Catalog) -> Vec<Event> {
        let mut events = vec![];
        let cards = self.children.observe(msg, now_ms());
        events.extend(self.children_event());
        for card in cards {
            events.push(Event::Update(self.timeline.child_card(card)));
        }
        if super::children::sidechain_parent(msg).is_some() {
            return events;
        }
        if msg["type"] != "system" {
            self.capture_session_id(msg, &mut events);
        }
        if let Some((uuid, state)) = command_lifecycle(msg)
            && state != "queued"
        {
            let uuid = uuid.to_string();
            self.forget_unstarted(&uuid);
        }
        let turn = self.turns.turn_id().map(String::from);
        match msg["type"].as_str().unwrap_or_default() {
            "system" => {
                match msg["subtype"].as_str().unwrap_or_default() {
                    "init" => self.system_init(msg, catalog, &mut events),
                    "status" => self.system_status(msg, &mut events),
                    _ => {}
                }
                events.extend(self.rows(msg));
            }
            "result" => {
                let pending = self.turns.pending_error.take();
                self.result_events(msg, &mut events);
                if let Some((failed, reason)) = pending
                    && Some(&failed) == turn.as_ref()
                {
                    for event in &mut events {
                        if let Event::TurnFailed { code, .. } = event {
                            code.get_or_insert_with(|| reason.clone());
                        }
                    }
                }
            }
            // Claude reports the reason before the result. A retry can still recover
            // (`trackTurnError`).
            "rate_limit_event" => {
                if let Some(turn) = turn
                    && msg["rate_limit_info"]["status"] == "rejected"
                {
                    self.turns.pending_error = Some((turn, "rate_limit".into()));
                }
                events.extend(self.rows(msg));
            }
            kind @ ("assistant" | "user") => {
                let error = msg["error"]
                    .as_str()
                    .filter(|e| kind == "assistant" && !e.is_empty());
                self.turns.pending_error = turn.clone().zip(error.map(String::from));
                let rows = self.rows(msg);
                let text = self.timeline.text(msg, turn.as_deref());
                if error.is_some() {
                    // The reply Claude Code writes when a turn stops on an API error waits for
                    // the result: a failed turn shows the same text as its error.
                    self.turns.withheld_reply.extend(text);
                    events.extend(rows);
                } else {
                    self.release_withheld(&mut events);
                    events.extend(rows);
                    events.extend(text.into_iter().map(Event::Update));
                }
            }
            "stream_event" => {
                self.release_withheld(&mut events);
                events.extend(self.rows(msg));
                let text = self.timeline.text(msg, turn.as_deref());
                events.extend(text.into_iter().map(Event::Update));
            }
            _ => events.extend(self.rows(msg)),
        }
        events
    }

    /// The timeline and usage updates of one message of the main conversation.
    fn rows(&mut self, msg: &Value) -> Vec<Event> {
        let children = &self.children;
        let rows = self
            .timeline
            .updates(msg, &|task, tool| children.owns_task(task, tool));
        let configured = self.session.as_ref().and_then(|s| s.opts.model.clone());
        let usage = self
            .metrics
            .updates(msg, configured.as_deref())
            .unwrap_or_else(|e| {
                tracing::warn!(target: "paseo_agents::claude_native::turns", "claude usage: {e}");
                vec![]
            });
        // A stream event's usage comes before its rows; other messages' comes after (agent.ts).
        let (first, second) = if msg["type"] == "stream_event" {
            (usage, rows)
        } else {
            (rows, usage)
        };
        first.into_iter().chain(second).map(Event::Update).collect()
    }

    fn release_withheld(&mut self, events: &mut Vec<Event>) {
        events.extend(self.turns.withheld_reply.drain(..).map(Event::Update));
    }

    /// Port of `appendResultEvents` (agent.ts): the usage belongs to the turn, and the session's
    /// metrics follow its end.
    fn result_events(&mut self, msg: &Value, events: &mut Vec<Event>) {
        let (metrics, usage) = self.rows(msg).into_iter().partition(
            |e| matches!(e, Event::Update(u) if u["sessionUpdate"] == "paseo_session_metrics"),
        );
        self.outcome_events(msg, usage, events);
        let metrics: Vec<Event> = metrics;
        events.extend(metrics);
    }

    /// Port of `appendTurnOutcomeEvents` (agent.ts).
    fn outcome_events(&mut self, msg: &Value, usage: Vec<Event>, events: &mut Vec<Event>) {
        let success = msg["subtype"] == "success";
        let text = super::js::trim(msg["result"].as_str().unwrap_or_default()).to_string();
        // Claude Code reports a turn that stopped on an API error as `success` with `is_error`,
        // carrying the error text in `result`.
        if success && msg["is_error"] == true {
            let withheld: Vec<String> = std::mem::take(&mut self.turns.withheld_reply)
                .iter()
                .map(|u| match u["sessionUpdate"].as_str() {
                    Some("agent_message_chunk") => {
                        u["content"]["text"].as_str().unwrap_or_default().into()
                    }
                    _ => String::new(),
                })
                .collect();
            let withheld = withheld.join("\n");
            let error = [
                text.as_str(),
                super::js::trim(&withheld),
                "Claude run failed",
            ]
            .into_iter()
            .find(|e| !e.is_empty())
            .unwrap_or_default()
            .to_string();
            events.extend(usage);
            self.finish_children("failed", events);
            events.push(self.turn_failed(&error));
            return;
        }
        let released = !self.turns.withheld_reply.is_empty();
        self.release_withheld(events);
        if success {
            self.finish_children("completed", events);
            // A built-in slash command runs in the CLI with no model turn: `output_tokens` is 0
            // and its text is only in `result`.
            if !text.is_empty()
                && msg["usage"]["output_tokens"].as_f64() == Some(0.0)
                && !self.turns.has_assistant_text
                && !released
            {
                events.push(Event::Update(chunk(&text)));
            }
            events.extend(usage);
            events.push(Event::TurnCompleted);
            return;
        }
        let errors = errors(msg);
        events.extend(usage);
        // trySettlePromptCheckStopAsCanceled: a late init opened a turn for a prompt that was
        // stopped before Claude checked it.
        if msg["subtype"] == "error_during_execution"
            && turn_text::is_prompt_check_stopped(&errors)
            && self.turns.foreground.is_none()
            && self.turns.autonomous.is_some()
        {
            self.finish_children("canceled", events);
            events.push(Event::TurnCanceled);
            return;
        }
        self.finish_children("failed", events);
        let error = if errors.is_empty() {
            "Claude run failed".into()
        } else {
            errors.join("\n")
        };
        events.push(self.turn_failed(&error));
    }

    fn finish_children(&mut self, status: &'static str, events: &mut Vec<Event>) {
        self.children.finish_all(status, now_ms());
        events.extend(self.children_event());
    }

    /// Port of `captureSessionIdFromMessage` (agent.ts), also `handleSystemMessage`'s half.
    fn capture_session_id(&mut self, msg: &Value, events: &mut Vec<Event>) {
        let (Some(id), Some(session)) = (session_id_of(msg), self.session.as_mut()) else {
            return;
        };
        session.fresh_id = None;
        match session.claude_id.replace(id.clone()) {
            Some(old) if old == id => return,
            // A hook can make Claude restart with a new session mid-turn. Accept the new id.
            Some(old) => {
                tracing::warn!(target: "paseo_agents::claude_native::turns", "claude session id changed; accepting the new session");
                events.push(Event::Update(chunk(&format!(
                    "Claude switched to a new session: {old} -> {id}"
                ))));
            }
            None => {}
        }
        session.persisted = None;
        // `thread_started`
        events.push(Event::Unseen);
    }

    fn system_init(&mut self, msg: &Value, catalog: &Catalog, events: &mut Vec<Event>) {
        if session_id_of(msg).is_none() {
            return;
        }
        self.capture_session_id(msg, events);
        if let Some(mode) = msg["permissionMode"].as_str() {
            self.observe_mode(mode);
        }
        // Claude Code names the model it runs, also when none was chosen or an alias was.
        if let Some(model) = msg["model"].as_str().filter(|m| !m.is_empty()) {
            self.metrics
                .observe_init(model, catalog.context_window(Some(model)));
            if let Some(session) = self.session.as_mut() {
                let resolved = catalog.runtime_model_id(model);
                session.opts.observe_runtime_model(resolved);
            }
        }
        if let Some(session) = self.session.as_mut() {
            session.persisted = None;
        }
    }

    /// A mode Claude Code reports on its own, such as entering plan mode.
    fn system_status(&mut self, msg: &Value, events: &mut Vec<Event>) {
        if let Some(mode) = msg["permissionMode"].as_str().filter(|m| super::is_mode(m))
            && self.observe_mode(mode)
        {
            events.push(Event::Update(mode_update(mode)));
        }
    }

    /// Port of `observePermissionMode` (agent.ts).
    pub(super) fn observe_mode(&mut self, mode: &str) -> bool {
        self.permissions.observe_mode(mode);
        let Some(s) = self.session.as_mut() else {
            return false;
        };
        let changed = s.mode != mode;
        s.mode = mode.into();
        s.set_config("modeId", Some(json!(mode)));
        if changed {
            s.persisted = None;
        }
        changed
    }

    // ---- Interrupting.

    /// The pending ask that process `generation` sent as `cli_id`.
    pub(super) fn ask_from(&self, generation: u64, cli_id: &str) -> Option<String> {
        self.asks
            .iter()
            .find(|(_, ask)| ask.generation == generation && ask.cli_id == cli_id)
            .map(|(id, _)| id.clone())
    }

    /// Shows an ask again whose reply could not be used. Nothing, once it is withdrawn.
    pub(super) fn show_again(&mut self, id: &str) {
        if let Some((method, params)) = self.permissions.reprompt(id) {
            self.send(Out::Ask {
                id: id.into(),
                method,
                params,
            });
        }
    }

    /// Takes back every pending ask. Returns the CLI's ids of them, in arrival order.
    ///
    /// The end of a process does this too (`performCleanup` in the SDK aborts `canUseTool`): a
    /// later reply must not reach, or start, another one.
    fn withdraw_asks(&mut self) -> Vec<String> {
        let mut cli_ids = vec![];
        for id in self.permissions.withdraw_all() {
            cli_ids.extend(self.asks.remove(&id).map(|ask| ask.cli_id));
            self.send(Out::Withdraw(id));
            self.emit(Event::Unseen);
        }
        cli_ids
    }

    /// Port of `rejectAllPendingPermissions` (agent.ts). Returns what Claude is told: the SDK
    /// writes it once the promises settle, after the interrupt.
    fn reject_permissions(&mut self, error: &str) -> Vec<Value> {
        self.withdraw_asks()
            .iter()
            .map(|cli_id| super::control_error(cli_id, error))
            .collect()
    }

    /// The Stop hook (`observeStop` in agent.ts): what Claude scheduled to wake it.
    pub(super) fn stop_hook(&mut self, generation: u64, input: &Value) {
        if self.closed || !self.turns.owns(generation) {
            return;
        }
        let input = self.labels.stop(input);
        if self.safety(input) {
            self.emit_tasks();
        }
    }

    // ---- The CLI process.

    /// Port of `detachQuery` (agent.ts).
    fn detach_query(&mut self) -> Option<Query> {
        let query = self.turns.query.take();
        if let Some(q) = &query {
            self.turns.last_stderr = q.conn.stderr_text();
            if q.commands.is_none() && std::mem::take(&mut self.turns.commands_due) {
                // `supportedCommands` was rejected: the next turn asks again.
                self.turns.commands_requested = false;
            }
        }
        // A steer belongs to the query that accepted it. A foreground prompt can already be
        // waiting for a replacement.
        self.turns
            .unstarted
            .retain(|(_, kind)| *kind != Unstarted::Steer);
        self.withdraw_asks();
        query
    }

    /// Port of `failRunningRuntimeTasks` (agent.ts).
    fn fail_running_tasks(&mut self) {
        for (_, stop) in self.turns.stops.drain() {
            let _ = stop.send("connection lost".into());
        }
        self.labels.clear();
        self.safety(json!({"type": "retire"}));
        self.children.fail_running(now_ms());
        self.emit_children();
        self.emit(Event::Tasks(vec![]));
    }

    /// Port of `handleRuntimeExit` (agent.ts).
    fn runtime_exit(&mut self, code: Option<i64>, signal: Option<&str>) {
        self.turns.child = None;
        if code == Some(0)
            && signal.is_none()
            && self.runtime_idle()
            && self.decisions.can_stop_runtime()
            && self.turns.notification_turn.is_none()
            && !self.children.running()
        {
            self.detach_query();
            self.fail_running_tasks();
            return;
        }
        if self.turns.turn_id().is_some() {
            // The pump reports the real cause, with stderr.
            self.fail_running_tasks();
            return;
        }
        self.detach_query();
        let code = code.map_or("unknown".into(), |c| c.to_string());
        let message = match signal {
            Some(signal) => format!(
                "Claude stopped unexpectedly (signal {signal}) before it could stop its background shells, monitors or other work, which may still be running."
            ),
            None => format!(
                "Claude stopped unexpectedly (exit code {code}). Any background shells, monitors or other work it had running were terminated with it."
            ),
        };
        // The failure goes first: an idle agent whose background work just ended otherwise
        // reads as settled to anyone waiting for it to finish.
        let failure = self.turn_failed(&message);
        self.dispatch(vec![failure]);
        self.fail_running_tasks();
    }

    /// The end of `runQueryPump` (agent.ts), with the error the SDK's stream throws.
    fn pump_ended(&mut self, error: Option<&str>) {
        // An interrupted request ends the SDK's stream like any other end.
        let error = error.filter(|e| !e.to_lowercase().contains("request was aborted"));
        self.withdraw_asks();
        self.fail_active_turns(error.unwrap_or("Claude stream ended before terminal result"));
        self.detach_query();
    }

    /// Port of `handleMissingResumedConversation` (agent.ts).
    fn missing_resumed_conversation(&mut self, inner: &Arc<Inner>, msg: &Value) -> bool {
        if msg["type"] != "result" || msg["subtype"] != "error_during_execution" {
            return false;
        }
        let Some(id) = self.session.as_ref().and_then(|s| s.claude_id.clone()) else {
            return false;
        };
        let Some(error) = turn_text::missing_conversation_error(&errors(msg), &id) else {
            return false;
        };
        self.fail_active_turns(&error);
        self.turns.child = None;
        self.turns.autonomous = None;
        self.turns.foreground = None;
        self.turns.active_query = None;
        if let Some(s) = self.session.as_mut() {
            s.persisted = None;
            s.restart_needed = false;
        }
        if let Some(q) = self.detach_query() {
            self.fail_controls(q.generation, QUERY_CLOSED);
            tokio::spawn(inner.clone().end_process(q));
        }
        true
    }
}

impl Inner {
    /// Runs one step: JavaScript's code between two awaits.
    pub(super) fn with<T>(&self, step: impl FnOnce(&mut St) -> T) -> T {
        let mut st = self.st();
        let out = step(&mut st);
        st.tick();
        out
    }

    /// Waits until everything queued so far was sent, so that a reply comes after it.
    pub(super) async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        self.st().send(Out::Barrier(tx));
        let _ = rx.await;
    }

    /// Sends the queue to the runtime, in order.
    pub(super) fn start_writer(self: &Arc<Self>) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        self.st().out = Some(tx);
        let inner = Arc::downgrade(self);
        tokio::spawn(async move {
            // The JSON-RPC ids of the asks shown, by the Paseo id.
            let mut shown = HashMap::new();
            while let Some(out) = rx.recv().await {
                let Some(inner) = inner.upgrade() else { return };
                let Some(acp) = inner.acp.get() else { return };
                match out {
                    Out::Update(update) => {
                        let params = json!({"sessionId": inner.session_id(), "update": update});
                        let _ = acp.notify("session/update", params).await;
                    }
                    Out::Ask { id, method, params } => {
                        if let Ok((rpc_id, reply)) = acp.send_request_with_id(method, params).await
                        {
                            shown.insert(id.clone(), rpc_id);
                            let inner = Arc::downgrade(&inner);
                            tokio::spawn(async move {
                                let reply = reply.await.ok();
                                if let Some(inner) = Weak::upgrade(&inner) {
                                    inner.answered(id, reply).await;
                                }
                            });
                        }
                    }
                    Out::Withdraw(id) => {
                        if let Some(rpc_id) = shown.remove(&id) {
                            let params = json!({"requestId": rpc_id});
                            let _ = acp.notify("$/cancel_request", params).await;
                        }
                    }
                    Out::Barrier(tx) => {
                        let _ = tx.send(());
                    }
                }
            }
        });
    }

    /// Port of `sendPrompt` (rs-worker.ts) and `startTurn` (agent.ts).
    pub(super) async fn prompt(
        self: &Arc<Self>,
        params: &Value,
        arrived: Option<Arrived<'_>>,
    ) -> Reply {
        self.request_catalog_refresh();
        // A turn begun now would fail with a process that ended before it.
        self.exit_handled().await;
        let (tx, rx) = oneshot::channel();
        let (uuid, message) = self.with(|st| {
            let begun = st.begin_prompt(&params["prompt"])?;
            st.turns.reply = Some(tx);
            Ok::<_, RpcError>(begun)
        })?;
        drop(arrived);
        let launched = self.ensure_query(None).await;
        self.with(|st| st.send_prompt(&uuid, message, launched));
        rx.await
            .unwrap_or_else(|_| Err(turn_error(SESSION_CLOSED, None)))
    }

    /// Waits until the exit of a Claude that ended was handled, which is a moment later. A
    /// running turn ends with the output, which another process can hold open for long.
    async fn exit_handled(&self) {
        let gone = {
            let st = self.st();
            match &st.turns.query {
                Some(q)
                    if q.conn.is_closed()
                        || (st.turns.turn_id().is_none() && q.conn.has_exited()) =>
                {
                    Some(q.gone.subscribe())
                }
                _ => None,
            }
        };
        if let Some(mut gone) = gone {
            let _ = gone.changed().await;
        }
    }

    /// Port of `interrupt` (agent.ts). `wait`: until Claude took it, as the RPC does.
    pub(super) async fn interrupt(self: &Arc<Self>, wait: bool, arrived: Option<Arrived<'_>>) {
        let (interrupt, wait) = self.with(|st| {
            let Some(fg) = &st.turns.foreground else {
                // Withdraw queued steers before announcing that the autonomous turn settled.
                let interrupt = self.interrupt_active(st, st.turns.main_in_flight);
                if st.turns.autonomous.is_some() {
                    st.flush_pending();
                    st.complete_autonomous();
                }
                return (interrupt, wait);
            };
            // A late idle from the previous turn can clear main_in_flight after Claude started
            // this prompt, so the message's own lifecycle counts too.
            let started =
                st.turns.main_in_flight || !st.turns.unstarted.iter().any(|(id, _)| *id == fg.uuid);
            let answers = st.reject_permissions(super::permissions::CANCELED);
            st.finish_foreground(Event::TurnCanceled);
            let interrupt = self.interrupt_active(st, started);
            for answer in answers {
                st.to_cli(answer);
            }
            (interrupt, false)
        });
        drop(arrived);
        if wait {
            interrupt.await;
        } else {
            tokio::spawn(interrupt);
        }
    }

    /// Port of `interruptActiveTurn` and `withdrawUnstartedMessages` (agent.ts). Interrupts
    /// Claude only when a turn of its main session runs; otherwise the queued messages are
    /// withdrawn, because an interrupt would reach only background helpers and no result would
    /// follow. What goes to Claude first is queued now, before any later prompt.
    fn interrupt_active(
        self: &Arc<Self>,
        st: &mut St,
        started: bool,
    ) -> impl Future<Output = ()> + Send + use<> {
        let inner = self.clone();
        let generation = st.turns.query.as_ref().map(|q| q.generation);
        let withdraw =
            |uuid: &str| json!({"subtype": "cancel_async_message", "message_uuid": uuid});
        let stop = json!({"subtype": "interrupt"});
        let mut uuids = vec![];
        let (mut first, mut interrupt) = (None, None);
        if let Some(generation) = generation {
            uuids = std::mem::take(&mut st.turns.unstarted);
            st.turns.interrupt_abort |= started;
            if let Some((uuid, _)) = uuids.first() {
                first = Some(st.request(generation, withdraw(uuid)));
            } else if started {
                interrupt = Some(st.request(generation, stop.clone()));
            }
        }
        async move {
            let Some(generation) = generation else { return };
            let mut count = 0;
            for (uuid, _) in &uuids {
                let answer = match first.take() {
                    Some(answer) => answer,
                    None => inner.st().request(generation, withdraw(uuid)),
                };
                if let Ok(Ok(response)) = answer.await
                    && response["cancelled"] == true
                {
                    count += 1;
                }
            }
            if !started && count == uuids.len() {
                // Claude took none of the queued prompts, so the turn this process was sent a
                // prompt for never started, unless a newer one has.
                inner.with(|st| {
                    if count > 0
                        && st.turns.owns(generation)
                        && !st.turns.main_in_flight
                        && st.turns.unstarted.is_empty()
                    {
                        st.safety(json!({"type": "prompt_withdrawn"}));
                    }
                });
                return;
            }
            let interrupt = interrupt.unwrap_or_else(|| {
                let mut st = inner.st();
                st.turns.interrupt_abort = true;
                st.request(generation, stop)
            });
            if !matches!(
                tokio::time::timeout(INTERRUPT_WAIT, interrupt).await,
                Ok(Ok(Ok(_)))
            ) {
                tracing::warn!(target: "paseo_agents::claude_native::turns", "claude did not acknowledge an interrupt");
            }
        }
    }

    /// Port of `ensureQuery` (agent.ts): the running query, launching it (again) when needed.
    /// `mode` is the mode to launch in when it is not the session's.
    pub(super) async fn ensure_query(self: &Arc<Self>, mode: Option<&str>) -> Result<u64, String> {
        loop {
            // A turn that already began fails with its process.
            let idle = self.st().turns.turn_id().is_none();
            if idle {
                self.exit_handled().await;
            }
            let waiting = {
                let mut st = self.st();
                if st.closed {
                    return Err(SESSION_CLOSED.into());
                }
                let t = &mut st.turns;
                if let Some(waiters) = &mut t.launching {
                    let (tx, rx) = oneshot::channel();
                    waiters.push(tx);
                    Some(rx)
                } else {
                    let live = t.query.as_ref().map(|q| q.generation);
                    let active = t.active_query;
                    let restart = st.session.as_ref().is_some_and(|s| s.restart_needed);
                    // Controls use the running turn's query. Pending launch settings take effect
                    // after that turn.
                    if let Some(live) = live
                        && (!restart || active == Some(live))
                    {
                        return Ok(live);
                    }
                    st.turns.launching = Some(vec![]);
                    None
                }
            };
            if let Some(waiting) = waiting {
                let launched = waiting
                    .await
                    .unwrap_or_else(|_| Err(SESSION_CLOSED.into()))?;
                if let Some(ended) = launched {
                    return Ok(ended);
                }
                continue;
            }
            let launched = self.launch_query(mode).await;
            let waiters = self.with(|st| st.turns.launching.take().unwrap_or_default());
            for tx in waiters {
                let _ = tx.send(launched.clone());
            }
            if let Some(ended) = launched? {
                return Ok(ended);
            }
        }
    }

    /// Port of `launchQuery` (agent.ts). Returns the query if it ended before its setup did:
    /// agent.ts hands that one out too, and its pump then fails the turn.
    async fn launch_query(self: &Arc<Self>, mode: Option<&str>) -> Launched {
        let mut launched = self.launch_once(mode, None).await;
        // A Claude Code too old for MCP servers in `initialize` starts without them.
        if let Err(e) = &launched
            && let Some(version) = warnings::match_initialize_version_error(e)
        {
            launched = self.launch_once(mode, Some(version)).await;
        }
        launched.map_err(|e| warnings::normalize_sdk_error_message(&e))
    }

    /// The external servers one launch passes in `initialize`: none when Claude Code predates
    /// them, or when a retry skips them (`resolveMcpServersForLaunch` in agent.ts).
    async fn external_for_launch(&self, skip: Option<Option<String>>) -> Vec<launch::Server> {
        let (servers, cwd) = match self.st().session.as_ref() {
            Some(s) if !s.mcp.is_empty() => (s.mcp.clone(), PathBuf::from(&s.cwd)),
            _ => return vec![],
        };
        // Probed for each launch, so an upgrade of Claude Code is noticed.
        let version = match skip {
            Some(version) => version,
            None => {
                let version = launch::probe_version(&self.launch, &cwd).await;
                if warnings::supports_mcp_servers_via_initialize(version.as_deref()) {
                    return servers;
                }
                version
            }
        };
        let mut names: Vec<String> = servers.into_iter().map(|(name, _)| name).collect();
        names.sort();
        tracing::warn!(target: "paseo_agents::claude_native::turns",
            "{}",
            warnings::skipped_external_servers_warning(&names, version.as_deref())
        );
        vec![]
    }

    /// One try of `launchQuery`. `skip` is the version that turned the external servers down.
    async fn launch_once(
        self: &Arc<Self>,
        mode: Option<&str>,
        skip: Option<Option<String>>,
    ) -> Launched {
        let restart = self.st().session.as_ref().is_some_and(|s| s.restart_needed);
        if restart {
            self.retire_query().await;
        }
        let (paseo, invalid) = {
            let mut st = self.st();
            let s = st.session.as_mut().ok_or("No open Claude session")?;
            s.persisted = None;
            // Settings written before this point are in this launch's options. Only a later
            // change makes the next caller relaunch.
            s.restart_needed = false;
            (s.paseo.clone(), s.invalid_mode.clone())
        };
        if let Some(mode) = invalid {
            return Err(super::invalid_mode(&mode));
        }
        // The SDK captures the in-process server before it sends `initialize`.
        let manifest = match &paseo {
            Some(server) => server.capture_manifest().await,
            None => None,
        };
        let external = self.external_for_launch(skip).await;
        let (answer, generation, receipt) = self.with(|st| {
            if st.closed {
                return Err(SESSION_CLOSED.to_string());
            }
            let s = st.session.as_ref().ok_or("No open Claude session")?;
            let (receipt, keep_snapshot) = launch::plan_prompt_snapshot(s);
            let caps = self.catalog.capabilities(s.opts.model.as_deref());
            let settings = s.opts.launch_settings(&caps);
            let model = s.opts.model.clone();
            let mut launch = self.launch.clone();
            // External servers go in `initialize` (`mcpServersDelivery: "initialize"`), so they
            // are not on argv.
            launch.args.extend(launch::args(
                s,
                mode.unwrap_or(&s.mode),
                &external,
                !external.is_empty(),
                settings,
            ));
            let cwd = PathBuf::from(&s.cwd);
            // `buildOptions` keeps the model it launches with.
            if let Some(s) = st.session.as_mut() {
                s.opts.last_model = model;
            }
            st.labels.clear();
            st.safety(json!({"type": "reset"}));
            st.emit(Event::Tasks(vec![]));
            // A fresh Claude process has no turn of its own in flight.
            st.turns.main_in_flight = false;
            st.turns.last_stderr.clear();
            st.metrics.query_started();
            st.generation += 1;
            let generation = st.generation;
            let handler = Arc::new(CliSide {
                inner: self.clone(),
                generation,
            });
            // The CLI gets what a Claude Code child gets (`launch::child_env`), nothing else.
            let env = launch::child_env(launch::inherited_env(), &launch.env, true);
            let launch = paseo_provider::acp::Launch {
                env,
                ..launch.clone()
            };
            let conn =
                Conn::spawn_exact(&launch, &cwd, handler, GRACE).map_err(|e| format!("{e:#}"))?;
            if let Some(client) = self.client.get().and_then(Weak::upgrade) {
                client.link(Some(conn.clone()));
            }
            let (to_cli, mut lines) = mpsc::unbounded_channel::<Value>();
            let writer = conn.clone();
            tokio::spawn(async move {
                while let Some(line) = lines.recv().await {
                    let _ = writer.send_raw(&line).await;
                }
            });
            st.turns.child = Some(generation);
            st.turns.query = Some(Query {
                conn,
                generation,
                to_cli,
                pumping: false,
                ended: None,
                commands: None,
                gone: watch::Sender::new(()),
            });
            let init = launch::initialize(keep_snapshot, paseo.is_some(), manifest, &external);
            Ok((st.request(generation, init), generation, receipt))
        })?;
        let setup = self
            .initialize_launched(generation, answer, !external.is_empty())
            .await;
        if let Err(e) = setup {
            // A half-set-up query must not serve the next attempt.
            if self.st().turns.owns(generation) {
                self.retire_query().await;
            }
            return Err(e);
        }
        Ok(self.with(|st| {
            if !st.turns.owns(generation) {
                return None;
            }
            // Only a launch whose setup finished changes what Claude Code's record holds.
            if let Some(s) = st.session.as_mut()
                && s.prompt_snapshot.as_ref() != Some(&receipt)
            {
                s.prompt_snapshot = Some(receipt);
                s.persisted = None;
            }
            let q = st.turns.query.as_mut()?;
            q.pumping = true;
            let error = q.ended.take()?;
            st.pump_ended(error.as_deref());
            Some(generation)
        }))
    }

    /// Port of `initializeLaunchedQuery` (agent.ts): only external servers make a launch wait
    /// for `initialize`, and every launch waits for its flag settings.
    async fn initialize_launched(
        self: &Arc<Self>,
        generation: u64,
        answer: Answer,
        external: bool,
    ) -> Result<(), String> {
        if external {
            let response = answer.await.unwrap_or_else(|_| Err(QUERY_CLOSED.into()))?;
            // The CLI must confirm the servers it was sent (the SDK's check).
            if !response["mcp_servers_applied"].is_boolean() {
                return Err(launch::too_old_error(&response["claude_code_version"]));
            }
            self.with(|st| st.initialized(generation, Some(response)));
            if self.st().closed {
                return Err(SESSION_CLOSED.into());
            }
        } else {
            let inner = self.clone();
            tokio::spawn(async move {
                let answer = answer.await;
                inner.with(|st| st.initialized(generation, answer.ok().and_then(Result::ok)));
            });
        }
        // Read now: a setting can change while Claude starts.
        let settings = self.st().session.as_ref().and_then(|s| {
            let caps = self.catalog.capabilities(s.opts.model.as_deref());
            s.opts.startup_settings(&caps)
        });
        match settings {
            Some(settings) => self.apply_flag_settings(generation, settings).await,
            None => Ok(()),
        }
    }

    /// Port of `retireQuery` (agent.ts).
    async fn retire_query(self: &Arc<Self>) {
        let query = self.with(|st| {
            for (_, stop) in st.turns.stops.drain() {
                let _ = stop.send("connection lost".into());
            }
            let query = st.detach_query()?;
            if let Some(s) = st.session.as_mut() {
                s.restart_needed = false;
            }
            // Detached first, so its exit is not reported as a crash.
            if st.turns.child.take().is_some() {
                st.fail_running_tasks();
            }
            st.fail_controls(query.generation, QUERY_CLOSED);
            Some(query)
        });
        if let Some(query) = query {
            self.end_mcp_calls(query.generation);
            self.clone().end_process(query).await;
        }
    }

    /// `terminateWithTreeKill`: end the process and everything it started.
    async fn end_process(self: Arc<Self>, query: Query) {
        query.conn.kill().await;
        let _ = tokio::time::timeout(RETIRE_WAIT, query.conn.wait_for_process_exit()).await;
    }

    /// The CLI exited, whether or not its stdout closed.
    pub(super) fn process_exited(&self, generation: u64, status: Option<ExitStatus>) {
        let (code, signal) = exit_facts(status);
        self.with(|st| {
            if !st.closed && st.turns.child == Some(generation) {
                st.runtime_exit(code, signal.as_deref());
            }
        });
    }

    /// The CLI's stdout closed, after [`Inner::process_exited`].
    pub(super) async fn exited(self: &Arc<Self>, conn: &Arc<Conn>, generation: u64) {
        self.end_mcp_calls(generation);
        let (code, signal) = exit_facts(conn.exit_status().await);
        let error = turn_text::process_exit_error(code, signal.as_deref());
        // The pump waits for stderr, which holds the cause of a failed turn.
        let live = self.st().turns.owns(generation);
        if live && code != Some(0) && conn.stderr_text().trim().is_empty() {
            tokio::time::sleep(STDERR_FLUSH).await;
        }
        self.with(|st| {
            if st.closed {
                return;
            }
            st.fail_controls(generation, error.as_deref().unwrap_or(QUERY_CLOSED));
            if !st.turns.owns(generation) {
                return;
            }
            match st.turns.query.as_mut() {
                Some(q) if !q.pumping => q.ended = Some(error),
                _ => st.pump_ended(error.as_deref()),
            }
        });
    }

    /// Port of `stopBackgroundWork` (agent.ts).
    pub(super) async fn stop_background_work(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let (generation, mut stopped, mut control) = {
            let mut st = self.st();
            let Some(generation) = st
                .turns
                .query
                .as_ref()
                .map(|q| q.generation)
                .filter(|_| st.events.can_stop_task(id))
            else {
                return Err("Background work is no longer available".into());
            };
            if st.turns.stops.contains_key(id) {
                return Err("Stop is already pending".into());
            }
            let (tx, rx) = oneshot::channel();
            st.turns.stops.insert(id.into(), tx);
            let control = st.request(generation, json!({"subtype": "stop_task", "task_id": id}));
            (generation, rx, control)
        };
        // Both Claude's answer and the task's end are needed; any other end is a failure.
        let deadline = tokio::time::sleep(STOP_WAIT);
        tokio::pin!(deadline);
        let (mut ended, mut accepted) = (false, false);
        let outcome = loop {
            if ended && accepted {
                break Ok(());
            }
            tokio::select! {
                outcome = &mut stopped, if !ended => match outcome.as_deref() {
                    Ok("stopped") => ended = true,
                    Ok(other) => break Err(format!("Background work stop: {other}")),
                    Err(_) => break Err("Background work stop: connection lost".into()),
                },
                answer = &mut control, if !accepted => match answer {
                    Ok(Ok(_)) => accepted = true,
                    Ok(Err(e)) => break Err(e),
                    Err(_) => break Err(QUERY_CLOSED.into()),
                },
                () = &mut deadline => break Err("Background work stop: timeout".into()),
            }
        };
        let mut st = self.st();
        if !ended {
            st.turns.stops.remove(id);
        }
        outcome?;
        if st.turns.owns(generation) {
            Ok(())
        } else {
            Err("Background work connection changed".into())
        }
    }

    /// The runtime let go of the session (`WorkerSession.close`, `ClaudeAgentSession.close`).
    /// Nothing more is sent.
    pub(super) async fn close(&self) {
        let query = {
            let mut st = self.st();
            st.closed = true;
            st.out = None;
            st.turns.child = None;
            st.turns.reply = None;
            st.turns.launching = None;
            st.controls.clear();
            st.permissions.withdraw_all();
            st.asks.clear();
            st.turns.query.take()
        };
        if let Some(q) = query {
            self.end_mcp_calls(q.generation);
            q.conn.kill().await;
        }
        self.catalog.close();
    }
}

impl St {
    /// Claude answered `initialize`, or could not.
    fn initialized(&mut self, generation: u64, response: Option<Value>) {
        if let Some(response) = response
            && let Some(q) = &mut self.turns.query
            && q.generation == generation
        {
            let commands = response["commands"].as_array().cloned();
            q.commands.get_or_insert(commands.unwrap_or_default());
            self.publish_commands();
        }
    }
}

/// An exit code, or the name of the signal that ended the process.
fn exit_facts(status: Option<ExitStatus>) -> (Option<i64>, Option<String>) {
    let Some(status) = status else {
        return (None, Some("SIGKILL".into()));
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            let name = signal_name(signal);
            return (None, Some(name));
        }
    }
    (status.code().map(i64::from), None)
}

/// Node's name of a signal, for those numbered alike on Linux and macOS.
#[cfg(unix)]
fn signal_name(signal: i32) -> String {
    let names = [
        (1, "SIGHUP"),
        (2, "SIGINT"),
        (3, "SIGQUIT"),
        (4, "SIGILL"),
        (5, "SIGTRAP"),
        (6, "SIGABRT"),
        (8, "SIGFPE"),
        (9, "SIGKILL"),
        (11, "SIGSEGV"),
        (13, "SIGPIPE"),
        (14, "SIGALRM"),
        (15, "SIGTERM"),
    ];
    names
        .iter()
        .find(|(n, _)| *n == signal)
        .map_or_else(|| signal.to_string(), |(_, name)| (*name).into())
}

/// A prompt, steer or cancel that arrived and has not taken its first step. The worker takes
/// these steps in the order of the lines. Here each request runs in its own task, so it waits
/// for those before it.
pub(super) struct Arrived<'a> {
    inner: &'a Inner,
    id: Value,
}

impl<'a> Arrived<'a> {
    /// Waits for the turn of the request `id`. None for a request that has no place in the order.
    pub(super) async fn turn(inner: &'a Inner, id: Option<Value>) -> Option<Self> {
        let id = id.filter(|id| inner.arriving.borrow().contains(id))?;
        let arrived = Self { inner, id };
        let mut queue = inner.arriving.subscribe();
        let _ = queue.wait_for(|q| q.front() == Some(&arrived.id)).await;
        Some(arrived)
    }
}

impl Drop for Arrived<'_> {
    fn drop(&mut self) {
        self.inner
            .arriving
            .send_modify(|q| q.retain(|id| *id != self.id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude_native::AcpSide;
    use paseo_provider::acp::{Adapter, Launch};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// A failed turn never quotes Claude's stderr, which can hold a key.
    #[tokio::test]
    async fn an_exit_shows_no_token_from_stderr() {
        let token = format!("{}abcDEF0123456789abcDEF0123456789", "sk-ant-api03-");
        let script = format!("read a; read b; echo 'bad key {token}' >&2; exit 1");
        let inner = Inner::new(&Launch {
            command: "sh".into(),
            args: vec!["-c".into(), script],
            env: Default::default(),
            adapter: Adapter::Native(crate::claude_native::spawn),
        });
        let (io, agent) = Conn::in_process_raw(Arc::new(AcpSide(inner.clone())));
        let _ = inner.acp.set(agent);
        let (read, mut write) = tokio::io::split(io);
        let mut lines = BufReader::new(read).lines();
        let open =
            json!({"id": 1, "method": "session/new", "params": {"cwd": std::env::temp_dir()}});
        write
            .write_all(format!("{open}\n").as_bytes())
            .await
            .unwrap();
        let opened = loop {
            let line = lines.next_line().await.unwrap().unwrap();
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["id"] == 1 {
                break frame;
            }
        };
        let prompt = json!({"id": 2, "method": "session/prompt", "params": {
            "sessionId": opened["result"]["sessionId"],
            "prompt": [{"type": "text", "text": "hi"}]}});
        write
            .write_all(format!("{prompt}\n").as_bytes())
            .await
            .unwrap();
        loop {
            let line = lines.next_line().await.unwrap().unwrap();
            assert!(!line.contains("sk-ant"), "{line}");
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["id"] == 2 {
                assert_eq!(
                    frame["error"]["message"],
                    "Claude Code process exited with code 1"
                );
                break;
            }
        }
        inner.close().await;
    }

    #[tokio::test]
    async fn a_configured_session_state_flag_reaches_claude() {
        let dir = tempfile::tempdir().unwrap();
        let seen = dir.path().join("seen");
        let script = r#"case "$*" in *--session-id*) echo "$CLAUDE_CODE_SDK_READS_SESSION_STATE" > "$SEEN.new"; mv "$SEEN.new" "$SEEN";; esac"#;
        let env = [
            ("CLAUDE_CODE_SDK_READS_SESSION_STATE", "0".to_string()),
            ("SEEN", seen.display().to_string()),
        ];
        let inner = Inner::new(&Launch {
            command: "sh".into(),
            args: vec!["-c".into(), script.into(), "claude".into()],
            env: env.map(|(k, v)| (k.to_string(), v)).into(),
            adapter: Adapter::Native(crate::claude_native::spawn),
        });
        let params = json!({"cwd": dir.path(), "mcpServers": [], "_meta": {"paseo": {}}});
        inner.open(&params, false).await.unwrap();
        inner.ensure_query(None).await.unwrap();
        let read = async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&seen) {
                    return text;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let read = tokio::time::timeout(Duration::from_secs(20), read);
        assert_eq!(read.await.unwrap(), "0\n");
        inner.close().await;
    }

    fn stopped_before_the_check() -> Value {
        json!({"type": "result", "subtype": "error_during_execution", "session_id": "a",
            "errors": ["the turn was stopped before its prompt was checked"]})
    }

    /// Port of "settles a prompt-check stop as canceled" for `trySettlePromptCheckStopAsCanceled`.
    #[test]
    fn a_prompt_check_stop_cancels_only_a_turn_claude_opened() {
        let catalog = Catalog::new(&Launch {
            command: "claude".into(),
            args: vec![],
            env: Default::default(),
            adapter: Adapter::Native(crate::claude_native::spawn),
        });
        let mut st = St::default();
        st.turns.autonomous = Some("a1".into());
        assert_eq!(
            st.translate(&stopped_before_the_check(), &catalog).last(),
            Some(&Event::TurnCanceled)
        );
        st.turns.foreground = Some(Foreground {
            id: "f1".into(),
            uuid: "u1".into(),
        });
        assert!(matches!(
            st.translate(&stopped_before_the_check(), &catalog).last(),
            Some(Event::TurnFailed { .. })
        ));
    }
}
