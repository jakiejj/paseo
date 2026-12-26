use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::FutureExt;
use futures::StreamExt;
use futures::future::{BoxFuture, Shared};
use futures::stream::BoxStream;
use paseo_core::ids::{new_id, now_ms};
use paseo_core::project_config::ProjectConfig;
use paseo_core::services::LlmService;
use paseo_core::{ApiError, ApiResult, Ctx, SubEvent, agent_ref, internal};
use paseo_core::{agent_api, attention};
use paseo_protocol::CollectionDelta;
use paseo_protocol::types::{
    Agent, AgentStatus, AttentionKind, TimelineItem, TimelineKind, ToolPolicy, Workspace,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, oneshot, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::profiles;
use crate::providers::{AgentsConfig, Catalog, Choice, Providers};
use crate::seed::{RewindResult, RewindUndone};
use crate::store;
pub(crate) use crate::store::{Options as SessionOptions, Page};
use crate::timeline::{EMIT_EVERY, Effect, Timeline, bounded, text};
use crate::tool_policy;
use paseo_provider::acp::{Conn, Handler, Launch, PROTOCOL_VERSION, RpcError};
use paseo_provider::elicitation;
use paseo_provider::procs;

mod catalog;
mod control;
#[cfg(unix)]
pub mod holder;
mod host;
use host::Host;
pub(crate) use host::Route;
mod idle;
mod modes;
mod prompt_lane;
mod recovery;
mod steer;
pub(crate) mod tasks;
pub(crate) use control::Configuration;
pub(crate) use control::updates::CliUpdateSnapshot;
pub use steer::{PromoteBehavior, SteerResult};
pub use tasks::BackgroundTask;

pub const AGENTS_TOPIC: &str = "agents";
pub const TIMELINE_TOPIC: &str = "agent.timeline";
pub const QUEUE_TOPIC: &str = "agent.queue";
pub const TASKS_TOPIC: &str = "agent.tasks";
const IDLE_SWEEP: Duration = Duration::from_secs(60);
const SHUTDOWN_LOCK: Duration = Duration::from_secs(5);
pub const OWN_WRITE_GRACE: Duration = Duration::from_secs(3);
pub const PROVIDER_UNAVAILABLE: &str = "provider_unavailable";

fn provider_error(e: RpcError) -> ApiError {
    if e.data
        .as_ref()
        .is_some_and(|d| d["errorKind"] == "prompt_rejected")
    {
        return ApiError::internal(e.message);
    }
    let Some(kind) = e.unavailable() else {
        return internal(e);
    };
    tracing::warn!(kind, "the provider cannot run turns now: {e}");
    let mut err = ApiError::internal(e.to_string());
    err.data = Some(json!({ PROVIDER_UNAVAILABLE: kind }));
    err
}

const RESUME_PROMPT: &str = "Resume working.";
pub(crate) const SWITCH_SENDER: &str = "provider-switch";
pub(crate) const SWITCH_RESUME: &str = "You take over this conversation from another model, which was cut off in the middle of its work. The transcript above ends where it stopped. Its last command may have run only in part, so check the current state of the files first, then continue the work.";
const RELOAD_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const PROBE_GRACE: Duration = Duration::from_secs(2);
const CANCEL_GATE: Duration = Duration::from_secs(5);
const FORCE_STOP_AFTER: Duration = Duration::from_secs(2);
const FORCE_STOP_TIMEOUT: Duration = Duration::from_secs(10);
const DEFER_QUIET: Duration = Duration::from_secs(2);

const STRAY_QUIET: Duration = Duration::from_millis(500);

struct ProviderTurn {
    task: String,
    conn: Arc<Conn>,
}

struct StopMark {
    key: String,
    at: Instant,
    forced: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Image {
    pub mime: String,
    pub base64: String,
}

/// A session config option the adapter offers (`agent.options.list`).
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ConfigOption {
    /// Pass as `key` to `agent.set_option` (so may `category`).
    pub id: String,
    pub name: String,
    /// ACP's category: `mode`, `model`, `thought_level`, or the adapter's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    pub choices: Vec<Choice>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Prompt {
    pub text: String,
    pub images: Vec<Image>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) uploaded_images: Vec<Value>,
    pub sender: String,
    pub source: Option<Source>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch: Option<ProviderSwitch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<paseo_core::origin::MessageOrigin>,
}

/// Where `agent.provider.switch` moves an agent.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct ProviderSwitch {
    pub provider: String,
    /// Default the provider's default model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Session config options (by id or category, e.g. `thought_level`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: store::Options,
    /// Wait at the front of the queue until the agent has no work left, its
    /// background work included ([`AgentRt::queue_switch`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub when_settled: bool,
}

/// `agent.provider.switch`'s result.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SwitchResult {
    /// The agent after the switch; unchanged while the switch waits in the queue.
    pub agent: Agent,
    /// The prompt sent with the switch. `queued` when a turn was running:
    /// the switch happens when the prompt's turn comes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<PromptResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Source {
    pub host: String,
    pub agent_id: String,
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

impl Prompt {
    pub(crate) fn notice_from(&self) -> Option<String> {
        self.source
            .as_ref()
            .filter(|s| s.notice.is_some())
            .map(|s| agent_ref(&s.host, &s.agent_id))
    }

    pub(crate) fn recorded_origin(&self) -> Option<paseo_core::origin::MessageOrigin> {
        match &self.source {
            Some(src) => Some(paseo_core::origin::MessageOrigin::source(
                "agent",
                agent_ref(&src.host, &src.agent_id),
            )),
            None => self.origin.clone(),
        }
    }

    pub(crate) fn fingerprint(&self) -> String {
        let images: Vec<(&str, &str)> = self
            .images
            .iter()
            .map(|i| (i.mime.as_str(), i.base64.as_str()))
            .collect();
        let source = self
            .source
            .as_ref()
            .map(|s| (s.host.as_str(), s.agent_id.as_str()));
        let canonical = serde_json::to_string(&(
            "prompt-op-v1",
            &self.text,
            images,
            &self.sender,
            source,
            &self.switch,
        ))
        .unwrap_or_default();
        format!("{:x}", Sha256::digest(canonical.as_bytes()))
    }

    fn is_command(&self) -> bool {
        self.source.is_none()
            && self
                .text
                .split_whitespace()
                .next()
                .and_then(|word| word.strip_prefix('/'))
                .is_some_and(|name| !name.is_empty() && !name.contains('/'))
    }

    async fn save_images(&mut self, ctx: &Ctx) -> ApiResult<()> {
        if !self.images.is_empty() && self.uploaded_images.is_empty() {
            self.uploaded_images = crate::prompt_images::save_all(&ctx.config.home, &self.images)
                .await
                .map_err(internal)?;
        }
        Ok(())
    }

    fn user_data(&self, images: bool) -> Value {
        let mut data = json!({"text": self.text, "sender": self.sender});
        if let Some(src) = &self.source {
            data["from_agent"] = json!(agent_ref(&src.host, &src.agent_id));
            if let Some(event) = &src.notice {
                data["notice"] = json!(event);
                if let Some(title) = src.title.as_deref().filter(|t| !t.is_empty()) {
                    data["from_title"] = json!(title);
                }
            }
        }
        if let Some(origin) = self.recorded_origin() {
            data["origin"] = json!(origin);
        }
        if images && !self.images.is_empty() {
            data["images"] = json!(self.images.len());
            if !self.uploaded_images.is_empty() {
                data["uploaded_images"] = json!(self.uploaded_images);
            }
        }
        data
    }

    fn blocks(&self, batch: &[Queued], images: bool) -> (Vec<Value>, bool) {
        let rows = std::iter::once(self).chain(batch.iter().map(|q| &q.p));
        let has_images = rows.clone().any(|p| !p.images.is_empty());
        if !images || !has_images {
            let text = rows.map(Prompt::wire_text).collect::<Vec<_>>().join("\n\n");
            return (vec![json!({"type":"text","text":text})], has_images);
        }
        let mut blocks = Vec::new();
        for row in rows {
            blocks.push(json!({"type":"text","text":row.wire_text()}));
            blocks.extend(
                row.images
                    .iter()
                    .map(|i| json!({"type":"image","mimeType":i.mime,"data":i.base64})),
            );
        }
        (blocks, false)
    }

    fn wire_text(&self) -> String {
        match &self.source {
            Some(src) => envelope(src, &self.text),
            None => self.text.clone(),
        }
    }
}

fn turn_notices<'a>(rows: impl Iterator<Item = &'a Prompt>) -> Option<BTreeSet<String>> {
    rows.map(Prompt::notice_from).collect()
}

fn is_voice_speak(tool: &Value, tl: &Timeline) -> bool {
    const NAMES: [&str; 3] = ["mcp__paseo__speak", "speak", "paseo_speak"];
    let known = tool["toolCallId"].as_str().and_then(|id| tl.tool_data(id));
    let mut names = vec![&tool["tool_name"], &tool["name"], &tool["title"]];
    if let Some(k) = known {
        names.extend([&k["tool_name"], &k["title"]]);
    }
    names
        .into_iter()
        .filter_map(Value::as_str)
        .any(|name| NAMES.contains(&name))
}

fn instructions_block(text: &str) -> Value {
    json!({
        "type": "text",
        "text": format!("<paseo-system version=\"1\" kind=\"agent-instructions\">\n{}\n</paseo-system>", escape_xml(text))
    })
}

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

pub fn envelope(src: &Source, text: &str) -> String {
    let title = src
        .title
        .as_deref()
        .filter(|t| !t.is_empty())
        .map(|t| format!(" source-agent-title=\"{}\"", escape_xml(t)))
        .unwrap_or_default();
    let (kind, event) = match &src.notice {
        Some(event) => (
            "agent-notification",
            format!(" event=\"{}\"", escape_xml(event)),
        ),
        None => ("agent-message", String::new()),
    };
    format!(
        "<paseo-system version=\"1\" kind=\"{kind}\" source-agent-id=\"{}\" message-id=\"{}\" source-server-id=\"{}\"{title}{event}>\n{}\n</paseo-system>",
        escape_xml(&src.agent_id),
        new_id("msg"),
        escape_xml(&src.host),
        escape_xml(text),
    )
}

/// Where a reaction sits in its reply: the quoted text and which occurrence
/// of it (0-based, in reading order) the reaction answers. Clients match the
/// quote against the rendered reply; a quote that no longer occurs falls
/// back to the reply's chip row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ReactionAnchor {
    pub quote: String,
    #[serde(default)]
    pub occurrence: u32,
}

/// What `agent.reaction.add` returns: the reply with its chips, and the
/// optional receipt for clients that send text with the reaction.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ReactionResult {
    pub item: TimelineItem,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<PromptResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PromptResult {
    /// Whether the agent caller is subscribed to this target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscribed: Option<bool>,
    /// The prompt's id: address it in `agent.queue.promote` / `agent.queue.remove`
    /// while it waits.
    #[serde(default)]
    pub prompt: String,
    /// True when a turn was already running; the prompt is sent when it ends.
    pub queued: bool,
    /// Position in the queue (0 when sent right away).
    pub position: usize,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct PromptReceipt {
    #[serde(flatten)]
    pub result: PromptResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
}

pub(crate) struct PromptOp<'a> {
    pub key: &'a str,
    pub fingerprint: String,
}

impl PromptOp<'_> {
    fn receipt(&self, result: &PromptResult) -> PromptReceipt {
        PromptReceipt {
            result: result.clone(),
            fingerprint: Some(self.fingerprint.clone()),
        }
    }
}

const QUEUE_PREVIEW: usize = 200;

/// A prompt waiting in an agent's queue (`agent.queue`).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct QueuedPrompt {
    pub id: String,
    /// The prompt's text, cut to its first 200 characters.
    pub text: String,
    /// Who queued it: the caller's token name, or the label passed to
    /// [`Agents::queue_prompt`] (e.g. `thread:<id>`).
    pub sender: String,
    /// `<host>/<agent id>` when another agent sent it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_agent: Option<String>,
    /// Clients may read the full draft and withdraw it for editing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editable: Option<bool>,
    /// A paused queue waits for a new prompt or Send now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<bool>,
    /// Number of attached images.
    #[serde(default)]
    pub images: usize,
    /// The provider the agent moves to before this prompt is sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch_to: Option<String>,
    pub created_at: i64,
    /// 1-based; position 1 runs next.
    pub position: usize,
}

fn queue_json(inflight: Option<&Arc<Queued>>, queue: &VecDeque<Arc<Queued>>) -> ApiResult<String> {
    let rows: Vec<&Queued> = inflight.into_iter().chain(queue).map(Arc::as_ref).collect();
    serde_json::to_string(&rows).map_err(internal)
}

#[derive(Clone, Serialize, Deserialize)]
struct Queued {
    id: String,
    created_at: i64,
    p: Prompt,
    #[serde(default)]
    steer: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    admitted: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    held: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    batch: Vec<Queued>,
}

impl Queued {
    fn new(p: Prompt) -> Self {
        Self {
            id: new_id("prm"),
            created_at: now_ms(),
            steer: false,
            admitted: false,
            held: false,
            batch: Vec::new(),
            p,
        }
    }

    fn waits(&self) -> bool {
        self.p.switch.as_ref().is_some_and(|s| s.when_settled)
    }

    fn editable(&self) -> bool {
        !self.waits()
            && self.p.source.is_none()
            && self.p.origin.as_ref().is_none_or(|o| o.kind == "device")
            && !self.p.sender.starts_with("thread:")
            && !self.p.sender.starts_with("schedule:")
            && !self.p.sender.starts_with("change-request:")
    }

    fn take_prefix(queue: &mut VecDeque<Arc<Self>>, target: usize) -> ApiResult<Self> {
        let mut first = Arc::unwrap_or_clone(
            queue
                .pop_front()
                .ok_or_else(|| ApiError::not_found("no queued prompt"))?,
        );
        let alone = |q: &Self| q.admitted || q.p.switch.is_some() || q.p.is_command();
        if !alone(&first) {
            let count = queue.iter().take(target).take_while(|q| !alone(q)).count();
            first
                .batch
                .extend(queue.drain(..count).map(Arc::unwrap_or_clone));
        }
        Ok(first)
    }

    fn batch_id(&self) -> Option<&str> {
        (!self.batch.is_empty()).then_some(self.id.as_str())
    }

    fn thread_post(&self) -> Option<&str> {
        let thread = self.p.sender.strip_prefix("thread:")?;
        let from_thread = self.p.origin.as_ref().is_none_or(|origin| {
            origin.kind == "thread" && origin.source_id.as_deref() == Some(thread)
        });
        (from_thread
            && !self.admitted
            && !self.steer
            && self.p.source.is_none()
            && self.p.switch.is_none()
            && self.p.images.is_empty())
        .then_some(thread)
    }
}

fn queue_held(queue: &VecDeque<Arc<Queued>>) -> bool {
    !queue.is_empty() && queue.iter().all(|q| q.held)
}

fn release_queue(queue: &mut VecDeque<Arc<Queued>>, count: usize) {
    for row in queue.iter_mut().take(count).filter(|q| q.held) {
        Arc::make_mut(row).held = false;
    }
}

fn queue_list(queue: &VecDeque<Arc<Queued>>) -> Vec<QueuedPrompt> {
    let held = queue_held(queue).then_some(true);
    queue
        .iter()
        .filter(|q| !q.admitted)
        .enumerate()
        .map(|(i, q)| {
            let text = if let Some(sw) = q.p.switch.as_ref().filter(|s| s.when_settled) {
                format!("Switch to {} when the current work ends", sw.provider)
            } else if q.p.text.chars().count() > QUEUE_PREVIEW {
                let cut: String = q.p.text.chars().take(QUEUE_PREVIEW - 1).collect();
                format!("{cut}…")
            } else {
                q.p.text.clone()
            };
            QueuedPrompt {
                id: q.id.clone(),
                text,
                sender: q.p.sender.clone(),
                from_agent: q.p.source.as_ref().map(|s| agent_ref(&s.host, &s.agent_id)),
                editable: q.editable().then_some(true),
                held,
                images: q.p.images.len(),
                switch_to: q.p.switch.as_ref().map(|s| s.provider.clone()),
                created_at: q.created_at,
                position: i + 1,
            }
        })
        .collect()
}

/// `agent.queue.promote`'s result.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PromoteResult {
    /// True when a running turn was cancelled to make room for it.
    pub cancelled: bool,
    /// True when it was steered into the running turn instead (agents with
    /// the `steer` capability); it is then no longer queued.
    #[serde(default)]
    pub steered: bool,
    /// The queue after promotion, excluding rows already dispatched.
    pub queue: Vec<QueuedPrompt>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct RespondParams {
    pub id: String,
    pub request_id: String,
    pub option_id: String,
    /// For a question item (`data.question`) with `option_id` `submit`:
    /// the answer to each question, keyed by its question text.
    #[serde(default)]
    pub answers: Option<BTreeMap<String, String>>,
}

/// `agent.host_approval.ask`.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct HostApprovalParams {
    /// The agent whose chat shows the question.
    pub id: String,
    pub title: String,
    pub text: String,
    /// The label of the approving button.
    pub approve: String,
}

const HOST_APPROVAL_WAIT: Duration = Duration::from_secs(600);

enum PermissionAnswer<'a> {
    Option(&'a str, Option<&'a BTreeMap<String, String>>),
    Decision(&'a PermissionDecisionParams),
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PermissionDecision {
    Allow,
    Deny,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct PermissionDecisionParams {
    pub id: String,
    pub request_id: String,
    pub behavior: PermissionDecision,
    pub selected_action_id: Option<String>,
    /// Question form values keyed by the displayed header.
    pub answers: Option<BTreeMap<String, String>>,
}

impl PermissionDecisionParams {
    fn resolve(&self, data: &Value) -> ApiResult<(String, Option<BTreeMap<String, String>>)> {
        let allow = matches!(self.behavior, PermissionDecision::Allow);
        if let Some(answers) = &self.answers {
            if !allow || answers.is_empty() || data["question"] != true {
                return Err(ApiError::bad_request(
                    "No answers for question or invalid decision",
                ));
            }
            let mut headers = HashSet::new();
            let mut keyed = answers.clone();
            let mut mapped = BTreeMap::new();
            for q in data["detail"]["questions"].as_array().into_iter().flatten() {
                let Some(text) = q["question"].as_str() else {
                    continue;
                };
                let base = q["header"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(text);
                let mut header = base.to_owned();
                let mut n = 2;
                while !headers.insert(header.clone()) {
                    header = format!("{base} ({n})");
                    n += 1;
                }
                let by_text = keyed.remove(text);
                if let Some(v) = keyed.remove(&header).or(by_text) {
                    mapped.insert(q["field"].as_str().unwrap_or(text).to_string(), v);
                }
            }
            mapped.extend(keyed);
            return Ok((elicitation::SUBMIT.into(), Some(mapped)));
        }
        let choices = data["options"]
            .as_array()
            .ok_or_else(|| ApiError::bad_request("missing permission choices"))?;
        let kinds = if allow {
            ["allow_once", "allow_always"]
        } else {
            ["reject_once", "reject_always"]
        };
        let selected = match &self.selected_action_id {
            Some(id) => choices.iter().find(|o| {
                o["id"] == *id
                    && o["kind"]
                        .as_str()
                        .is_some_and(|k| k.starts_with("allow") == allow)
            }),
            None => kinds
                .iter()
                .find_map(|kind| choices.iter().find(|o| o["kind"] == *kind)),
        };
        let id = selected
            .and_then(|o| o["id"].as_str())
            .ok_or_else(|| ApiError::bad_request("No matching option for permission"))?;
        Ok((id.to_owned(), None))
    }
}

/// MCP identity available even when the permission timeline item is outside the loaded page.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct PermissionMcp {
    pub server: String,
    pub tool: String,
}

/// A permission request waiting for an answer (`agent.permissions`).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct PendingPermission {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<PermissionMcp>,
    pub agent_id: String,
    /// Answer with `agent.permission.respond {id: agent_id, request_id, option_id}`.
    pub request_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    pub options: Vec<PermissionOption>,
    /// The `permission` timeline item that records it.
    pub item_id: String,
    pub created_at: i64,
    /// For a question item (`data.question`): its `detail.questions`.
    /// Answer it with `option_id: "submit"` and `answers`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub questions: Option<Vec<Value>>,
    /// Full request on the client-only agents topic. Scoped method callers retain the summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<TimelineItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct PermissionOption {
    pub id: String,
    pub name: String,
    /// ACP option kind: `allow_once`, `allow_always`, `reject_once`, `reject_always`.
    pub kind: String,
}

#[derive(Clone)]
struct Live {
    native_codex: bool,
    conn: Arc<Conn>,
    session_id: String,
    load_session: bool,
    images: bool,
    embedded: bool,
    prompt_steering: bool,
    deps_selected: bool,
    instructions_sent: Arc<AtomicBool>,
    shared_sent: Arc<AtomicBool>,
    mcp: Vec<Value>,
    tasks: Option<Arc<tasks::TaskGuard>>,
    runs_since: Option<i64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionStart {
    Prompt(u64),
    Reload,
    Import,
    Recover,
}

const SELF_ARCHIVE_DELAY: Duration = Duration::from_secs(1);

#[derive(Default)]
struct ImportMetadata {
    title: Option<String>,
}

struct State {
    agent: Agent,
    system_prompt: Option<String>,
    auto_title: bool,
    importing: Option<ImportMetadata>,
    tl: Timeline,
    live: Option<Live>,
    queue: VecDeque<Arc<Queued>>,
    inflight: Option<Arc<Queued>>,
    holder_queue_paused: bool,
    resume: Option<Prompt>,
    recovery_wait: Option<CancellationToken>,
    recovery_slot: Option<recovery::Slot>,
    turn: u64,
    promoted: Option<String>,
    busy: bool,
    cancelled: bool,
    cancelled_by: Option<String>,
    turn_account: Option<String>,
    drop_updates: bool,
    last_update: Instant,
    skip_replay: bool,
    unattended_paused: bool,
    token: Option<String>,
    epoch: u64,
    flush_scheduled: bool,
    in_turn: bool,
    stray: u64,
    provider_turn: Option<ProviderTurn>,
    stop: Option<StopMark>,
    steers: HashMap<String, steer::Steered>,
    lane: Option<prompt_lane::PromptLane>,
    last_active: Instant,
    awaited_agents: HashMap<String, usize>,
    subscription_waits: std::collections::BTreeSet<String>,
    forge_waits: usize,
    perm_items: HashMap<String, TimelineItem>,
    rev: u64,
    logged: HashMap<String, u64>,
    model_cfg: Option<String>,
    mode_cfg: Option<String>,
    config_options: Value,
    session_cwd: Option<String>,
    options: store::Options,
    deleted: bool,
    deferring: bool,
    deferred_reply_done: bool,
    voice_mode: bool,
    voice_instructions: Option<String>,
    turn_notices: Option<BTreeSet<String>>,
    tool_policy: Option<ToolPolicy>,
    reported_to: BTreeSet<String>,
}

struct AgentRt {
    ctx: Ctx,
    draining: Arc<AtomicU8>,
    providers: Arc<Providers>,
    me: Weak<AgentRt>,
    st: tokio::sync::Mutex<State>,
    watch: watch::Sender<Agent>,
    queue_tx: watch::Sender<Vec<QueuedPrompt>>,
    tasks_tx: watch::Sender<Vec<BackgroundTask>>,
    tasks_generation: Arc<AtomicU64>,
    idle_clocks: Mutex<[idle::Clock; 2]>,
    adapter_notes: broadcast::Sender<(String, Value)>,
    perms: Mutex<HashMap<String, (oneshot::Sender<Value>, CancellationToken)>>,
    live_tx: broadcast::Sender<TimelineItem>,
    send_gate: tokio::sync::Mutex<()>,
    start_lock: tokio::sync::Mutex<()>,
    proc: Mutex<Option<Arc<Conn>>>,
    wake: tokio::sync::Notify,
}

pub struct Rewound {
    pub retired: usize,
    pub first_created_at: Option<i64>,
    pub files_before_op: Option<String>,
    pub retirement: i64,
}

struct WakeOnDrop<'a>(&'a tokio::sync::Notify);

impl Drop for WakeOnDrop<'_> {
    fn drop(&mut self) {
        self.0.notify_waiters();
    }
}

fn cancelled_outcome() -> Value {
    json!({"outcome": "cancelled"})
}

async fn answer_or_withdrawn<T>(
    mut rx: oneshot::Receiver<T>,
    withdrawn: &CancellationToken,
    withdraw: impl std::future::Future<Output = bool>,
) -> Result<Option<T>, RpcError> {
    tokio::select! {
        biased;
        answer = &mut rx => return Ok(answer.ok()),
        () = withdrawn.cancelled() => {}
    }
    if withdraw.await {
        return Err(RpcError::request_cancelled());
    }
    Ok(rx.await.ok())
}

impl AgentRt {
    fn new(
        ctx: Ctx,
        providers: Arc<Providers>,
        draining: Arc<AtomicU8>,
        agent: Agent,
        auto_title: bool,
        next_index: u64,
        last_rev: u64,
    ) -> Arc<Self> {
        let tl = Timeline::with_plugin(&agent.id, next_index, providers.plugin(&agent.provider));
        let mut agent = agent;
        agent.background_tasks = 0;
        let rt = Arc::new_cyclic(|me| AgentRt {
            ctx,
            draining,
            providers,
            me: me.clone(),
            watch: watch::Sender::new(agent.clone()),
            queue_tx: watch::Sender::new(vec![]),
            tasks_tx: watch::Sender::new(vec![]),
            tasks_generation: Arc::new(AtomicU64::new(0)),
            idle_clocks: Default::default(),
            adapter_notes: broadcast::channel(64).0,
            st: tokio::sync::Mutex::new(State {
                agent,
                system_prompt: None,
                auto_title,
                importing: None,
                tl,
                live: None,
                queue: VecDeque::new(),
                inflight: None,
                holder_queue_paused: false,
                resume: None,
                recovery_wait: None,
                recovery_slot: None,
                turn: 0,
                promoted: None,
                busy: false,
                cancelled: false,
                cancelled_by: None,
                turn_account: None,
                drop_updates: false,
                last_update: Instant::now(),
                skip_replay: false,
                unattended_paused: false,
                token: None,
                epoch: 0,
                flush_scheduled: false,
                in_turn: false,
                stray: 0,
                provider_turn: None,
                stop: None,
                steers: HashMap::new(),
                lane: None,
                last_active: Instant::now(),
                awaited_agents: HashMap::new(),
                subscription_waits: Default::default(),
                forge_waits: 0,
                perm_items: HashMap::new(),
                rev: last_rev,
                logged: HashMap::new(),
                model_cfg: None,
                mode_cfg: None,
                config_options: Value::Null,
                session_cwd: None,
                options: store::Options::new(),
                deleted: false,
                deferring: false,
                deferred_reply_done: false,
                voice_mode: false,
                tool_policy: None,
                voice_instructions: None,
                turn_notices: None,
                reported_to: BTreeSet::new(),
            }),
            perms: Mutex::new(HashMap::new()),
            live_tx: broadcast::channel(256).0,
            send_gate: tokio::sync::Mutex::new(()),
            start_lock: tokio::sync::Mutex::new(()),
            proc: Mutex::new(None),
            wake: tokio::sync::Notify::new(),
        });
        rt.follow_task_count();
        rt
    }

    fn follow_task_count(&self) {
        let mut rx = self.tasks_tx.subscribe();
        let me = self.me.clone();
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                let Some(rt) = me.upgrade() else { break };
                let mut st = rt.st.lock().await;
                let n = u32::try_from(rx.borrow_and_update().len()).unwrap_or(u32::MAX);
                if st.agent.background_tasks != n {
                    rt.update(&mut st, |a| a.background_tasks = n).await;
                }
            }
        });
    }

    fn jj(&self) -> Option<Arc<crate::jj::JjAgents>> {
        self.ctx.services.get::<crate::jj::JjAgents>()
    }

    fn proc_slot(&self) -> std::sync::MutexGuard<'_, Option<Arc<Conn>>> {
        paseo_core::lock(&self.proc)
    }

    async fn kill_conn(&self, conn: &Arc<Conn>) {
        {
            let mut slot = self.proc_slot();
            if slot.as_ref().is_some_and(|c| Arc::ptr_eq(c, conn)) {
                *slot = None;
            }
        }
        conn.kill().await;
    }

    pub fn live_items(&self) -> broadcast::Receiver<TimelineItem> {
        self.live_tx.subscribe()
    }

    pub fn agent(&self) -> Agent {
        self.watch.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<Agent> {
        self.watch.subscribe()
    }

    async fn sync_provider_caps(&self) {
        let mut st = self.st.lock().await;
        if st.agent.session_id.is_none() {
            return;
        }
        let want = provider_caps(&self.providers, &st.agent.provider);
        let mut caps: Vec<String> = st
            .agent
            .capabilities
            .iter()
            .filter(|c| !PROVIDER_CAPS.contains(&c.as_str()) || want.contains(c))
            .cloned()
            .collect();
        for c in want {
            if !caps.contains(&c) {
                caps.push(c);
            }
        }
        if caps != st.agent.capabilities {
            self.update(&mut st, |a| a.capabilities = caps).await;
        }
    }

    fn run_dir(agent: &Agent, workspace_path: &str) -> String {
        agent
            .cwd
            .clone()
            .unwrap_or_else(|| workspace_path.to_string())
    }

    pub(crate) async fn side_open(&self) -> ApiResult<paseo_plugin::SideOpen> {
        let (agent, mcp, token) = {
            let st = self.st.lock().await;
            let mcp = st.live.as_ref().map(|l| l.mcp.clone());
            (st.agent.clone(), mcp, st.token.clone())
        };
        let session_id = agent.session_id.clone().ok_or_else(|| {
            ApiError::conflict("the agent has no session yet: send it a message first")
        })?;
        let ws = self.ctx.workspace(&agent.workspace_id).await?;
        let launch = self.providers.resolve_agent(&agent.provider).await?;
        let mcp = match mcp {
            Some(mcp) => mcp,
            None => {
                let token = match token {
                    Some(t) => t,
                    None => {
                        let t = issue_token(&self.ctx, &agent).await?;
                        self.st.lock().await.token.get_or_insert(t).clone()
                    }
                };
                let pc = host::project_config(&self.ctx, &ws.id)
                    .await
                    .unwrap_or_default();
                mcp_servers(
                    &self.ctx,
                    &pc,
                    &token,
                    true,
                    profiles::mcp_injection_enabled(&self.ctx).await?,
                )
            }
        };
        Ok(paseo_plugin::SideOpen {
            session_id,
            cwd: Self::run_dir(&agent, &ws.path).into(),
            launch: crate::providers::plugin_launch(&launch),
            model: agent.model,
            mode: agent.mode,
            mcp_servers: mcp,
        })
    }

    pub fn adapter_running(&self) -> bool {
        self.proc_slot().is_some()
    }

    pub fn driving(&self) -> bool {
        let Ok(st) = self.st.try_lock() else {
            return true;
        };
        st.busy
            || st.provider_turn.is_some()
            || st.live.as_ref().is_some_and(|live| live.conn.claude_native)
            || (self.adapter_running() && st.live.is_none())
            || (st.live.is_some() && st.last_active.elapsed() < OWN_WRITE_GRACE)
    }

    pub async fn append_external(&self, items: Vec<(TimelineKind, Value)>) -> bool {
        let mut st = self.st.lock().await;
        if st.deleted
            || st.busy
            || st.provider_turn.is_some()
            || st.live.as_ref().is_some_and(|live| live.conn.claude_native)
            || (self.adapter_running() && st.live.is_none())
            || (st.live.is_some() && st.last_active.elapsed() < OWN_WRITE_GRACE)
        {
            return false;
        }
        if items.is_empty() {
            return true;
        }
        let mut effects = vec![];
        for (kind, data) in items {
            effects.extend(st.tl.push(kind, data, true));
        }
        self.apply(&mut st, effects).await;
        self.update(&mut st, |_| {}).await;
        true
    }

    async fn apply(&self, st: &mut State, effects: Vec<Effect>) {
        if st.deleted {
            return;
        }
        let mut durable = vec![];
        let mut live = vec![];
        for mut e in effects {
            e.item = bounded(e.item);
            if !st.reported_to.is_empty()
                && e.item.kind == TimelineKind::ToolCall
                && !st.logged.contains_key(&e.item.id)
                && !crate::subscriptions::is_send_tool(&e.item.data)
            {
                st.reported_to.clear();
            }
            if e.persist {
                st.rev += 1;
                durable.push(TimelineItem {
                    rev: Some(st.rev),
                    ..e.item
                });
            } else if e.emit {
                live.push(TimelineItem {
                    rev: Some(st.rev),
                    ..e.item
                });
            }
        }
        if !durable.is_empty() {
            let id = st.agent.id.clone();
            let mut logged: HashMap<String, u64> = durable
                .iter()
                .filter_map(|r| st.logged.get(&r.id).map(|&seq| (r.id.clone(), seq)))
                .collect();
            let rows = durable.clone();
            let res = self
                .ctx
                .changes
                .write(move |tx| {
                    store::save_items(tx, &rows)?;
                    for r in &rows {
                        let seq = tx.emit(TIMELINE_TOPIC, &id, CollectionDelta::upsert(r)?)?;
                        if let Some(prev) = logged.insert(r.id.clone(), seq) {
                            tx.execute("DELETE FROM changes WHERE seq=?1", [prev as i64])?;
                        }
                    }
                    Ok(logged)
                })
                .await;
            match res {
                Ok(seqs) => {
                    for r in &durable {
                        if r.done {
                            st.logged.remove(&r.id);
                        } else if let Some(&seq) = seqs.get(&r.id) {
                            st.logged.insert(r.id.clone(), seq);
                        }
                    }
                }
                Err(e) => tracing::warn!("saving timeline of {}: {e}", st.agent.id),
            }
        }
        for r in live {
            let _ = self.live_tx.send(r);
        }
    }

    async fn push(&self, st: &mut State, kind: TimelineKind, data: Value) -> TimelineItem {
        let effects = st.tl.push(kind, data, true);
        let item = effects.last().map(|e| e.item.clone());
        self.apply(st, effects).await;
        item.unwrap_or_else(|| unreachable_item(&st.agent.id))
    }

    async fn update(&self, st: &mut State, f: impl FnOnce(&mut Agent)) {
        if st.deleted {
            return;
        }
        let was = st.agent.status;
        let session = st.agent.session_id.clone();
        f(&mut st.agent);
        if session != st.agent.session_id {
            st.agent.last_usage = None;
            st.agent.session_metrics.clear();
        }
        if st.agent.status != was {
            st.agent.background_tasks =
                u32::try_from(self.tasks_tx.borrow().len()).unwrap_or(u32::MAX);
            let a = &st.agent;
            tracing::info!(agent = %a.id, provider = %a.provider, from = ?was, to = ?a.status, "agent status");
        }
        st.agent.updated_at = now_ms();
        if let Err(e) = save_agent(&self.ctx, st).await {
            tracing::warn!("saving agent {}: {e}", st.agent.id);
        }
        self.watch.send_replace(st.agent.clone());
    }

    async fn provider_turn_update(&self, st: &mut State, conn: &Arc<Conn>, update: &Value) {
        let Some(task) = update["asyncTaskId"].as_str() else {
            return;
        };
        if update["sessionUpdate"] == paseo_provider::acp::ASYNC_TASK_SPAWNED {
            if update["taskType"] != paseo_provider::acp::ASYNC_TASK_TURN
                || st.busy
                || st.provider_turn.is_some()
                || st.agent.archived
            {
                return;
            }
            let a = &st.agent;
            tracing::info!(agent = %a.id, provider = %a.provider, "agent turn started by the provider");
            if let Some(worker) = st.live.as_ref().and_then(Live::worker) {
                worker.begin_turn();
            }
            st.provider_turn = Some(ProviderTurn {
                task: task.to_string(),
                conn: conn.clone(),
            });
            st.reported_to.clear();
            st.turn_notices = None;
            let effects = st.tl.finish_open();
            self.apply(st, effects).await;
            self.update(st, |a| {
                a.status = AgentStatus::Running;
                a.last_turn_at = Some(now_ms());
            })
            .await;
            return;
        }
        if !paseo_provider::acp::async_task_ended(&update["state"])
            || !st.provider_turn.as_ref().is_some_and(|t| t.task == task)
        {
            return;
        }
        let reason = match update["state"].as_str() {
            Some("stopped") => "cancelled",
            Some("failed") => "failed",
            _ => "end_turn",
        };
        self.end_provider_turn(st, reason).await;
    }

    async fn end_provider_turn(&self, st: &mut State, reason: &str) {
        if st.provider_turn.take().is_none() || st.busy {
            return;
        }
        let effects = st.tl.end_turn();
        self.apply(st, effects).await;
        self.push(st, TimelineKind::TurnEnd, json!({"reason": reason}))
            .await;
        self.update(st, |a| a.last_turn_at = Some(now_ms())).await;
        agent_api::record(
            &self.ctx,
            &st.agent.id,
            "agent.turn_finished",
            json!({"agent_id": st.agent.id, "workspace_id": st.agent.workspace_id, "reason": reason, "rev": st.rev}),
        )
        .await;
        st.last_active = Instant::now();
        self.update(st, |a| a.status = AgentStatus::Idle).await;
        if reason == "cancelled" || reason == "interrupted" {
            return;
        }
        let (id, ws, title, bg) = (
            st.agent.id.clone(),
            st.agent.workspace_id.clone(),
            st.agent.title.clone(),
            st.agent.background,
        );
        let ctx = self.ctx.clone();
        tokio::spawn(async move {
            agent_api::record(
                &ctx,
                &id,
                "agent.finished",
                json!({"agent_id": id, "workspace_id": ws, "title": title}),
            )
            .await;
            raise_attention(&ctx, bg, AttentionKind::AgentFinished, &id, &ws, &title).await;
        });
    }

    fn finish_stray(&self, st: &mut State) {
        let Some(me) = self.me.upgrade() else { return };
        st.stray += 1;
        let stray = st.stray;
        tokio::spawn(async move {
            tokio::time::sleep(STRAY_QUIET).await;
            let mut st = me.st.lock().await;
            if st.stray != stray || st.in_turn || st.provider_turn.is_some() {
                return;
            }
            let effects = st.tl.finish_open();
            me.apply(&mut st, effects).await;
        });
    }

    fn schedule_flush(&self, st: &mut State) {
        if !st.tl.has_dirty() || st.flush_scheduled {
            return;
        }
        let Some(me) = self.me.upgrade() else { return };
        st.flush_scheduled = true;
        tokio::spawn(async move {
            tokio::time::sleep(EMIT_EVERY).await;
            let mut st = me.st.lock().await;
            st.flush_scheduled = false;
            st.tl.set_watched(me.live_tx.receiver_count() > 0);
            let effects = st.tl.flush(Instant::now());
            me.apply(&mut st, effects).await;
        });
    }

    fn draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst) != DRAIN_OPEN
    }

    pub async fn prompt(self: &Arc<Self>, p: Prompt) -> ApiResult<PromptResult> {
        self.prompt_with_op(p, None).await
    }

    pub(crate) async fn prompt_with_op(
        self: &Arc<Self>,
        mut p: Prompt,
        op: Option<&PromptOp<'_>>,
    ) -> ApiResult<PromptResult> {
        p.save_images(&self.ctx).await?;
        self.prompt_locked(self.st.lock().await, p, op).await
    }

    async fn prompt_locked(
        self: &Arc<Self>,
        mut st: tokio::sync::MutexGuard<'_, State>,
        p: Prompt,
        op: Option<&PromptOp<'_>>,
    ) -> ApiResult<PromptResult> {
        if st.agent.archived {
            return Err(ApiError::conflict("agent is archived"));
        }
        self.resume_holder_queue(&mut st).await;
        let q = Queued::new(p);
        let id = q.id.clone();
        if st.busy || self.draining() || (queue_held(&st.queue) && !q.editable()) {
            let mut queue = st.queue.clone();
            queue.push_back(Arc::new(q));
            let result = PromptResult {
                subscribed: None,
                prompt: id,
                queued: true,
                position: queue.iter().filter(|q| !q.admitted).count(),
            };
            let receipt = op.map(|op| (op.key, op.receipt(&result)));
            self.replace_queue(&mut st, queue, receipt.as_ref().map(|(k, r)| (*k, r)))
                .await?;
            st.take_over();
            if !st.busy && !self.draining() {
                st.busy = true;
                self.run_next_or_idle(&mut st).await;
            }
            return Ok(result);
        }
        let result = PromptResult {
            subscribed: None,
            prompt: id,
            queued: false,
            position: 0,
        };
        let p = q.p.clone();
        let receipt = op.map(|op| (op.key, op.receipt(&result)));
        self.admit(&mut st, q, receipt.as_ref().map(|(k, r)| (*k, r)))
            .await?;
        st.busy = true;
        self.start_turn(&mut st, p).await;
        Ok(result)
    }

    async fn admit(
        &self,
        st: &mut State,
        mut q: Queued,
        receipt: Option<(&str, &PromptReceipt)>,
    ) -> ApiResult<()> {
        if st.deleted {
            return Err(ApiError::not_found("agent is gone"));
        }
        q.admitted = true;
        let q = Arc::new(q);
        let mut waiting = st.queue.clone();
        if !q.p.is_command() {
            let len = waiting.len();
            release_queue(&mut waiting, len);
        }
        let queue = queue_json(Some(&q), &waiting)?;
        let mut agent = st.agent.clone();
        let live = st.live.as_ref().is_some_and(|l| !l.conn.is_closed());
        agent.status = if live {
            AgentStatus::Running
        } else {
            AgentStatus::Starting
        };
        agent.updated_at = now_ms();
        let receipt = receipt
            .map(|(key, r)| Ok::<_, serde_json::Error>((key.to_owned(), serde_json::to_string(r)?)))
            .transpose()
            .map_err(internal)?;
        let (row, auto_title) = (AgentDirectoryRow::live(st, agent.clone()), st.auto_title);
        self.ctx
            .changes
            .write(move |tx| {
                store::save_agent(tx, &row.agent, auto_title)?;
                store::set_queue(tx, &row.agent.id, &queue)?;
                if let Some((key, receipt)) = &receipt {
                    store::write_prompt_op(tx, &row.agent.id, key, receipt)?;
                }
                tx.upsert(AGENTS_TOPIC, &row)?;
                Ok(())
            })
            .await
            .map_err(internal)?;
        st.inflight = Some(q);
        st.queue = waiting;
        self.publish_queue(st);
        let was = st.agent.status;
        st.agent = agent;
        let a = &st.agent;
        if a.status != was {
            tracing::info!(agent = %a.id, provider = %a.provider, from = ?was, to = ?a.status, "agent status");
        }
        self.watch.send_replace(st.agent.clone());
        Ok(())
    }

    async fn settle_inflight(&self, st: &mut State) -> ApiResult<()> {
        if st.inflight.take().is_none() {
            return Ok(());
        }
        let queue = st.queue.clone();
        self.replace_queue(st, queue, None).await
    }

    async fn switched_inflight(&self, st: &mut State, p: Prompt) -> Prompt {
        let mut p = p;
        p.switch = None;
        let Some(q) = st.inflight.clone() else {
            return p;
        };
        let mut q = Arc::unwrap_or_clone(q);
        q.p.switch = None;
        st.inflight = Some(Arc::new(q));
        let queue = st.queue.clone();
        if let Err(e) = self.replace_queue(st, queue, None).await {
            tracing::warn!(agent = %st.agent.id, "could not save the switched prompt: {e}");
        }
        p
    }

    async fn start_turn(self: &Arc<Self>, st: &mut State, p: Prompt) {
        if p.switch.is_some() {
            tokio::spawn(self.clone().switch_then_turn(p));
            return;
        }
        self.begin_turn(st, &p).await;
        let me = self.clone();
        let turn = st.turn;
        tokio::spawn(async move { me.turn_loop(p, turn).await });
    }

    pub async fn switch_provider(
        self: &Arc<Self>,
        sw: ProviderSwitch,
        mut prompt: Option<Prompt>,
    ) -> ApiResult<SwitchResult> {
        if let Some(p) = &mut prompt {
            p.save_images(&self.ctx).await?;
        }
        let mut st = self.st.lock().await;
        if sw.provider != st.agent.provider {
            self.providers.require_enabled(&sw.provider)?;
        }
        if st.agent.archived {
            return Err(ApiError::conflict("agent is archived"));
        }
        let behind_held = prompt.is_some()
            && queue_held(&st.queue)
            && st.queue.front().is_some_and(|q| q.p.switch.is_none());
        if st.busy || self.draining() || behind_held {
            let Some(mut p) = prompt else {
                return Err(ApiError::conflict(
                    "the agent is running; send a prompt with the switch to queue it",
                ));
            };
            p.switch = Some(sw);
            let id = new_id("prm");
            let mut queue = st.queue.clone();
            let at = if behind_held {
                queue
                    .iter()
                    .position(|q| q.p.switch.is_some())
                    .unwrap_or(queue.len())
            } else {
                queue.len()
            };
            queue.insert(
                at,
                Arc::new(Queued {
                    id: id.clone(),
                    created_at: now_ms(),
                    steer: false,
                    admitted: false,
                    held: false,
                    batch: Vec::new(),
                    p,
                }),
            );
            let result = PromptResult {
                subscribed: None,
                prompt: id,
                queued: true,
                position: queue.iter().take(at + 1).filter(|q| !q.admitted).count(),
            };
            self.replace_queue(&mut st, queue, None).await?;
            st.take_over();
            if !st.busy && !self.draining() {
                st.busy = true;
                self.run_next_or_idle(&mut st).await;
            }
            return Ok(SwitchResult {
                agent: st.agent.clone(),
                prompt: Some(result),
            });
        }
        let admitted = match prompt {
            Some(mut p) => {
                p.switch = Some(sw.clone());
                let q = Queued {
                    id: new_id("prm"),
                    created_at: now_ms(),
                    steer: false,
                    admitted: false,
                    held: false,
                    batch: Vec::new(),
                    p,
                };
                let id = q.id.clone();
                let p = q.p.clone();
                self.admit(&mut st, q, None).await?;
                Some((id, p))
            }
            None => None,
        };
        st.busy = true;
        drop(st);
        let switched = self.apply_switch(&sw).await;
        let mut st = self.st.lock().await;
        let started = match (&switched, admitted) {
            (Ok(()), Some((id, p))) if !st.agent.archived => {
                let p = self.switched_inflight(&mut st, p).await;
                self.begin_turn(&mut st, &p).await;
                let me = self.clone();
                let turn = st.turn;
                tokio::spawn(async move { me.turn_loop(p, turn).await });
                Some(PromptResult {
                    subscribed: None,
                    prompt: id,
                    queued: false,
                    position: 0,
                })
            }
            (_, admitted) => {
                if admitted.is_some()
                    && let Err(e) = self.settle_inflight(&mut st).await
                {
                    tracing::error!(agent = %st.agent.id, "could not drop the unsent prompt from the queue: {e}");
                }
                self.run_next_or_idle(&mut st).await;
                if admitted.is_some() && !st.busy {
                    self.update(&mut st, |a| a.status = AgentStatus::Idle).await;
                }
                None
            }
        };
        switched?;
        Ok(SwitchResult {
            agent: st.agent.clone(),
            prompt: started,
        })
    }

    async fn run_next_or_idle(self: &Arc<Self>, st: &mut State) {
        if !st.agent.archived
            && let Some(next) = self.pop_queue(st).await
        {
            self.start_turn(st, next).await;
            return;
        }
        st.busy = false;
    }

    fn switch_then_turn(self: Arc<Self>, p: Prompt) -> BoxFuture<'static, ()> {
        async move {
            let Some(sw) = p.switch.clone() else { return };
            let switched = self.apply_switch(&sw).await;
            let mut st = self.st.lock().await;
            if st.agent.archived {
                if let Err(e) = self.settle_inflight(&mut st).await {
                    tracing::error!(agent = %st.agent.id, "could not drop the unsent prompt from the queue: {e}");
                }
                st.busy = false;
                return;
            }
            match switched {
                Ok(()) if p.text.is_empty() && p.images.is_empty() => {
                    if let Err(e) = self.settle_inflight(&mut st).await {
                        tracing::error!(agent = %st.agent.id, "could not drop a finished switch from the queue: {e}");
                    }
                    self.run_next_or_idle(&mut st).await;
                    if !st.busy {
                        st.last_active = Instant::now();
                        self.update(&mut st, |a| a.status = AgentStatus::Idle).await;
                    }
                }
                Ok(()) => {
                    let p = self.switched_inflight(&mut st, p).await;
                    self.begin_turn(&mut st, &p).await;
                    let turn = st.turn;
                    drop(st);
                    self.turn_loop(p, turn).await;
                }
                Err(e) => {
                    tracing::warn!(agent = %st.agent.id, to = %sw.provider, "provider switch failed: {e}");
                    self.push(
                        &mut st,
                        TimelineKind::Error,
                        json!({"message": format!("Could not switch to {}: {}", sw.provider, e.message), "code": e.code}),
                    )
                    .await;
                    if sw.when_settled {
                        if let Err(e) = self.settle_inflight(&mut st).await {
                            tracing::error!(agent = %st.agent.id, "could not drop a failed switch from the queue: {e}");
                        }
                        if let Err(e) = self.hold_queue(&mut st).await {
                            tracing::error!(agent = %st.agent.id, "could not pause queued prompts: {e}");
                        }
                        st.busy = false;
                        st.last_active = Instant::now();
                        self.update(&mut st, |a| a.status = AgentStatus::Idle).await;
                        return;
                    }
                    let mut queue = st.queue.clone();
                    let waiting = match st.inflight.take() {
                        Some(q) => Queued {
                            admitted: false,
                            ..Arc::unwrap_or_clone(q)
                        },
                        None => Queued {
                            id: new_id("prm"),
                            created_at: now_ms(),
                            steer: false,
                            admitted: false,
                            held: false,
                            batch: Vec::new(),
                            p,
                        },
                    };
                    queue.push_front(Arc::new(waiting));
                    if let Err(e) = self.replace_queue(&mut st, queue, None).await {
                        tracing::error!(agent = %st.agent.id, "could not keep the prompt of a failed switch: {e}");
                    }
                    st.busy = false;
                    st.resume = None;
                    st.recovery_slot = None;
                    st.last_active = Instant::now();
                    self.update(&mut st, |a| a.status = AgentStatus::Idle).await;
                }
            }
        }
        .boxed()
    }

    async fn apply_switch(self: &Arc<Self>, sw: &ProviderSwitch) -> ApiResult<()> {
        let (agent_id, from) = {
            let st = self.st.lock().await;
            (st.agent.id.clone(), st.agent.provider.clone())
        };
        if sw.provider == from {
            self.check_config_edit(sw.mode.as_deref())?;
            if let Some(m) = &sw.model {
                self.set_model(m).await?;
            }
            if let Some(m) = &sw.mode {
                self.set_mode(m).await?;
            }
            for (k, v) in &sw.options {
                self.set_option(k, v).await?;
            }
            return Ok(());
        }
        self.providers.require_enabled(&sw.provider)?;
        self.providers.resolve_checked(&sw.provider).await?;
        let _start = self.start_lock.lock().await;
        let seed = crate::seed::build_for_switch(&self.ctx, &agent_id, &from).await?;
        let mut st = self.st.lock().await;
        if st.agent.archived {
            return Err(ApiError::conflict("agent is archived"));
        }
        if let Some(live) = st.live.take() {
            self.kill_conn(&live.conn).await;
        }
        st.model_cfg = None;
        st.mode_cfg = None;
        st.config_options = Value::Null;
        store::save_config_options(&self.ctx, &agent_id, &Value::Null).await?;
        st.options = sw.options.clone();
        store::save_options(&self.ctx, &agent_id, &st.options).await?;
        st.tl.set_plugin(self.providers.plugin(&sw.provider));
        if let Some(s) = &seed {
            crate::seed::store_pending(&self.ctx, &agent_id, &s.seed).await?;
        }
        let (from_model, from_session) = (st.agent.model.clone(), st.agent.session_id.clone());
        self.update(&mut st, |a| {
            a.provider = sw.provider.clone();
            a.model = sw.model.clone();
            a.mode = sw.mode.clone();
            a.session_id = None;
            a.capabilities = vec!["rewind".into()];
        })
        .await;
        let label = |p: &str, m: &Option<String>| match m {
            Some(m) => format!("{p} ({m})"),
            None => p.to_string(),
        };
        let mut context = json!({
            "included_items": seed.as_ref().map_or(0, |s| s.included_items),
            "truncated": seed.as_ref().is_some_and(|s| s.truncated),
            "char_count": seed.as_ref().map_or(0, |s| s.seed.markdown.len()),
        });
        if let Some(s) = &seed {
            context["budget_chars"] = json!(s.budget_chars);
        }
        let mut marker = json!({
            "from_provider": from,
            "to_provider": sw.provider,
            "context": context,
        });
        if let Some(m) = &from_model {
            marker["from_model"] = json!(m);
        }
        if let Some(m) = &sw.model {
            marker["to_model"] = json!(m);
        }
        if let Some(s) = &from_session {
            marker["from_session_id"] = json!(s);
        }
        let text = format!(
            "Switched from {} to {}.",
            label(&from, &from_model),
            label(&sw.provider, &sw.model)
        );
        self.push(
            &mut st,
            TimelineKind::System,
            json!({"text": text, "provider_switch": marker}),
        )
        .await;
        tracing::info!(agent = %agent_id, from = %from, to = %sw.provider, "provider switched");
        Ok(())
    }

    pub async fn rewind(self: &Arc<Self>, rev: u64, files: bool) -> ApiResult<Rewound> {
        let agent = {
            let mut st = self.st.lock().await;
            if st.agent.archived {
                return Err(ApiError::conflict("agent is archived"));
            }
            if st.busy || self.draining() {
                return Err(ApiError::conflict(
                    "the agent is running: stop it before rewinding",
                ));
            }
            st.busy = true;
            st.agent.clone()
        };
        let result = self.rewind_idle(&agent, rev, files).await;
        let mut st = self.st.lock().await;
        self.run_next_or_idle(&mut st).await;
        result
    }

    async fn rewind_idle(
        self: &Arc<Self>,
        agent: &Agent,
        rev: u64,
        files: bool,
    ) -> ApiResult<Rewound> {
        let items = store::items(&self.ctx, &agent.id, Page::After(None, None)).await?;
        let prompts = crate::rewind::provider_prompts(&items);
        let rev = crate::rewind::whole_prompt_cut(&prompts, rev);
        if !store::kept_at_or_before(&self.ctx, &agent.id, rev).await? {
            return Err(ApiError::bad_request(format!(
                "agent {} has no timeline items at or before rev {rev}",
                agent.id
            )));
        }
        let files_before_op = match files {
            true => Some(
                serde_json::from_value::<String>(
                    Host::RestoreTurnFiles {
                        workspace_id: agent.workspace_id.clone(),
                        agent_id: agent.id.clone(),
                        rev,
                    }
                    .run(&self.ctx)
                    .await?,
                )
                .map_err(internal)?,
            ),
            false => None,
        };
        let native = self.native_fork(agent, &prompts, rev).await?;
        let retired = store::retire_after(&self.ctx, &agent.id, rev).await?;
        let seed = match &native {
            Some(_) => None,
            None => crate::seed::build_for_rewind(&self.ctx, &agent.id).await?,
        };
        let mut st = self.st.lock().await;
        if let Some(live) = st.live.take() {
            self.kill_conn(&live.conn).await;
        }
        st.model_cfg = None;
        st.mode_cfg = None;
        st.config_options = Value::Null;
        store::save_config_options(&self.ctx, &agent.id, &Value::Null).await?;
        match (&native, &seed) {
            (Some(_), _) => crate::seed::sent(&self.ctx, &agent.id).await,
            (None, Some(s)) => crate::seed::store_pending(&self.ctx, &agent.id, &s.seed).await?,
            (None, None) => crate::seed::sent(&self.ctx, &agent.id).await,
        }
        self.update(&mut st, |a| a.session_id = native.clone())
            .await;
        let mut marker = json!({
            "text": format!("Rewound to rev {rev}."),
            "rewind": {
                "to_rev": rev,
                "retired_items": retired.items.len(),
                "retired": retired.items,
                "native": native.is_some(),
            },
        });
        if let Some(before) = &files_before_op {
            marker["rewind"]["files_before_op"] = json!(before);
        }
        let marker_item = self.push(&mut st, TimelineKind::System, marker).await;
        let marker_rev = st.rev;
        store::note_rewind(
            &self.ctx,
            retired.id,
            agent.session_id.clone(),
            native.is_some(),
            &marker_item.id,
            marker_rev,
        )
        .await?;
        tracing::info!(agent = %agent.id, rev, retired = retired.items.len(), native = native.is_some(), "agent rewound");
        Ok(Rewound {
            retired: retired.items.len(),
            first_created_at: retired.first_created_at,
            files_before_op,
            retirement: retired.id,
        })
    }

    async fn native_fork(
        &self,
        agent: &Agent,
        prompts: &[crate::rewind::ProviderPrompt<'_>],
        rev: u64,
    ) -> ApiResult<Option<String>> {
        let Some(session) = agent.session_id.clone() else {
            return Ok(None);
        };
        let Some(native) = self
            .providers
            .plugin(&agent.provider)
            .and_then(|p| p.session_rewind())
        else {
            return Ok(None);
        };
        if crate::seed::pending(&self.ctx, &agent.id).await {
            return Ok(None);
        }
        let Some(ordinal) = prompts.iter().position(|p| p.first_rev() > rev) else {
            return Ok(None);
        };
        let prompt = prompts[ordinal].text();
        let ws = self.ctx.workspace(&agent.workspace_id).await?;
        let state_dir = self
            .providers
            .transcripts(&agent.provider)
            .map(|(_, dir)| dir);
        let launch = self
            .providers
            .resolve_agent(&agent.provider)
            .await
            .ok()
            .map(|l| crate::providers::plugin_launch(&l))
            .unwrap_or_default();
        let fork = paseo_plugin::RewindFork {
            session_id: session,
            model: agent.model.clone(),
            cwd: Self::run_dir(agent, &ws.path).into(),
            state_dir,
            launch,
            ordinal,
            prompt,
        };
        match native.fork_before_prompt(&fork).await {
            Ok(id) => Ok(Some(id)),
            Err(e) => {
                tracing::warn!(agent = %agent.id, "native rewind failed, seeding the transcript instead: {e:#}");
                Ok(None)
            }
        }
    }

    pub async fn undo_rewind(self: &Arc<Self>) -> ApiResult<Vec<String>> {
        let agent = {
            let mut st = self.st.lock().await;
            if st.agent.archived {
                return Err(ApiError::conflict("agent is archived"));
            }
            if st.busy || self.draining() {
                return Err(ApiError::conflict(
                    "the agent is running: stop it before undoing the rewind",
                ));
            }
            st.busy = true;
            st.agent.clone()
        };
        let result = self.undo_idle(&agent).await;
        let mut st = self.st.lock().await;
        self.run_next_or_idle(&mut st).await;
        result
    }

    async fn undo_idle(self: &Arc<Self>, agent: &Agent) -> ApiResult<Vec<String>> {
        let rw = store::latest_rewind(&self.ctx, &agent.id)
            .await?
            .ok_or_else(|| ApiError::conflict("there is no rewind to undo"))?;
        if store::active_after(&self.ctx, &agent.id, rw.marker_rev).await? {
            return Err(ApiError::conflict(
                "a turn has run after the rewind, so it can no longer be undone",
            ));
        }
        store::undo_retirement(&self.ctx, &agent.id, &rw).await?;
        let mut restored = vec![];
        for id in &rw.items {
            if let Some(item) = store::item(&self.ctx, &agent.id, id).await? {
                restored.push(Effect::both(item));
            }
        }
        let mut st = self.st.lock().await;
        if let Some(live) = st.live.take() {
            self.kill_conn(&live.conn).await;
        }
        self.apply(&mut st, restored).await;
        crate::seed::sent(&self.ctx, &agent.id).await;
        self.update(&mut st, |a| a.session_id = rw.prior_session.clone())
            .await;
        self.push(
            &mut st,
            TimelineKind::System,
            json!({
                "text": "Undid the rewind.",
                "rewind_undone": {"dropped": [rw.marker_id], "restored_items": rw.items.len()},
            }),
        )
        .await;
        tracing::info!(agent = %agent.id, restored = rw.items.len(), "rewind undone");
        Ok(rw.children)
    }

    fn publish_queue(&self, st: &State) {
        let list = queue_list(&st.queue);
        let changed = self.queue_tx.send_if_modified(|cur| {
            if *cur == list {
                return false;
            }
            *cur = list.clone();
            true
        });
        if changed {
            self.ctx.events.emit(
                "agent.queue",
                json!({"agent_id": st.agent.id, "prompts": list}),
            );
        }
    }

    async fn replace_queue(
        &self,
        st: &mut State,
        queue: VecDeque<Arc<Queued>>,
        op: Option<(&str, &PromptReceipt)>,
    ) -> ApiResult<()> {
        self.save_queue(st, queue, op).await?;
        self.publish_queue(st);
        Ok(())
    }

    async fn save_queue(
        &self,
        st: &mut State,
        queue: VecDeque<Arc<Queued>>,
        op: Option<(&str, &PromptReceipt)>,
    ) -> ApiResult<()> {
        let json = queue_json(st.inflight.as_ref(), &queue)?;
        store::save_queue(&self.ctx, &st.agent.id, json, op).await?;
        st.queue = queue;
        Ok(())
    }

    async fn hold_queue(&self, st: &mut State) -> ApiResult<()> {
        let mut queue = st.queue.clone();
        for row in queue.iter_mut().filter(|q| !q.held && !q.admitted) {
            let q = Arc::make_mut(row);
            q.held = true;
            q.steer = false;
        }
        self.replace_queue(st, queue, None).await
    }

    async fn clear_queue(&self, st: &mut State) -> ApiResult<usize> {
        let n = st.queue.len();
        if n > 0 {
            self.replace_queue(st, VecDeque::new(), None).await?;
        }
        Ok(n)
    }

    async fn remove_queue_at(&self, st: &mut State, index: usize) -> ApiResult<Arc<Queued>> {
        let mut queue = st.queue.clone();
        let q = queue
            .remove(index)
            .ok_or_else(|| ApiError::not_found("no queued prompt"))?;
        self.replace_queue(st, queue, None).await?;
        Ok(q)
    }

    async fn pop_queue(&self, st: &mut State) -> Option<Prompt> {
        let drain = self.draining.load(Ordering::SeqCst);
        if queue_held(&st.queue) {
            st.resume = None;
            return None;
        }
        if st.queue.front().is_none_or(|q| q.waits()) {
            return st.resume.take();
        }
        if drain != DRAIN_OPEN {
            st.holder_queue_paused |= drain == DRAIN_HOLDER;
            return None;
        }
        match self.take_queued(st, None).await {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::error!(agent = %st.agent.id, "could not take queued prompt: {e}");
                None
            }
        }
    }

    async fn take_queued(&self, st: &mut State, promote: Option<usize>) -> ApiResult<Prompt> {
        let mut queue = st.queue.clone();
        let target = promote.or_else(|| {
            let id = st.promoted.as_deref()?;
            queue.iter().position(|q| q.id == id)
        });
        let mut q = match target {
            Some(i) if queue_held(&queue) => {
                release_queue(&mut queue, i + 1);
                Queued::take_prefix(&mut queue, 0)?
            }
            Some(i) => Queued::take_prefix(&mut queue, i)?,
            None => Queued::take_prefix(&mut queue, 0)?,
        };
        if target.is_none()
            && let Some(thread) = q.thread_post()
        {
            let following_posts = queue
                .iter()
                .take_while(|next| next.held == q.held && next.thread_post() == Some(thread))
                .count();
            for next in queue.drain(..following_posts) {
                q.p.text.push_str("\n\n");
                q.p.text.push_str(&next.p.text);
            }
        }
        q.held = false;
        q.admitted = true;
        let p = q.p.clone();
        let before = st.inflight.replace(Arc::new(q));
        if let Err(e) = self.save_queue(st, queue, None).await {
            st.inflight = before;
            return Err(e);
        }
        if p.switch.is_some() {
            self.publish_queue(st);
        }
        Ok(p)
    }

    async fn has_saved_queue(&self) -> bool {
        let st = self.st.lock().await;
        !st.queue.is_empty()
            && !queue_held(&st.queue)
            && !st.queue.front().is_some_and(|q| q.waits())
    }

    async fn put_switch_first(
        &self,
        st: &mut State,
        switch: ProviderSwitch,
        text: String,
    ) -> ApiResult<String> {
        if st.agent.archived {
            return Err(ApiError::conflict("agent is archived"));
        }
        self.providers.require_enabled(&switch.provider)?;
        let mut queue = st.queue.clone();
        queue.retain(|q| !q.waits());
        let q = Queued::new(Prompt {
            text,
            images: Vec::new(),
            uploaded_images: Vec::new(),
            sender: SWITCH_SENDER.into(),
            source: None,
            switch: Some(switch),
            origin: None,
        });
        let id = q.id.clone();
        queue.push_front(Arc::new(q));
        self.replace_queue(st, queue, None).await?;
        Ok(id)
    }

    pub(crate) async fn queue_switch(&self, mut switch: ProviderSwitch) -> ApiResult<()> {
        switch.when_settled = true;
        let mut st = self.st.lock().await;
        self.put_switch_first(&mut st, switch, String::new())
            .await?;
        Ok(())
    }

    pub(crate) async fn force_switch(
        self: &Arc<Self>,
        mut switch: ProviderSwitch,
        resume: String,
        by: &str,
    ) -> ApiResult<()> {
        switch.when_settled = false;
        let id = {
            let mut st = self.st.lock().await;
            self.put_switch_first(&mut st, switch, resume).await?
        };
        self.promote_by_cancel(&id, by).await?;
        let (me, by) = (self.clone(), by.to_string());
        tokio::spawn(async move {
            tokio::time::sleep(FORCE_STOP_AFTER).await;
            let (live, key) = {
                let st = me.st.lock().await;
                if !st.busy || !st.queue.iter().any(|q| q.id == id) {
                    return;
                }
                (st.live.clone(), format!("turn:{}", st.turn))
            };
            if let Err(e) = me.force_stop(live, &key, &by).await {
                tracing::warn!(agent = %me.agent().id, "forced switch: {e}");
            }
        });
        Ok(())
    }

    pub(crate) async fn switch_waits(&self) -> bool {
        let st = self.st.lock().await;
        !st.agent.archived && !st.deleted && st.queue.front().is_some_and(|q| q.waits())
    }

    pub(crate) async fn run_waiting_switch(self: &Arc<Self>) -> ApiResult<()> {
        let mut st = self.st.lock().await;
        if st.busy
            || st.provider_turn.is_some()
            || self.draining()
            || st.agent.archived
            || !st.queue.front().is_some_and(|q| q.waits())
        {
            return Ok(());
        }
        let p = self.take_queued(&mut st, Some(0)).await?;
        st.busy = true;
        self.start_turn(&mut st, p).await;
        Ok(())
    }

    fn resume_after_switch(st: &mut State) {
        if let Some(q) = st.queue.front_mut().filter(|q| q.waits()) {
            Arc::make_mut(q).p.text = SWITCH_RESUME.into();
        }
    }

    async fn resume_holder_queue(self: &Arc<Self>, st: &mut State) {
        if st.holder_queue_paused && !self.draining() {
            st.holder_queue_paused = false;
            if !st.busy
                && !st.deleted
                && !st.agent.archived
                && let Some(next) = self.pop_queue(st).await
            {
                st.busy = true;
                self.start_turn(st, next).await;
            }
        }
    }

    pub fn queue(&self) -> Vec<QueuedPrompt> {
        self.queue_tx.borrow().clone()
    }

    pub fn queue_watch(&self) -> watch::Receiver<Vec<QueuedPrompt>> {
        self.queue_tx.subscribe()
    }

    async fn promote_by_cancel(&self, prompt: &str, by: &str) -> ApiResult<PromoteResult> {
        let mut st = self.st.lock().await;
        let i = st
            .queue
            .iter()
            .position(|q| q.id == prompt && !q.admitted)
            .ok_or_else(|| ApiError::not_found(format!("no queued prompt {prompt}")))?;
        if !st.busy && self.draining() {
            return Err(ApiError::conflict(
                "the daemon is handing over to an upgrade; queued prompts run after it",
            ));
        }
        if !st.busy {
            let Some(me) = self.me.upgrade() else {
                return Err(ApiError::not_found("agent is gone"));
            };
            let p = self.take_queued(&mut st, Some(i)).await?;
            st.busy = true;
            me.start_turn(&mut st, p).await;
            let queue = queue_list(&st.queue);
            drop(st);
            return Ok(PromoteResult {
                cancelled: false,
                steered: false,
                queue,
            });
        }
        if queue_held(&st.queue) {
            let mut queue = st.queue.clone();
            release_queue(&mut queue, i + 1);
            self.replace_queue(&mut st, queue, None).await?;
        }
        let a = &st.agent;
        tracing::info!(agent = %a.id, provider = %a.provider, by, "queued prompt promoted");
        st.promoted = Some(prompt.to_string());
        let pending = self.mark_cancelled(&mut st, by).await;
        let queue = queue_list(&st.queue);
        drop(st);
        self.send_cancel(pending).await?;
        Ok(PromoteResult {
            cancelled: true,
            steered: false,
            queue,
        })
    }

    pub async fn react(
        self: &Arc<Self>,
        item_id: &str,
        emoji: &str,
        anchor: Option<ReactionAnchor>,
        by: &str,
    ) -> ApiResult<TimelineItem> {
        let mut st = self.st.lock().await;
        if st.agent.archived {
            return Err(ApiError::conflict("agent is archived"));
        }
        let mut item = store::item(&self.ctx, &st.agent.id, item_id)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("no timeline item {item_id}")))?;
        if item.kind != TimelineKind::AssistantMessage {
            return Err(ApiError::bad_request("only a reply takes a reaction"));
        }
        if !item.done {
            return Err(ApiError::conflict("the reply is still streaming"));
        }
        let mut reactions = item.data["reactions"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let anchor_json = anchor
            .as_ref()
            .map(|a| serde_json::to_value(a).unwrap_or(Value::Null));
        if !reactions
            .iter()
            .any(|r| r["emoji"] == emoji && r.get("anchor") == anchor_json.as_ref())
        {
            let mut chip = json!({"emoji": emoji, "by": by, "at": now_ms()});
            if let Some(a) = anchor_json {
                chip["anchor"] = a;
            }
            reactions.push(chip);
            item.data["reactions"] = Value::Array(reactions);
            self.apply(&mut st, vec![Effect::both(item.clone())]).await;
            item.rev = Some(st.rev);
        }
        Ok(item)
    }

    async fn queue_draft(&self, prompt: &str) -> ApiResult<Prompt> {
        let st = self.st.lock().await;
        let q = st
            .queue
            .iter()
            .find(|q| q.id == prompt && !q.admitted)
            .ok_or_else(|| ApiError::not_found(format!("no queued prompt {prompt}")))?;
        if !q.editable() {
            return Err(ApiError::forbidden("only a user prompt can be edited"));
        }
        Ok(q.p.clone())
    }

    pub async fn remove_queued(&self, prompt: &str) -> ApiResult<Vec<QueuedPrompt>> {
        let mut st = self.st.lock().await;
        let i = st
            .queue
            .iter()
            .position(|q| q.id == prompt && !q.admitted)
            .ok_or_else(|| ApiError::not_found(format!("no queued prompt {prompt}")))?;
        self.remove_queue_at(&mut st, i).await?;
        Ok(queue_list(&st.queue))
    }

    async fn begin_turn(&self, st: &mut State, p: &Prompt) {
        st.cancelled = false;
        st.cancelled_by = None;
        st.turn_account = p.origin.as_ref().and_then(|o| o.account_id.clone());
        st.promoted = None;
        st.turn += 1;
        st.last_active = Instant::now();
        st.reported_to.clear();
        st.turn_notices = match st.inflight.as_deref() {
            Some(q) => turn_notices(std::iter::once(&q.p).chain(q.batch.iter().map(|b| &b.p))),
            None => turn_notices(std::iter::once(p)),
        };
        if st.turn_notices.is_none() && !p.is_command() {
            st.resume = None;
        }
        if let Some(q) = st.inflight.clone() {
            for row in std::iter::once(q.as_ref()).chain(&q.batch) {
                if !store::user_message_shown(&self.ctx, &st.agent.id, &row.id)
                    .await
                    .unwrap_or(false)
                {
                    let mut data = row.p.user_data(true);
                    data["prompt"] = json!(row.id);
                    if let Some(batch) = q.batch_id() {
                        data["batch"] = json!(batch);
                    }
                    self.push(st, TimelineKind::UserMessage, data).await;
                }
            }
        } else {
            self.push(st, TimelineKind::UserMessage, p.user_data(true))
                .await;
        }
        self.publish_queue(st);
        let prompted_at = Some(now_ms());
        self.update(st, |a| {
            a.last_turn_at = prompted_at;
            a.last_user_message_at = prompted_at;
        })
        .await;
        if p.source.is_none() {
            self.dismiss_async_questions(st).await;
        }
        let _ = self
            .clear_attention(
                &st.agent.id,
                &[AttentionKind::AgentFinished, AttentionKind::AgentError],
            )
            .await;
        let name_it = st.auto_title;
        st.auto_title = false;
        let live = st.live.as_ref().is_some_and(|l| !l.conn.is_closed());
        self.update(st, |a| {
            a.status = if live {
                AgentStatus::Running
            } else {
                AgentStatus::Starting
            };
            if name_it {
                a.title = first_line(&p.text, 60);
            }
        })
        .await;
        if name_it {
            self.autoname(st, &p.text);
        }
    }

    async fn clear_attention(&self, agent_id: &str, kinds: &[AttentionKind]) -> ApiResult<()> {
        for k in kinds {
            attention::clear_for_agent(&self.ctx, agent_id, Some(*k)).await;
        }
        Ok(())
    }

    fn autoname(&self, st: &State, prompt: &str) {
        let llm = self.ctx.services.get::<dyn LlmService>();
        let Some(me) = self.me.upgrade() else { return };
        let (prompt, provisional, ws, agent) = (
            prompt.to_string(),
            st.agent.title.clone(),
            st.agent.workspace_id.clone(),
            st.agent.id.clone(),
        );
        tokio::spawn(async move {
            let schema = json!({"type": "object", "properties": {"title": {"type": "string"}}, "required": ["title"]});
            let instructions =
                "Name this coding task in at most six words. No quotes, no trailing period.";
            let titled = match &llm {
                Some(llm) => Some(llm.generate_json(instructions, &prompt, schema).await),
                None => None,
            };
            match titled {
                None => {}
                Some(Ok(v)) => {
                    if let Some(t) = v
                        .get("title")
                        .and_then(Value::as_str)
                        .map(|t| first_line(t, 60))
                        && !t.is_empty()
                    {
                        let mut st = me.st.lock().await;
                        if st.agent.title == provisional {
                            me.update(&mut st, |a| a.title = t).await;
                        }
                    }
                }
                Some(Err(e)) => tracing::debug!("agent autoname failed: {e}"),
            }
            if let Err(e) = (Host::Autoname {
                id: ws,
                agent,
                text: prompt,
            })
            .run(&me.ctx)
            .await
            {
                tracing::debug!("workspace.autoname: {e}");
            }
        });
    }

    async fn turn_loop(self: Arc<Self>, first: Prompt, mut turn: u64) {
        let mut p = first;
        loop {
            let mut outcome = self.run_turn(&p, turn).await;
            if self.ctx.cancel.is_cancelled() {
                return;
            }
            let mut st = self.st.lock().await;
            if st.turn != turn {
                return;
            }
            st.in_turn = false;
            st.recovery_slot = None;
            if let Err(e) = self.settle_inflight(&mut st).await {
                tracing::error!(agent = %st.agent.id, "could not drop the unsent prompt from the queue: {e}");
            }
            if outcome.as_ref().is_ok_and(|reason| reason == "end_turn")
                && let Some(error) = st.tl.turn_error()
            {
                outcome = Err(ApiError::internal(error));
            }
            let effects = st.tl.end_turn();
            self.apply(&mut st, effects).await;
            if st.agent.archived {
                st.busy = false;
                return;
            }
            let reason = match outcome {
                Ok(reason) => reason,
                Err(_) if st.cancelled => "cancelled".into(),
                Err(e) => {
                    let message = e.message.clone();
                    let unavailable = e
                        .data
                        .as_ref()
                        .and_then(|d| d.get(PROVIDER_UNAVAILABLE))
                        .cloned();
                    let mut item = json!({"message": message, "code": e.code});
                    if let Some(kind) = &unavailable {
                        item[PROVIDER_UNAVAILABLE] = kind.clone();
                    }
                    self.push(&mut st, TimelineKind::Error, item).await;
                    if unavailable.is_some() {
                        Self::resume_after_switch(&mut st);
                    }
                    if !st.queue.is_empty()
                        && self.draining.load(Ordering::SeqCst) != DRAIN_HOLDER
                        && let Err(e) = self.hold_queue(&mut st).await
                    {
                        tracing::error!(agent = %st.agent.id, "could not pause queued prompts: {e}");
                    }
                    st.busy = false;
                    st.resume = None;
                    self.update(&mut st, |a| a.status = AgentStatus::Error)
                        .await;
                    let (id, ws, title, bg) = (
                        st.agent.id.clone(),
                        st.agent.workspace_id.clone(),
                        st.agent.title.clone(),
                        st.agent.background,
                    );
                    drop(st);
                    raise_attention(&self.ctx, bg, AttentionKind::AgentError, &id, &ws, &title)
                        .await;
                    let mut event = json!({"agent_id": id, "workspace_id": ws, "message": message});
                    if let Some(kind) = unavailable {
                        event[PROVIDER_UNAVAILABLE] = kind;
                    }
                    agent_api::record(&self.ctx, &id, "agent.error", event).await;
                    return;
                }
            };
            let mut end = json!({"reason": reason});
            if reason == "cancelled"
                && let Some(by) = &st.cancelled_by
            {
                end["cancelled_by"] = json!(by);
            }
            if reason == "cancelled"
                && let Some(prompt) = &st.promoted
            {
                end["promoted"] = json!(prompt);
            }
            self.push(&mut st, TimelineKind::TurnEnd, end).await;
            self.update(&mut st, |a| a.last_turn_at = Some(now_ms()))
                .await;
            agent_api::record(
                &self.ctx,
                &st.agent.id,
                "agent.turn_finished",
                json!({"agent_id": st.agent.id, "workspace_id": st.agent.workspace_id, "reason": reason, "rev": st.rev}),
            )
            .await;
            if let Some(next) = self.pop_queue(&mut st).await {
                if next.switch.is_some() {
                    tokio::spawn(self.clone().switch_then_turn(next));
                    return;
                }
                self.begin_turn(&mut st, &next).await;
                turn = st.turn;
                p = next;
                continue;
            }
            st.busy = false;
            st.last_active = Instant::now();
            self.update(&mut st, |a| a.status = AgentStatus::Idle).await;
            let (id, ws, title, bg) = (
                st.agent.id.clone(),
                st.agent.workspace_id.clone(),
                st.agent.title.clone(),
                st.agent.background,
            );
            drop(st);
            if reason == "cancelled" {
                return;
            }
            agent_api::record(
                &self.ctx,
                &id,
                "agent.finished",
                json!({"agent_id": id, "workspace_id": ws, "title": title}),
            )
            .await;
            raise_attention(
                &self.ctx,
                bg,
                AttentionKind::AgentFinished,
                &id,
                &ws,
                &title,
            )
            .await;
            return;
        }
    }

    async fn run_turn(self: &Arc<Self>, p: &Prompt, turn: u64) -> ApiResult<String> {
        let live = self.ensure_live(SessionStart::Prompt(turn)).await?;
        let (mut blocks, images_dropped) = {
            let mut st = self.st.lock().await;
            st.recovery_slot = None;
            if st.turn != turn {
                return Ok("cancelled".into());
            }
            if st.agent.status == AgentStatus::Starting {
                self.update(&mut st, |a| a.status = AgentStatus::Running)
                    .await;
            }
            p.blocks(
                st.inflight.as_ref().map_or(&[], |q| q.batch.as_slice()),
                live.images,
            )
        };
        let ws = self.ctx.workspace(&self.agent().workspace_id).await.ok();
        let voice = self.st.lock().await.voice_instructions.clone();
        if let Some(voice) = &voice {
            blocks.insert(0, json!({"type": "text", "text": voice}));
        }
        let instructions = if live.instructions_sent.load(Ordering::Relaxed) {
            None
        } else {
            let profile = self.st.lock().await.system_prompt.clone();
            let jj = ws.as_ref().and_then(crate::jj::instructions);
            let build = self.ctx.config.home.join("build-shims/paseo-build").is_file().then(|| {
                "For build, test or parallel implementation work, use the paseo-build skill when available. \
                 Check paseo-build list for project recipes. Coordinate one integrated verification of the final snapshot.".to_owned()
            });
            let deps = live.deps_selected.then(|| {
                "When adding or upgrading Rust, JavaScript or TypeScript dependencies or setting up a new crate or app, use the paseo-deps skill when available. \
                 Reuse compatible workspace dependencies and package caches. Keep multiple versions only when required for compatibility. \
                 Limit changes to the task unless asked for project-wide consolidation.".to_owned()
            });
            let parts: Vec<String> = profile
                .into_iter()
                .chain(jj)
                .chain(build)
                .chain(deps)
                .collect();
            (!parts.is_empty()).then(|| parts.join("\n\n"))
        };
        let shared = ws.as_ref().is_some_and(crate::jj::shared);
        if !shared {
            live.shared_sent.store(false, Ordering::Relaxed);
        }
        let addendum = shared && !live.shared_sent.load(Ordering::Relaxed);
        if addendum {
            blocks.insert(0, instructions_block(crate::jj::SHARED_ADDENDUM));
        }
        if let Some(instructions) = &instructions {
            blocks.insert(0, instructions_block(instructions));
        }
        let seed_of = self.agent().id;
        let seeded = match crate::seed::pending_block(&self.ctx, &seed_of, live.embedded).await {
            Some(b) => {
                blocks.insert(0, b);
                true
            }
            None => false,
        };
        let gate = self.send_gate.lock().await;
        {
            let mut st = self.st.lock().await;
            if st.turn != turn {
                return Ok("cancelled".into());
            }
            let settled = self.settle_inflight(&mut st).await;
            if st.cancelled {
                return Ok("cancelled".into());
            }
            settled?;
            st.in_turn = true;
            st.provider_turn = None;
            st.skip_replay = false;
            let effects = st.tl.finish_open();
            self.apply(&mut st, effects).await;
            if images_dropped {
                self.push(
                    &mut st,
                    TimelineKind::System,
                    text("This agent does not accept images; they were not sent."),
                )
                .await;
            }
        }
        if let Some(worker) = live.worker() {
            worker.begin_turn();
        }
        let params = json!({"sessionId": live.session_id, "prompt": blocks});
        let reply = if live.prompt_steering {
            self.open_lane(&live, turn, params).await?;
            None
        } else {
            let sent = live.conn.send_request("session/prompt", params).await;
            Some(sent.map_err(provider_error)?)
        };
        if instructions.is_some() {
            live.instructions_sent.store(true, Ordering::Relaxed);
        }
        if voice.is_some() {
            let mut st = self.st.lock().await;
            if st.voice_instructions == voice {
                st.voice_instructions = None;
            }
        }
        if addendum {
            live.shared_sent.store(true, Ordering::Relaxed);
        }
        drop(gate);
        if seeded {
            crate::seed::sent(&self.ctx, &seed_of).await;
        }
        let Some(reply) = reply else {
            return self.run_lane(&live, turn).await;
        };
        let res = reply.await.map_err(provider_error)?;
        if live.native_codex
            && let Some(text) = res["codexProposal"].as_str()
        {
            let request = paseo_codex::codex::plans::request(text);
            if !self.policy_answers_plan(&request, text).await {
                self.open_permission(
                    &request,
                    Some(json!({"async":true,"codex_plan":true})),
                    CancellationToken::new(),
                )
                .await;
            }
        }
        let reason = res
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("end_turn")
            .to_string();
        if reason == "end_turn" && self.settle_background_tools(&live, turn).await {
            return Ok("cancelled".into());
        }
        Ok(reason)
    }

    async fn settle_background_tools(&self, live: &Live, turn: u64) -> bool {
        let mut deferred = false;
        let cancelled = loop {
            let notified = self.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut st = self.st.lock().await;
                if st.turn != turn {
                    return true;
                }
                let open = st.tl.keeps_turn_open();
                if !deferred {
                    if !open {
                        return false;
                    }
                    deferred = true;
                    st.deferring = true;
                    st.deferred_reply_done = false;
                }
                if st.cancelled {
                    break true;
                }
                if live.conn.is_closed() || self.ctx.cancel.is_cancelled() {
                    break false;
                }
                if !open && (st.deferred_reply_done || st.last_active.elapsed() >= DEFER_QUIET) {
                    break false;
                }
            }
            tokio::select! {
                () = notified => {}
                () = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        };
        let mut st = self.st.lock().await;
        if st.turn == turn {
            st.deferring = false;
            st.deferred_reply_done = false;
        }
        cancelled
    }

    async fn ensure_live(self: &Arc<Self>, start: SessionStart) -> ApiResult<Live> {
        let _start = self.start_lock.lock().await;
        if self.ctx.cancel.is_cancelled() {
            return Err(ApiError::unavailable("daemon is shutting down"));
        }
        let (agent, epoch) = {
            let mut st = self.st.lock().await;
            if st.agent.archived {
                return Err(ApiError::conflict("agent is archived"));
            }
            if matches!(start, SessionStart::Prompt(turn) if turn != st.turn) {
                return Err(ApiError::conflict(
                    "agent turn changed while opening the provider",
                ));
            }
            if let Some(l) = &st.live
                && !l.conn.is_closed()
            {
                return Ok(l.clone());
            }
            st.live = None;
            (st.agent.clone(), st.epoch)
        };
        let ws = self.ctx.workspace(&agent.workspace_id).await?;
        let mut launch = tokio::select! {
            launch = self.providers.resolve_agent(&agent.provider) => launch?,
            _ = self.ctx.cancel.cancelled() => return Err(ApiError::unavailable("daemon is shutting down")),
        };
        #[cfg(unix)]
        {
            let dir = self.ctx.config.home.join("build-shims");
            if dir.join("paseo-build").is_file() {
                crate::jj::prepend_path(&mut launch.env, &dir);
            }
        }
        launch.env.insert("PASEO_AGENT_ID".into(), agent.id.clone());
        if let Some(jj) = self.jj() {
            jj.launch_env(Path::new(&ws.path), &agent.id, &mut launch)
                .await;
        }
        let token = {
            let mut st = self.st.lock().await;
            if st.epoch != epoch || st.agent.archived {
                return Err(ApiError::conflict(
                    "agent changed while opening the provider",
                ));
            }
            if matches!(start, SessionStart::Prompt(_)) && st.cancelled {
                return Err(ApiError::conflict(
                    "prompt cancelled while opening the provider",
                ));
            }
            st.token.take()
        };
        let token = match token {
            Some(t) => t,
            None => issue_token(&self.ctx, &agent).await?,
        };
        let pc = host::project_config(&self.ctx, &ws.id)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!("project config for {}: {e}", ws.id);
                ProjectConfig::default()
            });
        let handler: Arc<dyn Handler> = self.clone();
        let started = now_ms();
        let conn = Conn::spawn(
            &launch,
            Path::new(&Self::run_dir(&agent, &ws.path)),
            handler,
        )
        .map_err(|e| ApiError::unavailable(e.to_string()))?;
        *self.proc_slot() = Some(conn.clone());
        if self.ctx.cancel.is_cancelled() {
            self.kill_conn(&conn).await;
            return Err(ApiError::unavailable("daemon is shutting down"));
        }
        if let Some(pid) = conn.pid() {
            procs::record(&self.ctx, pid, &agent.id).await;
        } else {
            tokio::spawn(procs::follow(
                self.ctx.clone(),
                conn.linked_pids(),
                agent.id.clone(),
            ));
        }
        let handshake = self.handshake(&conn, &agent, &ws, &token, &pc, start);
        let result = if start == SessionStart::Reload {
            tokio::time::timeout(RELOAD_HANDSHAKE_TIMEOUT, handshake)
                .await
                .unwrap_or_else(|_| Err(ApiError::unavailable("provider session reload timed out")))
        } else {
            handshake.await
        };
        match result {
            Ok(mut live) => {
                live.runs_since = (start != SessionStart::Import).then_some(started);
                let mut st = self.st.lock().await;
                if st.epoch != epoch {
                    drop(st);
                    self.kill_conn(&conn).await;
                    let _ = self.ctx.auth.revoke_agent(&agent.id).await;
                    return Err(ApiError::conflict("agent was archived while starting"));
                }
                st.last_active = Instant::now();
                *paseo_core::lock(&self.idle_clocks) = Default::default();
                st.live = Some(live.clone());
                st.token = Some(token);
                drop(st);
                if let Some(jj) = self.jj() {
                    jj.enter(Path::new(&ws.path), &agent.id);
                }
                if let Some(pid) = conn.pid() {
                    procs::refresh(&self.ctx, pid).await;
                }
                Ok(live)
            }
            Err(e) => {
                self.kill_conn(&conn).await;
                let mut st = self.st.lock().await;
                if st.epoch == epoch {
                    st.token = Some(token);
                } else {
                    drop(st);
                    let _ = self.ctx.auth.revoke_agent(&agent.id).await;
                }
                Err(e)
            }
        }
    }

    async fn handshake(
        &self,
        conn: &Arc<Conn>,
        agent: &Agent,
        ws: &Workspace,
        token: &str,
        pc: &ProjectConfig,
        start: SessionStart,
    ) -> ApiResult<Live> {
        let t0 = Instant::now();
        let init = conn
            .request("initialize", initialize_params())
            .await
            .map_err(internal)?;
        let native_codex = self.providers.base(&agent.provider) == "codex"
            && init["_meta"]["paseo"]["codexAppServer"] == true;
        let direct = native_codex || conn.claude_native;
        let init_ms = t0.elapsed().as_millis();
        let caps = &init["agentCapabilities"];
        let load_session = caps["loadSession"].as_bool() == Some(true);
        let http = caps["mcpCapabilities"]["http"].as_bool() == Some(true);
        let images = caps["promptCapabilities"]["image"].as_bool() == Some(true);
        let embedded = caps["promptCapabilities"]["embeddedContext"].as_bool() == Some(true);
        let inject_paseo = profiles::mcp_injection_enabled(&self.ctx).await?;
        let mcp = mcp_servers(&self.ctx, pc, token, http, inject_paseo);
        let names = mcp
            .iter()
            .filter_map(|s| s["name"].as_str().map(String::from))
            .collect();
        let cwd = Self::run_dir(agent, &ws.path);
        {
            let mut st = self.st.lock().await;
            st.tl.set_mcp_servers(names);
            st.session_cwd = Some(cwd.clone());
        }
        let mut new_params = json!({"cwd": cwd, "mcpServers": mcp});
        if conn.claude_native
            && http
            && inject_paseo
            && !pc.mcp.contains_key("paseo")
            && let Some(index) = mcp.iter().position(|server| server["name"] == "paseo")
        {
            new_params["mcpServers"][index]["paseoBuiltin"] = json!(true);
        }
        if let Some(meta) = self
            .providers
            .tasks(&agent.provider)
            .and_then(|p| p.session_meta(&init))
        {
            new_params["_meta"] = meta;
        }
        if conn.claude_native {
            new_params["_meta"]["paseo"] = json!({});
        }
        let (session_id, resp) = match (&agent.session_id, load_session) {
            (Some(sid), true) => {
                {
                    let mut st = self.st.lock().await;
                    st.drop_updates = start != SessionStart::Import;
                    st.importing = (start == SessionStart::Import).then(ImportMetadata::default);
                }
                let mut params = new_params.clone();
                params["sessionId"] = json!(sid);
                if conn.claude_native {
                    params["_meta"]["paseo"]["replay"] = json!(start == SessionStart::Import);
                }
                if let Some(meta) =
                    store::resume_metadata_for(&self.ctx, &agent.id, &agent.provider, sid).await?
                {
                    params["_meta"]["paseo"]["resumeMetadata"] = meta;
                }
                let r = conn.request("session/load", params).await;
                let waited = r.is_ok() && self.await_load_replay(conn, &agent.provider).await;
                let mut st = self.st.lock().await;
                st.drop_updates = false;
                st.skip_replay = waited;
                drop(st);
                match r {
                    Ok(v) => {
                        if let Some((reader, dir)) =
                            self.providers.subagent_transcripts(&agent.provider, false)
                        {
                            let (id, folder) = (sid.clone(), PathBuf::from(&cwd));
                            tokio::task::spawn_blocking(move || {
                                reader.session_loaded(&dir, &folder, &id)
                            })
                            .await
                            .map_err(internal)?;
                        }
                        (sid.clone(), v)
                    }
                    Err(e) if direct || !matches!(start, SessionStart::Prompt(_)) => {
                        return Err(provider_error(e));
                    }
                    Err(e) => {
                        let msg = format!(
                            "Could not resume the previous session ({e}); started a new one."
                        );
                        let mut st = self.st.lock().await;
                        self.push(&mut st, TimelineKind::System, text(msg)).await;
                        drop(st);
                        self.new_session(conn, new_params).await?
                    }
                }
            }
            (Some(_), false) if !matches!(start, SessionStart::Prompt(_)) => {
                return Err(ApiError::unsupported(format!(
                    "provider {} cannot load sessions",
                    agent.provider
                )));
            }
            (Some(_), false) => {
                let mut st = self.st.lock().await;
                self.push(
                    &mut st,
                    TimelineKind::System,
                    text("This provider cannot resume sessions; started a new one."),
                )
                .await;
                drop(st);
                self.new_session(conn, new_params).await?
            }
            (None, _) => self.new_session(conn, new_params).await?,
        };

        tracing::info!(
            agent = %agent.id,
            provider = %agent.provider,
            resumed = agent.session_id.is_some(),
            spawn_and_initialize_ms = init_ms,
            session_ms = t0.elapsed().as_millis() - init_ms,
            "agent adapter started"
        );
        let Reported {
            modes,
            mut cur_mode,
            mode_cfg,
            models,
            mut cur_model,
            model_cfg,
        } = reported(&resp, self.per_model_thinking(&agent.provider));
        let mut opts = resp["configOptions"].clone();
        {
            let mut st = self.st.lock().await;
            st.mode_cfg = mode_cfg.clone();
            st.model_cfg = model_cfg.clone();
        }
        self.providers
            .remember(&self.ctx, &agent.provider, Catalog { models, modes })
            .await?;
        let Catalog { models, modes } = self.providers.catalog(&agent.provider);
        let auto = self.auto_accept(&agent.provider);
        let wanted_mode = agent.mode.clone().or_else(|| {
            auto.as_ref()
                .filter(|a| a.mode.is_default)
                .map(|a| a.mode.id.clone())
        });
        let native_want = native_mode(auto.as_ref(), wanted_mode.clone()).map(|mode| {
            match (native_codex, mode.as_str()) {
                (true, "agent") => "auto".to_owned(),
                (true, "agent-full-access") => "full-access".to_owned(),
                _ => mode,
            }
        });
        if let Some(want) = &native_want
            && cur_mode.as_ref() != Some(want)
            && modes.iter().any(|m| &m.id == want)
        {
            match set_value(conn, &session_id, mode_cfg.as_deref(), "mode", want).await {
                Ok(r) => {
                    cur_mode = Some(want.clone());
                    after_set(&mut opts, &r, mode_cfg.as_deref(), want);
                }
                Err(e) => {
                    self.system(&format!("Could not set mode {want}: {e}"))
                        .await
                }
            }
        }
        let mut wanted = self.st.lock().await.options.clone();
        let model_with_effort = agent.model.as_deref().and_then(|model| {
            wanted.get("thought_level").and_then(|effort| {
                let base = model.split_once('[').map_or(model, |(base, _)| base);
                let variant = format!("{base}[{effort}]");
                models.iter().any(|m| m.id == variant).then_some(variant)
            })
        });
        if model_with_effort.is_some() {
            wanted.remove("thought_level");
        }
        let requested_model = model_with_effort.as_deref().or(agent.model.as_deref());
        let listed = |want: &str| models.iter().any(|m| m.id == want);
        let plugin = self.providers.plugin(&agent.provider);
        let runs_unlisted = plugin.as_ref().is_some_and(|p| p.runs_unlisted_models());
        let sets_unchecked =
            models.is_empty() && plugin.is_some_and(|p| p.sets_model_without_list());
        if let Some(want) = requested_model
            && cur_model.as_deref() != Some(want)
            && !models.is_empty()
            && !runs_unlisted
            && !listed(want)
        {
            let offered = models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(ApiError::bad_request(format!(
                "Model {want} is not offered by provider {}. Offered models: {offered}",
                agent.provider
            )));
        } else if let Some(want) = requested_model
            && cur_model.as_deref() != Some(want)
            && (runs_unlisted || sets_unchecked || listed(want))
        {
            match set_value(conn, &session_id, model_cfg.as_deref(), "model", want).await {
                Ok(r) => {
                    cur_model = Some(want.to_owned());
                    after_set(&mut opts, &r, model_cfg.as_deref(), want);
                }
                Err(e) if !listed(want) => {
                    return Err(ApiError::bad_request(format!(
                        "Provider {} cannot run model {want}: {e}",
                        agent.provider
                    )));
                }
                Err(e) => {
                    self.system(&format!("Could not set model {want}: {e}"))
                        .await
                }
            }
        }
        for (key, want) in &wanted {
            let Some(o) = find_option(&opts, key) else {
                self.system(&format!("This agent has no option {key}"))
                    .await;
                continue;
            };
            if is_mode_option(o, mode_cfg.as_deref()) {
                self.system(&format!(
                    "Option {key} sets the mode; set the mode with `mode` instead"
                ))
                .await;
                continue;
            }
            if o["currentValue"].as_str() == Some(want) {
                continue;
            }
            let cfg = o["id"].as_str().unwrap_or(key).to_string();
            match set_value(conn, &session_id, Some(&cfg), "option", want).await {
                Ok(r) => after_set(&mut opts, &r, Some(&cfg), want),
                Err(e) => {
                    self.system(&format!("Could not set {key} to {want}: {e}"))
                        .await
                }
            }
        }
        if mode_cfg.is_some()
            && let Some((_, _, Some(cur))) = config_select(&opts, "mode")
        {
            cur_mode = Some(cur);
        }
        if model_cfg.is_some()
            && let Some((_, _, Some(cur))) = config_select(&opts, "model")
        {
            cur_model = Some(cur);
        }
        if let Some(m) = &cur_model
            && self.per_model_thinking(&agent.provider)
        {
            let levels = config_select(&opts, "thought_level")
                .map(|(_, list, _)| list)
                .unwrap_or_default();
            self.providers
                .remember_thinking(&self.ctx, &agent.provider, m, levels)
                .await?;
        }
        let looser = |want: &str| {
            let tier = |mode: &str| {
                let mode = self.providers.privilege(&agent.provider, Some(mode.into()));
                mode.permission.map(|p| p.tier)
            };
            let cur = cur_mode.as_deref().and_then(tier);
            tier(want).zip(cur).is_some_and(|(want, cur)| cur > want)
        };
        if let Some(want) = native_want.as_ref()
            && (direct || (agent.parent.is_some() && cur_mode.is_some()) || looser(want))
            && cur_mode.as_ref() != Some(want)
        {
            let cur = cur_mode.as_deref().unwrap_or("an unknown mode");
            let msg = format!("This agent must run in mode {want}, but its session is in {cur}");
            self.system(&msg).await;
            return Err(ApiError::forbidden(msg));
        }
        let mut capabilities = vec!["rewind".to_string()];
        if opts
            .as_array()
            .is_some_and(|a| a.iter().any(|o| o["type"] == "select"))
        {
            capabilities.push("set_option".to_string());
        }
        if !modes.is_empty() {
            capabilities.push("set_mode".to_string());
        }
        if !models.is_empty() || sets_unchecked {
            capabilities.push("set_model".to_string());
        }
        let prompt_steering = self.steers_with_prompts(&agent.provider);
        if prompt_steering || paseo_provider::acp::steering_supported(&init) {
            capabilities.push("steer".to_string());
        }
        let tasks = self.start_tasks(conn, &session_id, agent, ws, &init).await;
        if let Some(worker) = tasks.as_ref().and_then(|tasks| tasks.worker.as_ref()) {
            worker
                .replace(&resp["_meta"]["paseo"]["inventory"])
                .map_err(|e| {
                    ApiError::unavailable(format!("invalid Claude session inventory: {e}"))
                })?;
        }
        if tasks.is_some() {
            capabilities.push("background_tasks".to_string());
        }
        capabilities.extend(provider_caps(&self.providers, &agent.provider));
        let mut st = self.st.lock().await;
        let mut by_id = store::Options::new();
        for (k, v) in std::mem::take(&mut st.options) {
            let id = find_option(&opts, &k)
                .and_then(|o| o["id"].as_str())
                .map_or(k, String::from);
            by_id.insert(id, v);
        }
        st.options = by_id;
        store::save_options(&self.ctx, &agent.id, &st.options).await?;
        store::save_config_options(&self.ctx, &agent.id, &opts).await?;
        st.config_options = opts;
        let sid = session_id.clone();
        let cur_mode = cur_mode.map(|m| shown_mode(auto.as_ref(), wanted_mode.as_deref(), m));
        self.update(&mut st, |a| {
            a.session_id = Some(sid);
            a.capabilities = capabilities;
            if cur_mode.is_some() {
                a.mode = cur_mode;
            }
            if cur_model.is_some() {
                a.model = cur_model;
            }
        })
        .await;
        Ok(Live {
            native_codex,
            conn: conn.clone(),
            session_id,
            load_session,
            images,
            embedded,
            prompt_steering,
            deps_selected: paseo_skills::Selection::load(&self.ctx)
                .await
                .unwrap_or_default()
                .is_some_and(|selection| selection.wants("paseo-deps")),
            instructions_sent: Arc::new(AtomicBool::new(false)),
            shared_sent: Arc::new(AtomicBool::new(false)),
            mcp,
            tasks,
            runs_since: None,
        })
    }

    async fn new_session(&self, conn: &Arc<Conn>, params: Value) -> ApiResult<(String, Value)> {
        let v = conn
            .request("session/new", params)
            .await
            .map_err(provider_error)?;
        let sid = v
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::internal("session/new returned no sessionId"))?;
        Ok((sid.to_string(), v))
    }

    async fn system(&self, msg: &str) {
        let mut st = self.st.lock().await;
        self.push(&mut st, TimelineKind::System, text(msg)).await;
    }

    pub async fn append(&self, kind: TimelineKind, data: Value) -> TimelineItem {
        let mut st = self.st.lock().await;
        self.push(&mut st, kind, data).await
    }

    pub async fn cancel(&self, by: &str) -> ApiResult<()> {
        let mut st = self.st.lock().await;
        if (st.busy || st.provider_turn.is_some()) && !st.queue.is_empty() {
            self.hold_queue(&mut st).await?;
        }
        let key = if st.busy {
            Some(format!("turn:{}", st.turn))
        } else {
            st.provider_turn
                .as_ref()
                .map(|t| format!("task:{}", t.task))
        };
        if let Some(key) = key {
            match st.stop.as_mut().filter(|s| s.key == key) {
                Some(s) if s.forced || s.at.elapsed() < FORCE_STOP_AFTER => return Ok(()),
                Some(s) => {
                    s.forced = true;
                    let live = st.live.clone();
                    drop(st);
                    return self.force_stop(live, &key, by).await;
                }
                None => {
                    st.stop = Some(StopMark {
                        key,
                        at: Instant::now(),
                        forced: false,
                    });
                }
            }
        }
        if !st.busy {
            if let Some(turn) = &st.provider_turn
                && let Some(live) = st.live.clone()
                && Arc::ptr_eq(&live.conn, &turn.conn)
            {
                let a = &st.agent;
                tracing::info!(agent = %a.id, provider = %a.provider, by, "agent turn cancelled");
                drop(st);
                return live
                    .conn
                    .notify("session/cancel", json!({"sessionId": live.session_id}))
                    .await
                    .map_err(internal);
            }
            return Ok(());
        }
        let pending = self.mark_cancelled(&mut st, by).await;
        drop(st);
        self.send_cancel(pending).await
    }

    async fn force_stop(&self, live: Option<Live>, key: &str, by: &str) -> ApiResult<()> {
        let Some(live) = live else { return Ok(()) };
        let a = self.agent();
        tracing::warn!(agent = %a.id, provider = %a.provider, by, "agent turn still running after Stop; forcing it to end");
        let request = live.conn.request(
            paseo_provider::acp::FORCE_CANCEL_METHOD,
            json!({"sessionId": live.session_id}),
        );
        let error = match tokio::time::timeout(FORCE_STOP_TIMEOUT, request).await {
            Ok(Ok(_)) => return Ok(()),
            Ok(Err(_)) if live.conn.is_closed() => return Ok(()),
            Ok(Err(e)) if e.code == -32601 => return Ok(()),
            Ok(Err(e)) => e.message,
            Err(_) => format!("no answer in {}s", FORCE_STOP_TIMEOUT.as_secs()),
        };
        if let Some(s) = self.st.lock().await.stop.as_mut().filter(|s| s.key == key) {
            s.forced = false;
        }
        tracing::warn!(agent = %a.id, provider = %a.provider, "forced stop failed: {error}");
        Err(ApiError::internal(format!(
            "could not force the agent to stop: {error}"
        )))
    }

    async fn mark_cancelled(&self, st: &mut State, by: &str) -> (Option<Live>, u64) {
        let a = &st.agent;
        tracing::info!(agent = %a.id, provider = %a.provider, by, "agent turn cancelled");
        st.cancelled = true;
        st.cancelled_by = Some(by.to_string());
        st.resume = None;
        st.take_over();
        self.cancel_permissions(st, "cancelled", Some(by)).await;
        self.wake.notify_waiters();
        (st.live.clone(), st.turn)
    }

    async fn send_cancel(&self, (live, turn): (Option<Live>, u64)) -> ApiResult<()> {
        let Some(live) = live else { return Ok(()) };
        let _gate = tokio::time::timeout(CANCEL_GATE, self.send_gate.lock()).await;
        if self.st.lock().await.turn != turn {
            return Ok(());
        }
        live.conn
            .notify("session/cancel", json!({"sessionId": live.session_id}))
            .await
            .map_err(internal)
    }

    async fn cancel_permissions(&self, st: &mut State, answer: &str, by: Option<&str>) {
        let senders: Vec<_> = paseo_core::lock(&self.perms).drain().collect();
        for (_, (tx, _)) in senders {
            let _ = tx.send(cancelled_outcome());
        }
        let mut items: Vec<_> = st.perm_items.drain().map(|(_, i)| i).collect();
        items.sort_by_key(|i| i.index);
        let effects = items
            .into_iter()
            .flat_map(|mut i| {
                i.data["answer"] = json!(answer);
                if let Some(by) = by {
                    i.data["answered_by"] = json!(by);
                }
                i.done = true;
                let mut effects = Self::finish_plan(st, &i);
                effects.push(Effect::both(i));
                effects
            })
            .collect();
        self.apply(st, effects).await;
        if st.agent.status == AgentStatus::Blocked {
            self.settle_permissions(st).await;
        } else {
            let _ = self
                .clear_attention(&st.agent.id, &[AttentionKind::PermissionPending])
                .await;
        }
    }

    async fn settle_permissions(&self, st: &mut State) {
        let blocking = st.perm_items.values().any(|i| i.data["async"] != true);
        let busy = st.busy;
        self.update(st, |a| {
            if !blocking && a.status == AgentStatus::Blocked {
                a.status = if busy {
                    AgentStatus::Running
                } else {
                    AgentStatus::Idle
                };
            }
        })
        .await;
        if st.perm_items.is_empty() {
            let _ = self
                .clear_attention(&st.agent.id, &[AttentionKind::PermissionPending])
                .await;
        }
    }

    async fn respond(
        self: &Arc<Self>,
        request_id: &str,
        decision: PermissionAnswer<'_>,
        by: &str,
    ) -> ApiResult<TimelineItem> {
        let mut st = self.st.lock().await;
        let mut item =
            st.perm_items.get(request_id).cloned().ok_or_else(|| {
                ApiError::not_found(format!("no pending permission {request_id}"))
            })?;
        let resolved;
        let (option_id, answers) = match decision {
            PermissionAnswer::Option(id, answers) => (id, answers),
            PermissionAnswer::Decision(p) => {
                resolved = p.resolve(&item.data)?;
                (resolved.0.as_str(), resolved.1.as_ref())
            }
        };
        let valid = item.data["options"]
            .as_array()
            .is_some_and(|o| o.iter().any(|o| o["id"] == option_id));
        if !valid {
            return Err(ApiError::bad_request(format!("unknown option {option_id}")));
        }
        let withdrawn = paseo_core::lock(&self.perms)
            .get(request_id)
            .is_some_and(|(_, w)| w.is_cancelled());
        if withdrawn {
            return Err(ApiError::not_found(format!(
                "no pending permission {request_id}"
            )));
        }
        let reply = if item.data["question"] == true {
            match answers {
                Some(answers) if option_id == elicitation::SUBMIT && !answers.is_empty() => {
                    let content = elicitation::accept_content(&item.data, answers)
                        .map_err(ApiError::bad_request)?;
                    item.data["answers"] = json!(answers);
                    json!({"action": "accept", "content": content})
                }
                None if option_id == elicitation::DISMISS => json!({"action": "decline"}),
                _ if option_id == elicitation::SUBMIT => {
                    return Err(ApiError::bad_request("submit needs answers"));
                }
                _ => return Err(ApiError::bad_request("dismiss takes no answers")),
            }
        } else if answers.is_some() {
            return Err(ApiError::bad_request("answers are only for questions"));
        } else {
            json!({"outcome": "selected", "optionId": option_id})
        };
        let implement = item.data["codex_plan"] == true && option_id == "implement";
        if implement {
            drop(st);
            self.set_option("plan_mode", "false").await?;
            st = self.st.lock().await;
            if !st.perm_items.contains_key(request_id) || st.agent.archived {
                return Err(ApiError::not_found(format!(
                    "no pending permission {request_id}"
                )));
            }
        }
        st.perm_items.remove(request_id);
        let a = &st.agent;
        tracing::info!(agent = %a.id, provider = %a.provider, request = request_id, option = option_id, by, "permission answered");
        let tx = paseo_core::lock(&self.perms).remove(request_id);
        item.data["answer"] = json!(option_id);
        item.data["answered_by"] = json!(by);
        item.done = true;
        let mut effects = vec![Effect::both(item.clone())];
        effects.extend(Self::finish_plan(&mut st, &item));
        if let (Some(answers), Some(call)) = (answers, item.data["tool_call_id"].as_str())
            && item.data["answers"].is_object()
        {
            let list = elicitation::answer_list(&item.data, answers);
            effects.extend(st.tl.record_answers(call, list));
        }
        self.apply(&mut st, effects).await;
        if let Some((tx, _)) = tx {
            let _ = tx.send(reply);
        }
        self.settle_permissions(&mut st).await;
        if implement && let Some(text) = item.data["input"]["plan"].as_str() {
            let prompt = Self::plan_prompt(text, by);
            self.prompt_locked(st, prompt, None).await?;
        }
        Ok(item)
    }

    fn plan_prompt(text: &str, by: &str) -> Prompt {
        Prompt {
            text: paseo_codex::codex::plans::follow_up(text),
            uploaded_images: Vec::new(),
            images: Vec::new(),
            sender: by.to_owned(),
            source: None,
            switch: None,
            origin: None,
        }
    }

    async fn policy_answers_plan(&self, request: &Value, text: &str) -> bool {
        let mut st = self.st.lock().await;
        if st.agent.archived || st.cancelled {
            return false;
        }
        let tool = &request["toolCall"];
        let Some(answer) = tool_policy::answer(st.tool_policy.as_ref(), &self.requested(&st, tool))
        else {
            return false;
        };
        let approved = answer == tool_policy::Answer::Allow;
        if approved {
            drop(st);
            if let Err(error) = self.set_option("plan_mode", "false").await {
                tracing::warn!(%error, "could not apply plan approval");
                return false;
            }
            st = self.st.lock().await;
            if st.agent.archived || st.cancelled {
                return false;
            }
            let mut queue = st.queue.clone();
            queue.push_back(Arc::new(Queued::new(Self::plan_prompt(
                text,
                "tool_policy",
            ))));
            if let Err(error) = self.replace_queue(&mut st, queue, None).await {
                tracing::warn!(%error, "could not queue plan implementation");
                return false;
            }
        }
        let now = Instant::now();
        let mut effects = st.tl.apply(tool, now);
        effects.extend(Self::settle_plan(&mut st, &tool["toolCallId"], approved));
        self.apply(&mut st, effects).await;
        true
    }

    fn finish_plan(st: &mut State, item: &TimelineItem) -> Vec<Effect> {
        if item.data["codex_plan"] != true {
            return vec![];
        }
        Self::settle_plan(
            st,
            &item.data["tool_call_id"],
            item.data["answer"] == "implement",
        )
    }

    fn settle_plan(st: &mut State, id: &Value, approved: bool) -> Vec<Effect> {
        st.tl.apply(&json!({"sessionUpdate":"tool_call_update","toolCallId":id,"status":"completed","rawOutput":{"approved":approved}}),Instant::now())
    }

    async fn ask_permission(&self, params: Value, claude: bool) -> Result<Value, RpcError> {
        let mut automatic = self.policy_reply(&params).await;
        if automatic.is_none() {
            automatic = self
                .auto_approval(&params)
                .await
                .map(|option| json!({"outcome": {"outcome": "selected", "optionId": option}}));
        }
        if let Some(mut reply) = automatic {
            if claude {
                reply["_meta"]["paseo"]["automatic"] = json!(true);
            }
            return Ok(reply);
        }
        let withdrawn = paseo_provider::acp::request_withdrawn();
        let Some((request_id, rx)) = self.open_permission(&params, None, withdrawn.clone()).await
        else {
            return Ok(json!({"outcome": cancelled_outcome()}));
        };
        let outcome =
            answer_or_withdrawn(rx, &withdrawn, self.withdraw_permission(&request_id)).await?;
        Ok(json!({"outcome": outcome.unwrap_or_else(cancelled_outcome)}))
    }

    async fn auto_approval(&self, params: &Value) -> Option<String> {
        let st = self.st.lock().await;
        let auto = self.auto_accept(&st.agent.provider)?;
        let live = st.live.as_ref()?;
        if st.agent.mode.as_deref() != Some(auto.mode.id.as_str())
            || params["sessionId"].as_str() != Some(live.session_id.as_str())
            || (st.busy && st.cancelled)
            || st.agent.archived
            || st.unattended_paused
        {
            return None;
        }
        let allow: Vec<&Value> = params["options"]
            .as_array()?
            .iter()
            .filter(|o| o["kind"].as_str().is_some_and(|k| k.starts_with("allow")))
            .collect();
        let kinds: HashSet<&str> = allow.iter().filter_map(|o| o["kind"].as_str()).collect();
        if kinds.len() != allow.len() {
            return None;
        }
        let once = allow.iter().find(|o| o["kind"] == "allow_once")?;
        let option = once["optionId"].as_str()?.to_string();
        tracing::info!(agent = %st.agent.id, provider = %st.agent.provider, option = %option, mode = %auto.mode.id, "permission approved by the unattended mode");
        Some(option)
    }

    fn requested(&self, st: &State, tool: &Value) -> tool_policy::Requested {
        let id = tool["toolCallId"].as_str().unwrap_or_default();
        let name = [
            &tool["tool_name"],
            &tool["name"],
            &tool["_meta"]["tool_name"],
        ]
        .into_iter()
        .find_map(|v| v.as_str().filter(|n| !n.is_empty()))
        .or_else(|| st.tl.tool_name(id))
        .map(String::from);
        let mcp = name.as_deref().and_then(|name| {
            let cx = paseo_plugin::ToolCallContext {
                mcp_servers: st.tl.mcp_servers(),
            };
            self.providers
                .plugin(&st.agent.provider)
                .and_then(|plugin| plugin.permission_mcp_tool(name, &cx))
                .or_else(|| tool_policy::acp_mcp_tool(name, cx.mcp_servers))
        });
        tool_policy::Requested { name, mcp }
    }

    async fn policy_reply(&self, params: &Value) -> Option<Value> {
        let st = self.st.lock().await;
        if (st.tool_policy.is_none() && !st.voice_mode)
            || st.agent.archived
            || (st.busy && st.cancelled)
            || self.ctx.cancel.is_cancelled()
            || st
                .live
                .as_ref()
                .is_some_and(|l| Some(l.session_id.as_str()) != params["sessionId"].as_str())
        {
            return None;
        }
        let requested = self.requested(&st, &params["toolCall"]);
        let answer = if st.voice_mode
            && (is_voice_speak(&params["toolCall"], &st.tl)
                || requested
                    .mcp
                    .as_ref()
                    .is_some_and(|m| m.server == "paseo" && m.tool == "speak"))
        {
            tool_policy::Answer::Allow
        } else {
            tool_policy::answer(st.tool_policy.as_ref(), &requested)?
        };
        let options = params["options"].as_array();
        let option = |k: &str| {
            options
                .into_iter()
                .flatten()
                .find(|o| o["kind"] == k)
                .and_then(|o| o["optionId"].as_str())
        };
        let reply = match &answer {
            tool_policy::Answer::Allow => {
                let option = option("allow_once")?;
                json!({"outcome": {"outcome": "selected", "optionId": option}})
            }
            tool_policy::Answer::Deny(message) => {
                let outcome = match option("reject_once") {
                    Some(option) => json!({"outcome": "selected", "optionId": option}),
                    None => cancelled_outcome(),
                };
                json!({"outcome": outcome, "_meta": {"paseo": {"denyMessage": message}}})
            }
        };
        tracing::info!(
            agent = %st.agent.id,
            provider = %st.agent.provider,
            name = ?requested.name,
            mcp = ?requested.mcp,
            allowed = matches!(answer, tool_policy::Answer::Allow),
            "answered permission request from tool policy"
        );
        Some(reply)
    }

    async fn policy_declines_question(&self, tool_call_id: &str) -> Option<Value> {
        let st = self.st.lock().await;
        let tool = json!({"toolCallId": tool_call_id});
        let requested = self.requested(&st, &tool);
        let tool_policy::Answer::Deny(message) =
            tool_policy::answer(st.tool_policy.as_ref(), &requested)?
        else {
            return None;
        };
        tracing::info!(agent = %st.agent.id, provider = %st.agent.provider, name = ?requested.name, "declined question from tool policy");
        Some(json!({"action": "decline", "_meta": {"paseo": {"denyMessage": message}}}))
    }

    async fn open_permission(
        &self,
        params: &Value,
        extra: Option<Value>,
        withdrawn: CancellationToken,
    ) -> Option<(String, oneshot::Receiver<Value>)> {
        let host_approval = extra.as_ref().is_some_and(|e| e["host_approval"] == true);
        let request_id = new_id(if host_approval {
            paseo_core::grants::HOST_APPROVAL
        } else {
            "perm"
        });
        let tool = &params["toolCall"];
        let tool_call_id = tool["toolCallId"].as_str().unwrap_or_default().to_string();
        let options: Vec<Value> = params["options"]
            .as_array()
            .map(|o| {
                o.iter()
                    .map(|o| json!({"id": o["optionId"], "name": o["name"], "kind": o["kind"]}))
                    .collect()
            })
            .unwrap_or_default();
        let (tx, rx) = oneshot::channel();
        let (agent_id, workspace_id, title) = {
            let mut st = self.st.lock().await;
            if self.ctx.cancel.is_cancelled() || (st.busy && st.cancelled) || st.agent.archived {
                return None;
            }
            let known = st.tl.tool_data(&tool_call_id);
            let pick = |from: &str, to: &str| {
                tool.get(from)
                    .filter(|v| !v.is_null())
                    .or_else(|| known.and_then(|k| k.get(to)).filter(|v| !v.is_null()))
                    .cloned()
            };
            let title = pick("title", "title")
                .and_then(|t| t.as_str().filter(|t| !t.is_empty()).map(String::from))
                .unwrap_or_else(|| "Permission requested".into());
            let mut data = json!({"request_id": request_id, "title": title, "tool_call_id": tool_call_id, "options": options});
            for (from, to) in [
                ("kind", "kind"),
                ("rawInput", "input"),
                ("content", "content"),
                ("locations", "locations"),
            ] {
                if let Some(v) = pick(from, to) {
                    data[to] = v;
                }
            }
            let mut full = data.clone();
            if let Some(name) = pick("tool_name", "tool_name") {
                full["tool_name"] = name;
            }
            data["detail"] = crate::timeline::tool_detail(&full);
            if let Some(mcp) = st.tl.permission_mcp(tool) {
                data["mcp"] = mcp;
            }
            if let Some(Value::Object(extra)) = extra {
                for (k, v) in extra {
                    data[k] = v;
                }
            }
            if data["codex_plan"] == true {
                let effects = st.tl.apply(tool, Instant::now());
                self.apply(&mut st, effects).await;
            }
            let blocks = st.busy && data["async"] != true;
            paseo_core::lock(&self.perms).insert(request_id.clone(), (tx, withdrawn));
            let effects = st.tl.push(TimelineKind::Permission, data, false);
            if let Some(e) = effects.last() {
                st.perm_items.insert(request_id.clone(), e.item.clone());
            }
            self.apply(&mut st, effects).await;
            self.update(&mut st, |a| {
                if blocks {
                    a.status = AgentStatus::Blocked;
                }
            })
            .await;
            let title = format!("{}: {title}", st.agent.title);
            attention::raise_for_agent(
                &self.ctx,
                AttentionKind::PermissionPending,
                &st.agent.id,
                &st.agent.workspace_id,
                &title,
            )
            .await;
            (st.agent.id.clone(), st.agent.workspace_id.clone(), title)
        };
        agent_api::record(
            &self.ctx,
            &agent_id,
            "agent.permission",
            json!({"agent_id": agent_id, "workspace_id": workspace_id, "title": title, "request_id": request_id}),
        )
        .await;
        Some((request_id, rx))
    }

    async fn ask_host_approval(self: &Arc<Self>, p: &HostApprovalParams) -> ApiResult<bool> {
        let waiting = |i: &TimelineItem| i.data["host_approval"] == true;
        if self.st.lock().await.perm_items.values().any(waiting) {
            return Err(ApiError::conflict(
                "this agent already waits for a person to approve a change to this host",
            ));
        }
        let withdrawn = CancellationToken::new();
        let _dropped = withdrawn.clone().drop_guard();
        let request = json!({
            "toolCall": {"toolCallId": "", "title": p.title},
            "options": [
                {"optionId": "approve", "name": p.approve, "kind": "allow_once"},
                {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
            ],
        });
        let extra = json!({
            "host_approval": true,
            "detail": {"type": "plain_text", "label": p.title, "icon": "wrench", "text": p.text},
        });
        let rt = self.clone();
        let asked = tokio::spawn(async move {
            let (id, rx) = rt
                .open_permission(&request, Some(extra), withdrawn.clone())
                .await?;
            answer_or_withdrawn(rx, &withdrawn, rt.withdraw_permission(&id))
                .await
                .ok()
                .flatten()
        });
        let answer = tokio::time::timeout(HOST_APPROVAL_WAIT, asked)
            .await
            .map_err(|_| {
                ApiError::failed_precondition(
                    "nobody answered the approval within 10 minutes; ask the user before trying again",
                )
            })?
            .map_err(internal)?;
        Ok(answer.is_some_and(|a| a["optionId"] == "approve"))
    }

    async fn ask_question(&self, params: Value) -> Result<Value, RpcError> {
        let cancel = json!({"action": "cancel"});
        let withdrawn = paseo_provider::acp::request_withdrawn();
        let tool_call_id = params["toolCallId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if let Some(reply) = self.policy_declines_question(&tool_call_id).await {
            return Ok(reply);
        }
        let (agent_id, input, tool_title) = {
            let st = self.st.lock().await;
            let known = st.tl.tool_data(&tool_call_id);
            (
                st.agent.id.clone(),
                known.map(|k| k["input"].clone()),
                known.and_then(|k| k["title"].as_str().map(String::from)),
            )
        };
        let Some(questions) = elicitation::parse(&params, input.as_ref()) else {
            tracing::warn!(agent = %agent_id, "cancelled a form elicitation that cannot be shown");
            return Ok(cancel);
        };
        let title = tool_title
            .filter(|t| !t.is_empty())
            .or_else(|| params["message"].as_str().map(String::from))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "Question".into());
        let list = elicitation::detail_questions(&questions);
        let detail = json!({
            "type": "plain_text", "label": title, "icon": "wrench",
            "text": crate::timeline::questions_text(&list), "questions": list,
        });
        let request = json!({
            "toolCall": {"toolCallId": tool_call_id, "title": title},
            "options": [
                {"optionId": elicitation::SUBMIT, "name": "Submit", "kind": "allow_once"},
                {"optionId": elicitation::DISMISS, "name": "Dismiss", "kind": "reject_once"},
            ],
        });
        let mut extra = json!({
            "question": true,
            "message": params["message"],
            "fields": elicitation::fields(&questions),
            "detail": detail,
        });
        if params["_meta"]["codex"]["delivery"] == "async" {
            extra["async"] = json!(true);
        }
        let Some((request_id, rx)) = self
            .open_permission(&request, Some(extra), withdrawn.clone())
            .await
        else {
            return Ok(cancel);
        };
        let reply =
            answer_or_withdrawn(rx, &withdrawn, self.withdraw_permission(&request_id)).await?;
        Ok(reply
            .filter(|r| r.get("action").is_some())
            .unwrap_or(cancel))
    }

    async fn dismiss_async_questions(&self, st: &mut State) {
        let mut ids: Vec<_> = st
            .perm_items
            .iter()
            .filter(|(_, i)| i.data["async"] == true)
            .map(|(id, i)| (i.index, id.clone()))
            .collect();
        if ids.is_empty() {
            return;
        }
        ids.sort();
        let mut effects = Vec::new();
        for (_, id) in ids {
            let Some(mut item) = st.perm_items.remove(&id) else {
                continue;
            };
            if let Some((tx, _)) = paseo_core::lock(&self.perms).remove(&id) {
                let _ = tx.send(json!({"action": "decline"}));
            }
            item.data["answer"] = json!(elicitation::DISMISS);
            effects.extend(Self::finish_plan(st, &item));
            item.done = true;
            effects.push(Effect::both(item));
        }
        self.apply(st, effects).await;
        self.settle_permissions(st).await;
    }

    async fn withdraw_permission(&self, request_id: &str) -> bool {
        let mut st = self.st.lock().await;
        paseo_core::lock(&self.perms).remove(request_id);
        let Some(mut item) = st.perm_items.remove(request_id) else {
            return false;
        };
        item.data["answer"] = json!("cancelled");
        item.done = true;
        self.apply(&mut st, vec![Effect::both(item)]).await;
        self.settle_permissions(&mut st).await;
        true
    }

    fn check_config_edit(&self, mode: Option<&str>) -> ApiResult<()> {
        if mode.is_some_and(|m| m.trim().is_empty()) {
            return Err(ApiError::bad_request("Mode ID cannot be empty"));
        }
        if self.agent().archived {
            return Err(ApiError::conflict("agent is archived"));
        }
        Ok(())
    }

    pub async fn set_mode(&self, mode: &str) -> ApiResult<Agent> {
        self.check_config_edit(Some(mode))?;
        let Some(auto) = self.auto_accept(&self.agent().provider) else {
            return self.set_choice("mode", mode, |a, v| a.mode = Some(v)).await;
        };
        {
            let mut st = self.st.lock().await;
            let unattended = st.agent.mode.as_deref() == Some(auto.mode.id.as_str());
            if unattended != (mode == auto.mode.id) && (st.busy || !st.perm_items.is_empty()) {
                return Err(ApiError::failed_precondition(format!(
                    "Finish or stop the current turn before switching to or from {}.",
                    auto.mode.name
                )));
            }
            st.unattended_paused = true;
        }
        let native = native_mode(Some(&auto), Some(mode.to_string())).unwrap_or_default();
        let shown = mode.to_string();
        let r = self
            .set_choice("mode", &native, move |a, _| a.mode = Some(shown))
            .await;
        self.st.lock().await.unattended_paused = false;
        r
    }

    fn auto_accept(&self, provider: &str) -> Option<paseo_plugin::AutoAcceptMode> {
        self.providers
            .plugin(provider)
            .and_then(|p| p.auto_accept_mode())
    }

    pub async fn set_model(&self, model: &str) -> ApiResult<Agent> {
        self.set_choice("model", model, |a, v| a.model = Some(v))
            .await
    }

    pub async fn set_option(&self, key: &str, value: &str) -> ApiResult<Agent> {
        let is_mode = {
            let st = self.st.lock().await;
            match find_option(&st.config_options, key) {
                Some(o) => is_mode_option(o, st.mode_cfg.as_deref()),
                None => key == "mode" && !st.config_options.is_array(),
            }
        };
        if is_mode {
            return self.set_mode(value).await;
        }
        let (live, cfg) = {
            let mut st = self.st.lock().await;
            let known = st.agent.session_id.is_some() || st.live.is_some();
            if known && !st.agent.capabilities.iter().any(|c| c == "set_option") {
                return Err(ApiError::unsupported(
                    "this agent does not support set_option",
                ));
            }
            let cfg = match find_option(&st.config_options, key) {
                Some(o) => {
                    let choices = option_choices(o);
                    let unknown = st.live.is_none() && choices.is_empty();
                    if !unknown && !choices.iter().any(|c| c.id == value) {
                        return Err(ApiError::bad_request(format!(
                            "{value} is not a choice of option {key}"
                        )));
                    }
                    o["id"].as_str().map(String::from)
                }
                None if st.config_options.is_array() => {
                    return Err(ApiError::bad_request(format!("unknown option {key}")));
                }
                None => None,
            };
            if st.live.is_none()
                && let Some(cfg) = &cfg
            {
                let model =
                    find_option(&st.config_options, cfg).is_some_and(|o| o["category"] == "model");
                self.set_stored_option(&mut st, cfg, value, model).await?;
                self.update(&mut st, |a| {
                    if model {
                        a.model = Some(value.to_string());
                    }
                })
                .await;
            }
            (st.live.clone(), cfg)
        };
        if let (Some(live), Some(cfg)) = (live, &cfg) {
            let r = set_value(&live.conn, &live.session_id, Some(cfg), "option", value)
                .await
                .map_err(internal)?;
            let mut st = self.st.lock().await;
            let mut opts = st.config_options.clone();
            after_set(&mut opts, &r, Some(cfg), value);
            self.config_changed(&mut st, opts).await;
        }
        let mut st = self.st.lock().await;
        match &cfg {
            Some(id) => {
                let opts = st.config_options.clone();
                st.options
                    .retain(|k, _| find_option(&opts, k).is_none_or(|o| o["id"] != id.as_str()));
                st.options.insert(id.clone(), value.to_string());
            }
            None => {
                st.options.insert(key.to_string(), value.to_string());
            }
        }
        store::save_options(&self.ctx, &st.agent.id, &st.options).await?;
        Ok(st.agent.clone())
    }

    pub async fn options(&self) -> Vec<ConfigOption> {
        Self::select_options(&self.st.lock().await.config_options)
    }

    fn select_options(config: &Value) -> Vec<ConfigOption> {
        config
            .as_array()
            .into_iter()
            .flatten()
            .filter(|o| o["type"] == "select")
            .filter_map(|o| {
                let choices = option_choices(o);
                if choices.is_empty() && o["category"] != "thought_level" {
                    return None;
                }
                Some(ConfigOption {
                    id: o["id"].as_str()?.to_string(),
                    name: o["name"].as_str().unwrap_or_default().to_string(),
                    category: o["category"].as_str().map(String::from),
                    current: o["currentValue"].as_str().map(String::from),
                    choices,
                })
            })
            .collect()
    }

    async fn set_stored_option(
        &self,
        st: &mut State,
        cfg: &str,
        value: &str,
        model: bool,
    ) -> ApiResult<()> {
        let mut opts = st.config_options.clone();
        after_set(&mut opts, &Value::Null, Some(cfg), value);
        if model && st.agent.model.as_deref() != Some(value) {
            forget_choices(&mut opts);
        }
        if opts != st.config_options {
            store::save_config_options(&self.ctx, &st.agent.id, &opts).await?;
            st.config_options = opts;
        }
        Ok(())
    }

    async fn await_load_replay(&self, conn: &Conn, provider: &str) -> bool {
        let Some(quiet) = self
            .providers
            .plugin(provider)
            .and_then(|p| p.load_replay_quiet_period())
        else {
            return false;
        };
        let start = Instant::now();
        while !conn.is_closed() {
            let last = self.st.lock().await.last_update.max(start);
            let Some(left) = quiet.checked_sub(last.elapsed()).filter(|d| !d.is_zero()) else {
                break;
            };
            tokio::time::sleep(left).await;
        }
        true
    }

    fn per_model_thinking(&self, provider: &str) -> bool {
        self.providers
            .plugin(provider)
            .is_some_and(|p| p.thinking_per_model())
    }

    async fn commands_changed(&self, st: &State, available: &Value) {
        if st.deleted {
            return;
        }
        let list = crate::commands::parse(available);
        let cwd = st.session_cwd.as_deref().unwrap_or_default();
        if let Err(e) =
            crate::commands::save(&self.ctx, &st.agent.id, &st.agent.provider, cwd, &list).await
        {
            tracing::warn!(agent = %st.agent.id, "saving slash commands: {e}");
        }
    }

    async fn config_changed(&self, st: &mut State, opts: Value) {
        let cur = |cfg: &Option<String>| {
            let cfg = cfg.as_deref()?;
            opts.as_array()?.iter().find(|o| o["id"] == cfg)?["currentValue"]
                .as_str()
                .map(String::from)
        };
        let (mode, model) = (cur(&st.mode_cfg), cur(&st.model_cfg));
        if let Err(e) = store::save_config_options(&self.ctx, &st.agent.id, &opts).await {
            tracing::warn!(agent = %st.agent.id, "saving config options: {e}");
        }
        if let Some(m) = &model
            && self.per_model_thinking(&st.agent.provider)
        {
            let levels = config_select(&opts, "thought_level")
                .map(|(_, list, _)| list)
                .unwrap_or_default();
            let provider = st.agent.provider.clone();
            if let Err(e) = self
                .providers
                .remember_thinking(&self.ctx, &provider, m, levels)
                .await
            {
                tracing::warn!(agent = %st.agent.id, "saving thinking levels: {e}");
            }
        }
        let changed = st.config_options != opts;
        st.config_options = opts;
        let auto = self.auto_accept(&st.agent.provider);
        let mode = mode.map(|m| shown_mode(auto.as_ref(), st.agent.mode.as_deref(), m));
        if changed || mode.is_some() || model.is_some() {
            self.update(st, |a| {
                if mode.is_some() {
                    a.mode = mode;
                }
                if model.is_some() {
                    a.model = model;
                }
            })
            .await;
        }
    }

    async fn set_choice(
        &self,
        what: &str,
        value: &str,
        set: impl FnOnce(&mut Agent, String),
    ) -> ApiResult<Agent> {
        let cap = format!("set_{what}");
        let (live, cfg) = {
            let mut st = self.st.lock().await;
            let known = st.agent.session_id.is_some() || st.live.is_some();
            if known && !st.agent.capabilities.contains(&cap) {
                return Err(ApiError::unsupported(format!(
                    "this agent does not support {cap}"
                )));
            }
            let cfg = if what == "mode" {
                st.mode_cfg.clone()
            } else {
                st.model_cfg.clone()
            };
            let Some(live) = st.live.clone() else {
                let id = cfg
                    .or_else(|| config_select(&st.config_options, what).map(|(id, ..)| id))
                    .unwrap_or_default();
                self.set_stored_option(&mut st, &id, value, what == "model")
                    .await?;
                self.update(&mut st, |a| set(a, value.to_string())).await;
                return Ok(st.agent.clone());
            };
            (live, cfg)
        };
        let reply = set_value(&live.conn, &live.session_id, cfg.as_deref(), what, value)
            .await
            .map_err(internal)?;
        let mut st = self.st.lock().await;
        if reply["configOptions"].is_array() {
            self.config_changed(&mut st, reply["configOptions"].clone())
                .await;
        }
        self.update(&mut st, |a| set(a, value.to_string())).await;
        Ok(st.agent.clone())
    }

    async fn sync_native_session(
        &self,
        agent: &Agent,
        provider: &str,
        session: &str,
        archived: bool,
    ) -> ApiResult<()> {
        let Some(sync) = self
            .providers
            .plugin(provider)
            .and_then(|p| p.session_archive())
        else {
            return Ok(());
        };
        let launch = self.providers.resolve_agent(provider).await?;
        let ws = self.ctx.workspace(&agent.workspace_id).await?;
        let cwd = Self::run_dir(agent, &ws.path);
        sync.set_archived(
            &crate::providers::plugin_launch(&launch),
            Path::new(&cwd),
            session,
            archived,
        )
        .await
        .map_err(|e| {
            ApiError::unavailable(format!(
                "could not change archive state for {provider} session {session}: {e}"
            ))
        })
    }

    async fn sync_native_archive(&self, agent: &Agent, archived: bool) -> ApiResult<()> {
        if let Some(session) = &agent.session_id
            && let Err(e) = self
                .sync_native_session(agent, &agent.provider, session, archived)
                .await
        {
            if !archived {
                return Err(e);
            }
            tracing::warn!(agent = %agent.id, "could not archive native session: {e}");
        }
        match store::previous_sessions(&self.ctx, &agent.id).await {
            Ok(previous) => {
                for (provider, session) in previous {
                    if let Err(e) = self
                        .sync_native_session(agent, &provider, &session, archived)
                        .await
                    {
                        tracing::warn!(agent = %agent.id, %provider, %session, archived, "could not sync previous session: {e}");
                    }
                }
            }
            Err(e) => tracing::warn!(agent = %agent.id, "could not read previous sessions: {e}"),
        }
        Ok(())
    }

    async fn archive(&self) -> ApiResult<Agent> {
        self.archive_locked(self.st.lock().await).await
    }

    async fn work(&self) -> Work {
        let st = self.st.lock().await;
        let queued = st
            .queue
            .iter()
            .flat_map(|q| std::iter::once(&q.p).chain(q.batch.iter().map(|b| &b.p)))
            .map(Prompt::notice_from)
            .collect();
        Work {
            agent: st.agent.clone(),
            busy: st.busy || st.provider_turn.is_some(),
            turn_notices: st.turn_notices.clone(),
            reported_to: st.reported_to.clone(),
            queued,
            permissions: !st.perm_items.is_empty(),
        }
    }

    async fn archive_locked(&self, mut st: tokio::sync::MutexGuard<'_, State>) -> ApiResult<Agent> {
        let was_active = st.agent.background_tasks > 0
            || st.busy
            || st.provider_turn.is_some()
            || !st.queue.is_empty()
            || !st.perm_items.is_empty();
        let dropped = st
            .queue
            .iter()
            .flat_map(|q| std::iter::once(q.as_ref()).chain(&q.batch))
            .filter_map(|q| {
                let source = q.p.source.as_ref()?;
                source
                    .notice
                    .is_none()
                    .then(|| (agent_ref(&source.host, &source.agent_id), q.id.clone()))
            })
            .collect();
        self.clear_queue(&mut st).await?;
        st.epoch += 1;
        st.cancelled = true;
        st.resume = None;
        st.take_over();
        self.cancel_permissions(&mut st, "cancelled", None).await;
        if let Some(live) = st.live.take() {
            self.kill_conn(&live.conn).await;
        }
        st.token = None;
        self.update(&mut st, |a| {
            a.archived_at.get_or_insert_with(now_ms);
            a.archived = true;
            a.status = AgentStatus::Closed;
        })
        .await;
        let agent = st.agent.clone();
        self.sync_native_archive(&agent, true).await?;
        drop(st);
        tracing::info!(agent = %agent.id, provider = %agent.provider, "agent archived");
        self.ctx
            .auth
            .revoke_agent(&agent.id)
            .await
            .map_err(internal)?;
        attention::clear_for_agent(&self.ctx, &agent.id, None).await;
        if let Some(agents) = self.ctx.services.get::<Agents>() {
            let actor = crate::subscriptions::ARCHIVED_BY
                .try_with(Clone::clone)
                .ok()
                .flatten();
            let was_active = was_active
                || paseo_core::agent_api::change_request_waits(&self.ctx, &agent.id)
                    .await
                    .unwrap_or(1)
                    > 0
                || crate::subscriptions::awaiting_children(&self.ctx, &agent.id).await;
            crate::subscriptions::archived(agents, agent.clone(), was_active, actor, dropped).await;
        }
        Ok(agent)
    }

    async fn reload(self: &Arc<Self>, by: &str) -> ApiResult<Agent> {
        {
            let _start = self.start_lock.try_lock().map_err(|_| {
                ApiError::conflict("agent session is still opening; try reloading again")
            })?;
            let _send = tokio::time::timeout(CANCEL_GATE, self.send_gate.lock())
                .await
                .map_err(|_| {
                    ApiError::conflict("agent is sending a prompt; try reloading again")
                })?;
            let mut st = self.st.lock().await;
            if st.agent.archived {
                return Err(ApiError::conflict("agent is archived"));
            }
            if (st.busy && !st.in_turn) || self.draining() {
                return Err(ApiError::conflict(
                    "agent is changing state; try reloading again",
                ));
            }

            if st
                .live
                .as_ref()
                .is_some_and(|live| !live.load_session && !live.conn.is_closed())
            {
                return Err(ApiError::unsupported(format!(
                    "provider {} cannot reload its running session",
                    st.agent.provider
                )));
            }

            if st.in_turn {
                st.turn += 1;
                st.in_turn = false;
                st.deferring = false;
                st.deferred_reply_done = false;
                let effects = st.tl.end_turn();
                self.apply(&mut st, effects).await;
                self.push(
                    &mut st,
                    TimelineKind::TurnEnd,
                    json!({"reason": "cancelled", "cancelled_by": by}),
                )
                .await;
                self.update(&mut st, |a| a.last_turn_at = Some(now_ms()))
                    .await;
                agent_api::record(
                    &self.ctx,
                    &st.agent.id,
                    "agent.turn_finished",
                    json!({"agent_id": st.agent.id, "workspace_id": st.agent.workspace_id, "reason": "cancelled", "rev": st.rev}),
                )
                .await;
                self.wake.notify_waiters();
            }
            self.end_provider_turn(&mut st, "cancelled").await;
            self.cancel_permissions(&mut st, "cancelled", Some(by))
                .await;
            st.busy = true;
            st.cancelled = false;
            if let Some(live) = st.live.take() {
                self.kill_conn(&live.conn).await;
            }
            self.update(&mut st, |a| a.status = AgentStatus::Starting)
                .await;
        }

        let result = self.ensure_live(SessionStart::Reload).await;
        let mut st = self.st.lock().await;
        if st.agent.archived || st.deleted {
            st.busy = false;
            return Err(ApiError::conflict("agent was archived while reloading"));
        }
        if let Err(error) = result {
            st.drop_updates = false;
            st.busy = false;
            self.update(&mut st, |a| a.status = AgentStatus::Error)
                .await;
            return Err(error);
        }
        st.last_active = Instant::now();
        self.run_next_or_idle(&mut st).await;
        if !st.busy {
            self.update(&mut st, |a| a.status = AgentStatus::Idle).await;
        }
        Ok(st.agent.clone())
    }

    pub async fn unarchive(&self) -> ApiResult<Agent> {
        let mut st = self.st.lock().await;
        if st.agent.archived {
            self.sync_native_archive(&st.agent, false).await?;
            self.update(&mut st, |a| {
                a.archived = false;
                a.archived_at = None;
                a.status = AgentStatus::Idle;
            })
            .await;
        }
        Ok(st.agent.clone())
    }

    pub async fn wait(&self, timeout: Option<Duration>) -> Agent {
        let mut rx = self.watch.subscribe();
        let done = |a: &Agent| !matches!(a.status, AgentStatus::Running | AgentStatus::Starting);
        match timeout {
            Some(t) => {
                let _ = tokio::time::timeout(t, rx.wait_for(done)).await;
            }
            None => {
                let _ = rx.wait_for(done).await;
            }
        }
        rx.borrow().clone()
    }

    pub async fn items(&self, page: Page) -> ApiResult<store::TimelinePage> {
        let (id, open) = {
            let st = self.st.lock().await;
            let open = st.tl.open_item().map(|o| TimelineItem {
                rev: Some(st.rev),
                ..bounded(o.clone())
            });
            (st.agent.id.clone(), open)
        };
        let mut result = store::read_page(&self.ctx, &id, page).await?;
        let rows = &mut result.items;
        if let Some(row) = open {
            let open = &row;
            match rows.iter_mut().find(|r| r.id == open.id) {
                Some(r) if r.rev > open.rev => {}
                Some(r) => *r = row,
                None => match page {
                    Page::After(after, limit) => {
                        let fits = after.is_none_or(|a| open.index > a)
                            && limit.is_none_or(|l| (rows.len() as u64) < l);
                        if fits {
                            rows.push(row);
                        }
                    }
                    Page::Before {
                        before,
                        limit,
                        probe,
                    } => {
                        if before.is_none_or(|b| open.index < b) {
                            rows.push(row);
                            if rows.len() as u64 > limit {
                                result.has_more = probe;
                                rows.remove(0);
                            }
                        }
                    }
                    Page::SinceRev(_) => rows.push(row),
                },
            }
        }
        Ok(result)
    }

    pub async fn pending_permissions(&self) -> Vec<PendingPermission> {
        let st = self.st.lock().await;
        Self::permission_rows(&st, false)
    }

    fn permission_rows(st: &State, review: bool) -> Vec<PendingPermission> {
        let mut items: Vec<&TimelineItem> = st.perm_items.values().collect();
        items.sort_by_key(|i| i.index);
        items
            .into_iter()
            .map(|i| PendingPermission {
                mcp: i.data.get("mcp").and_then(|v| {
                    Some(PermissionMcp {
                        server: v["server"].as_str()?.to_owned(),
                        tool: v["tool"].as_str()?.to_owned(),
                    })
                }),
                agent_id: i.agent_id.clone(),
                request_id: i.data["request_id"].as_str().unwrap_or_default().into(),
                title: i.data["title"].as_str().unwrap_or_default().into(),
                tool_call_id: i.data["tool_call_id"]
                    .as_str()
                    .filter(|t| !t.is_empty())
                    .map(String::from),
                options: i.data["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|o| {
                        let field = |k: &str| o[k].as_str().unwrap_or_default().to_string();
                        PermissionOption {
                            id: field("id"),
                            name: field("name"),
                            kind: field("kind"),
                        }
                    })
                    .collect(),
                item_id: i.id.clone(),
                review: review.then(|| i.clone()),
                created_at: i.created_at,
                questions: (i.data["question"] == true)
                    .then(|| i.data["detail"]["questions"].as_array().cloned())
                    .flatten(),
            })
            .collect()
    }

    async fn close_orphaned_permissions(&self) {
        let mut st = self.st.lock().await;
        if !st.perm_items.is_empty() {
            return;
        }
        if let Ok(closed) = store::open_items_closed(&self.ctx, &st.agent.id).await {
            let effects = closed
                .into_iter()
                .filter(|i| i.kind == TimelineKind::Permission)
                .map(Effect::both)
                .collect();
            self.apply(&mut st, effects).await;
        }
        let _ = self
            .clear_attention(&st.agent.id, &[AttentionKind::PermissionPending])
            .await;
    }

    async fn recover(&self, notify: bool) {
        let mut st = self.st.lock().await;
        if let Ok(closed) = store::open_items_closed(&self.ctx, &st.agent.id).await {
            let effects = closed.into_iter().map(Effect::both).collect();
            self.apply(&mut st, effects).await;
        }
        if st.queue.front().is_some_and(|q| q.admitted) {
            self.update(&mut st, |a| a.status = AgentStatus::Idle).await;
            return;
        }
        self.push(
            &mut st,
            TimelineKind::System,
            text("The daemon restarted during a turn; the turn was interrupted."),
        )
        .await;
        self.push(
            &mut st,
            TimelineKind::TurnEnd,
            json!({"reason": "interrupted"}),
        )
        .await;
        self.update(&mut st, |a| a.status = AgentStatus::Idle).await;
        let _ = self
            .clear_attention(&st.agent.id, &[AttentionKind::PermissionPending])
            .await;
        if notify {
            self.notify_recovery_error(
                &st.agent,
                "The daemon restarted during a turn; the turn was interrupted.",
            )
            .await;
        }
    }

    async fn notify_recovery_error(&self, agent: &Agent, message: &str) {
        attention::raise_for_agent(
            &self.ctx,
            AttentionKind::AgentError,
            &agent.id,
            &agent.workspace_id,
            &agent.title,
        )
        .await;
        agent_api::record(
            &self.ctx,
            &agent.id,
            "agent.error",
            json!({"agent_id": agent.id, "workspace_id": agent.workspace_id, "message": message}),
        )
        .await;
    }

    pub async fn rename(&self, title: &str) -> ApiResult<Agent> {
        let title = title.trim();
        if title.is_empty() {
            return Err(ApiError::bad_request("empty title"));
        }
        let mut st = self.st.lock().await;
        if st.deleted {
            return Err(ApiError::not_found(format!("no agent {}", st.agent.id)));
        }
        st.auto_title = false;
        let title = title.to_string();
        self.update(&mut st, |a| a.title = title).await;
        Ok(st.agent.clone())
    }

    pub async fn set_hidden(&self, hidden: bool) -> ApiResult<Agent> {
        let mut st = self.st.lock().await;
        if st.deleted {
            return Err(ApiError::not_found(format!("no agent {}", st.agent.id)));
        }
        if st.agent.hidden != hidden {
            self.update(&mut st, |a| a.hidden = hidden).await;
        }
        Ok(st.agent.clone())
    }

    pub async fn set_open_tab(&self, client: &str, open: bool) -> ApiResult<Agent> {
        let client = client.trim();
        if client.is_empty() {
            return Err(ApiError::bad_request("empty client"));
        }
        let mut st = self.st.lock().await;
        if st.deleted {
            return Err(ApiError::not_found(format!("no agent {}", st.agent.id)));
        }
        let has = st.agent.open_tabs.iter().any(|c| c == client);
        if has != open {
            let client = client.to_string();
            self.update(&mut st, |a| {
                if open {
                    a.open_tabs.push(client);
                } else {
                    a.open_tabs.retain(|c| *c != client);
                }
            })
            .await;
        }
        Ok(st.agent.clone())
    }

    async fn detach_locked(&self, st: &mut State) -> ApiResult<Agent> {
        if st.deleted {
            return Err(ApiError::not_found(format!("no agent {}", st.agent.id)));
        }
        if st.agent.parent.is_none() {
            return Ok(st.agent.clone());
        }
        let mut detached = st.agent.clone();
        detached.parent = None;
        detached.open_tabs.clear();
        detached.updated_at = now_ms();
        let row = AgentDirectoryRow::live(st, detached.clone());
        let auto_title = st.auto_title;
        self.ctx
            .changes
            .write(move |tx| {
                crate::subscriptions::detach(tx, &row.agent.id)?;
                store::save_agent(tx, &row.agent, auto_title)?;
                tx.upsert(AGENTS_TOPIC, &row)?;
                Ok(())
            })
            .await
            .map_err(internal)?;
        st.agent = detached.clone();
        self.watch.send_replace(detached.clone());
        Ok(detached)
    }

    async fn codex_busy(&self) -> bool {
        let conn = match self.st.try_lock() {
            Ok(st) => st
                .live
                .as_ref()
                .filter(|l| l.native_codex)
                .map(|l| l.conn.clone()),
            Err(_) => return true,
        };
        match conn {
            Some(conn) => {
                conn.request(paseo_codex::codex::CAN_STOP, json!({}))
                    .await
                    .ok()
                    != Some(Value::Bool(true))
            }
            None => false,
        }
    }

    async fn stop_process(&self) {
        let conn = self.proc_slot().take();
        if let Some(conn) = conn {
            conn.kill().await;
            if let Some(pid) = conn.pid() {
                procs::forget(&self.ctx, pid).await;
            }
        }
        match tokio::time::timeout(SHUTDOWN_LOCK, self.st.lock()).await {
            Ok(mut st) => st.live = None,
            Err(_) => tracing::warn!(
                "agent {}: state still busy at shutdown; adapter killed anyway",
                self.agent().id
            ),
        }
    }
}

fn is_history_update(kind: &str) -> bool {
    matches!(
        kind,
        "user_message_chunk"
            | "agent_message_chunk"
            | "agent_thought_chunk"
            | "tool_call"
            | "tool_call_update"
            | "plan"
            | "compaction_update"
    )
}

fn is_state_update(kind: &str) -> bool {
    matches!(
        kind,
        "available_commands_update"
            | "config_option_update"
            | "current_mode_update"
            | "usage_update"
            | "paseo_codex_usage"
            | "paseo_session_metrics"
    )
}

fn native_mode(
    auto: Option<&paseo_plugin::AutoAcceptMode>,
    mode: Option<String>,
) -> Option<String> {
    match (auto, mode) {
        (Some(a), Some(m)) if m == a.mode.id => Some(a.native_mode.clone()),
        (_, m) => m,
    }
}

fn shown_mode(
    auto: Option<&paseo_plugin::AutoAcceptMode>,
    current: Option<&str>,
    native: String,
) -> String {
    match auto {
        Some(a) if current == Some(a.mode.id.as_str()) && native == a.native_mode => {
            a.mode.id.clone()
        }
        _ => native,
    }
}

fn unreachable_item(agent_id: &str) -> TimelineItem {
    TimelineItem {
        id: String::new(),
        agent_id: agent_id.into(),
        index: 0,
        kind: TimelineKind::System,
        data: Value::Null,
        done: true,
        created_at: 0,
        rev: None,
    }
}

#[async_trait]
impl Handler for AgentRt {
    async fn notification(&self, conn: &Arc<Conn>, method: &str, params: Value) {
        if method.starts_with('_') {
            if params["sessionId"].is_string() {
                let st = self.st.lock().await;
                if !st.drop_updates
                    && !st.skip_replay
                    && let Some(live) = &st.live
                    && Arc::ptr_eq(&live.conn, conn)
                    && params["sessionId"] == live.session_id
                    && let Some(tasks) = &live.tasks
                {
                    tasks.watch.session_notification(
                        method,
                        &params,
                        st.in_turn || st.provider_turn.is_some(),
                    );
                }
            }
            let _ = self.adapter_notes.send((method.to_string(), params));
            return;
        }
        if method != "session/update" {
            return;
        }
        let update = &params["update"];
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        let mut st = self.st.lock().await;
        if !self
            .proc_slot()
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, conn))
        {
            return;
        }
        if kind == "paseo_claude_runtime_safety" {
            if conn.claude_native
                && let Some(live) = &st.live
                && params["sessionId"] == live.session_id
                && let Some(tasks) = &live.tasks
            {
                tasks.watch.session_update(update);
            }
            return;
        }
        if kind == "paseo_resume_metadata" {
            if let Some(session_id) = st.agent.session_id.clone()
                && params["sessionId"] == session_id.as_str()
                && update["metadata"].is_object()
            {
                let meta = store::ResumeMetadata {
                    provider: st.agent.provider.clone(),
                    session_id,
                    metadata: update["metadata"].clone(),
                };
                if let Err(e) = store::save_resume_metadata(&self.ctx, &st.agent.id, &meta).await {
                    tracing::warn!(agent = %st.agent.id, error = %e, "could not save resume metadata");
                }
            }
            return;
        }
        if kind == "session_info_update"
            && params["sessionId"].as_str() == st.agent.session_id.as_deref()
            && let Some(title) = update.get("title")
            && let Some(import) = &mut st.importing
        {
            import.title = title
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
        if is_history_update(kind) {
            st.last_update = Instant::now();
        }
        if kind == "available_commands_update" {
            self.commands_changed(&st, &update["availableCommands"])
                .await;
            return;
        }
        if st.drop_updates || (st.skip_replay && !is_state_update(kind)) {
            return;
        }
        st.last_active = Instant::now();
        let _wake = WakeOnDrop(&self.wake);
        if kind == paseo_provider::acp::STEER_CONSUMED {
            if let Some(id) = update["steerId"].as_str() {
                self.record_steer(&mut st, id).await;
            }
            return;
        }
        if let Some(live) = &st.live
            && params["sessionId"] == live.session_id
            && let Some(tasks) = &live.tasks
        {
            tasks.watch.session_update(update);
        }
        if kind == paseo_provider::acp::ASYNC_TASK_SPAWNED
            || kind == paseo_provider::acp::ASYNC_TASK_STATE
        {
            self.provider_turn_update(&mut st, conn, update).await;
            return;
        }
        if kind == "paseo_session_metrics" {
            if st.agent.session_id.is_some()
                && st.agent.session_id.as_deref() == params["sessionId"].as_str()
                && let Ok(metrics) = serde_json::from_value::<
                    Vec<paseo_protocol::types::SessionMetric>,
                >(update["metrics"].clone())
                && metrics != st.agent.session_metrics
            {
                self.update(&mut st, |a| a.session_metrics = metrics).await;
            }
            return;
        }
        if matches!(kind, "usage_update" | "paseo_codex_usage") {
            if st.agent.session_id.as_deref() != params["sessionId"].as_str()
                || st.agent.session_id.is_none()
            {
                return;
            }
            let next = if kind == "paseo_codex_usage" {
                serde_json::from_value::<paseo_protocol::types::AgentUsage>(update["usage"].clone())
                    .ok()
            } else if let (Some(used), Some(size)) = (
                update["used"].as_u64(),
                update["size"].as_u64().filter(|s| *s > 0),
            ) {
                let mut usage = st.agent.last_usage.clone().unwrap_or_default();
                usage.context_window_used_tokens = Some(used);
                usage.context_window_max_tokens = Some(size);
                if update["cost"]["currency"] == "USD" {
                    usage.total_cost_usd = update["cost"]["amount"].as_f64();
                }
                Some(usage)
            } else {
                None
            };
            if next.is_some() && next != st.agent.last_usage {
                self.update(&mut st, |a| a.last_usage = next).await;
            }
            if kind == "paseo_codex_usage" {
                return;
            }

            if st.deferring && !st.tl.keeps_turn_open() {
                st.deferred_reply_done = true;
            }
            return;
        }
        if update["sessionUpdate"] == "current_mode_update" {
            if let Some(m) = update["currentModeId"].as_str().map(String::from) {
                let auto = self.auto_accept(&st.agent.provider);
                let m = shown_mode(auto.as_ref(), st.agent.mode.as_deref(), m);
                self.update(&mut st, |a| a.mode = Some(m)).await;
            }
            return;
        }
        if update["sessionUpdate"] == "config_option_update" {
            let opts = update["configOptions"].clone();
            self.config_changed(&mut st, opts).await;
            return;
        }
        st.tl.set_watched(self.live_tx.receiver_count() > 0);
        let effects = st.tl.apply(update, Instant::now());
        if update["status"] == "completed"
            && let (Some(session), Some(id)) =
                (params["sessionId"].as_str(), update["toolCallId"].as_str())
        {
            st.tl.observe_completed_tool(session, id);
        }
        self.apply(&mut st, effects).await;
        self.schedule_flush(&mut st);
        if !st.in_turn && st.provider_turn.is_none() && st.tl.open_item().is_some() {
            self.finish_stray(&mut st);
        }
    }

    async fn request(
        &self,
        conn: &Arc<Conn>,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        match method {
            "session/request_permission" => self.ask_permission(params, conn.claude_native).await,
            "elicitation/create" => self.ask_question(params).await,
            other => Err(RpcError::method_not_found(other)),
        }
    }

    async fn answered(&self, conn: &Arc<Conn>, id: u64, res: Result<Value, RpcError>) {
        self.prompt_answered(conn, id, res).await;
    }

    async fn closed(&self, conn: &Arc<Conn>) {
        {
            let mut slot = self.proc_slot();
            if slot.as_ref().is_some_and(|c| Arc::ptr_eq(c, conn)) {
                *slot = None;
            }
        }
        if let Some(pid) = conn.pid() {
            procs::forget(&self.ctx, pid).await;
        }
        if self.ctx.cancel.is_cancelled() {
            if let Some(jj) = self.jj() {
                jj.leave(&self.agent().id);
            }
            return;
        }
        let mut st = self.st.lock().await;
        let ours = st.live.as_ref().map(|l| Arc::ptr_eq(&l.conn, conn));
        if ours != Some(false)
            && let Some(jj) = self.jj()
        {
            jj.leave(&st.agent.id);
        }
        if ours == Some(true) {
            st.live = None;
            self.cancel_permissions(&mut st, "cancelled", None).await;
        }
        if st
            .provider_turn
            .as_ref()
            .is_some_and(|t| Arc::ptr_eq(&t.conn, conn))
        {
            self.end_provider_turn(&mut st, "interrupted").await;
        }
    }
}

const DRAIN_OPEN: u8 = 0;
const DRAIN_UPGRADE: u8 = 1;
const DRAIN_HOLDER: u8 = 2;

const ACCOUNT_CHANGED_BY: &str = "account revoked";

pub struct Agents {
    pub(crate) ctx: Ctx,
    pub(crate) providers: Arc<Providers>,
    map: Mutex<HashMap<String, Arc<AgentRt>>>,
    load_lock: tokio::sync::Mutex<()>,
    idle_sweep: tokio::sync::Mutex<()>,
    draining: Arc<AtomicU8>,
    operations: Mutex<HashMap<control::Operation, Weak<tokio::sync::Mutex<()>>>>,
    shut_down: tokio::sync::OnceCell<()>,
    probes: Mutex<HashMap<String, catalog::HostProbe>>,
    catalog_scan: tokio::sync::Mutex<()>,
    workspace_probes: Mutex<HashMap<(String, PathBuf), catalog::WorkspaceProbe>>,
    listings: Arc<catalog::Listings>,
    probe_stop: CancellationToken,
    probe_tasks: TaskTracker,
    pub(crate) installations: control::CliInspections,
}

pub(crate) struct Work {
    pub agent: Agent,
    pub busy: bool,
    pub turn_notices: Option<BTreeSet<String>>,
    pub reported_to: BTreeSet<String>,
    pub queued: Vec<Option<String>>,
    pub permissions: bool,
}

pub struct NewAgent {
    pub labels: BTreeMap<String, String>,
    pub workspace_id: String,
    pub provider: String,
    pub title: Option<String>,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub parent: Option<String>,
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub options: store::Options,
    pub create_op: Option<String>,
    pub subscriber: Option<String>,
    pub system_prompt: Option<String>,
    pub tool_policy: Option<ToolPolicy>,
    pub background: bool,
    pub account: Option<String>,
    pub hidden: bool,
}

impl Agents {
    pub(crate) fn new(ctx: Ctx) -> anyhow::Result<Self> {
        store::init_schema(&ctx)?;
        let providers = Arc::new(Providers::load(&ctx)?);
        Ok(Self {
            ctx,
            providers,
            map: Mutex::new(HashMap::new()),
            load_lock: Default::default(),
            idle_sweep: Default::default(),
            draining: Default::default(),
            operations: Default::default(),
            shut_down: Default::default(),
            probes: Default::default(),
            catalog_scan: Default::default(),
            workspace_probes: Default::default(),
            listings: Default::default(),
            probe_stop: CancellationToken::new(),
            probe_tasks: TaskTracker::new(),
            installations: control::CliInspections::default(),
        })
    }

    pub(crate) async fn start(self: &Arc<Self>) -> anyhow::Result<()> {
        let reaped = procs::reap(&self.ctx).await?;
        if reaped > 0 {
            tracing::info!("stopped {reaped} adapter(s) left by a previous daemon");
        }
        self.recover().await?;
        crate::external_sessions::spawn(self.ctx.clone(), self.clone());
        crate::subscriptions::start(self.clone());
        self.start_wait_projection();

        let probing = self.clone();
        tokio::spawn(async move { probing.probe_catalogs(Duration::ZERO).await });
        let timeout = self.idle_stop();
        let agents = self.clone();
        tokio::spawn(async move {
            let every = (timeout / 2).clamp(Duration::from_millis(100), IDLE_SWEEP);
            let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = agents.ctx.cancel.cancelled() => break,
                    _ = tick.tick() => agents.stop_idle().await,
                }
            }
        });
        Ok(())
    }

    pub fn begin_drain(&self) {
        self.draining.store(DRAIN_UPGRADE, Ordering::SeqCst);
    }

    pub fn end_drain(&self) {
        self.draining.store(DRAIN_OPEN, Ordering::SeqCst);
    }

    pub async fn reload_provider_plugins(&self) -> ApiResult<()> {
        let Some(source) = self
            .ctx
            .services
            .get::<dyn paseo_plugin::ProviderPluginSource>()
        else {
            return Ok(());
        };
        let plugins = source.enabled().await.map_err(ApiError::bad_request)?;
        self.providers.set_plugins(&plugins).map_err(internal)
    }

    pub(crate) async fn draft_controls(
        &self,
        mut draft: crate::api::DraftControlsParams,
    ) -> ApiResult<Vec<ConfigOption>> {
        let id = draft.provider.clone();
        let launch = self.providers.resolve_checked(&id).await?;
        let auto = self
            .providers
            .plugin(&id)
            .and_then(|p| p.auto_accept_mode());
        draft.mode = native_mode(auto.as_ref(), draft.mode);
        let ctx = self.ctx.clone();
        let providers = self.providers.clone();
        let stop = self.probe_stop.clone();
        let response = tokio::spawn(async move {
            probe_session(&ctx, &providers, &id, &launch, stop, Some(draft), None).await
        })
        .await
        .map_err(internal)?
        .map_err(ApiError::unavailable)?;
        let mut controls = AgentRt::select_options(&response["configOptions"]);
        controls.retain(|o| {
            !matches!(
                o.category.as_deref(),
                Some("mode" | "model" | "thought_level")
            )
        });
        Ok(controls)
    }

    fn cached(&self, id: &str) -> Option<Arc<AgentRt>> {
        paseo_core::lock(&self.map).get(id).cloned()
    }

    pub(crate) async fn patch_accounts(
        self: &Arc<Self>,
        patch: crate::instances::AccountsPatch,
    ) -> ApiResult<()> {
        let (gone, removals) = self.providers.patch_accounts(&self.ctx, patch).await?;
        if gone.is_empty() {
            return Ok(());
        }
        let agents = self.clone();
        self.providers.removals.spawn(async move {
            let stopping = agents
                .all()
                .into_iter()
                .filter(|rt| gone.contains(&rt.agent().provider));
            futures::future::join_all(stopping.map(|rt| async move { rt.stop_process().await }))
                .await;
            crate::instances::run_removals(removals).await;
        });
        Ok(())
    }

    fn all(&self) -> Vec<Arc<AgentRt>> {
        paseo_core::lock(&self.map).values().cloned().collect()
    }

    pub async fn queue_prompt(
        &self,
        agent_id: &str,
        text: String,
        sender: &str,
        op: Option<&str>,
    ) -> ApiResult<String> {
        let prompt = Prompt {
            text,
            uploaded_images: Vec::new(),
            images: vec![],
            sender: sender.to_string(),
            source: None,
            switch: None,
            origin: paseo_core::origin::current(),
        };
        let res = self.prompt(agent_id, prompt, op).await?;
        Ok(res.prompt)
    }

    pub async fn set_voice_mode(
        &self,
        agent_id: &str,
        enabled: bool,
        instructions: Option<String>,
    ) -> ApiResult<()> {
        let rt = self.runtime(agent_id).await?;
        let mut st = rt.st.lock().await;
        st.voice_mode = enabled;
        st.voice_instructions = instructions.filter(|t| !t.trim().is_empty());
        Ok(())
    }

    async fn runtime(&self, id: &str) -> ApiResult<Arc<AgentRt>> {
        if let Some(rt) = self.cached(id) {
            return Ok(rt);
        }
        let _g = self.load_lock.lock().await;
        if let Some(rt) = self.cached(id) {
            return Ok(rt);
        }
        let store::Loaded {
            agent,
            auto_title,
            options,
            config_options,
            prompt_queue,
            system_prompt,
            tool_policy,
        } = store::load_agent(&self.ctx, id)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("no agent {id}")))?;
        let (next, last_rev) = store::positions(&self.ctx, id).await?;
        let rt = AgentRt::new(
            self.ctx.clone(),
            self.providers.clone(),
            self.draining.clone(),
            agent,
            auto_title,
            next,
            last_rev,
        );
        {
            let mut st = rt.st.lock().await;
            st.options = options;
            st.config_options = config_options;
            st.system_prompt = system_prompt;
            st.tool_policy = tool_policy;
            let queue: VecDeque<Queued> = serde_json::from_str(&prompt_queue).map_err(internal)?;
            st.queue = queue.into_iter().map(Arc::new).collect();
            rt.queue_tx.send_replace(queue_list(&st.queue));
        }
        paseo_core::lock(&self.map).insert(id.to_string(), rt.clone());
        drop(_g);
        rt.sync_provider_caps().await;
        Ok(rt)
    }

    async fn sync_provider_caps(&self) -> ApiResult<()> {
        for a in store::list_agents(&self.ctx, None, Some(false)).await? {
            if a.session_id.is_none() || self.cached(&a.id).is_some() {
                continue;
            }
            let want = provider_caps(&self.providers, &a.provider);
            let stale = PROVIDER_CAPS
                .iter()
                .any(|c| a.capabilities.iter().any(|h| h == c) != want.iter().any(|w| w == c));
            if stale {
                self.runtime(&a.id).await?;
            }
        }
        Ok(())
    }

    async fn insert(&self, n: NewAgent) -> ApiResult<Arc<AgentRt>> {
        self.providers.require_enabled(&n.provider)?;
        if self.ctx.workspace(&n.workspace_id).await?.archived {
            return Err(ApiError::conflict("workspace is archived"));
        }
        let now = now_ms();
        let auto_title = n.title.is_none();
        let agent = Agent {
            id: new_id("agt"),
            workspace_id: n.workspace_id,
            provider: n.provider,
            title: n.title.unwrap_or_else(|| "New agent".into()),
            status: AgentStatus::Idle,
            model: n.model,
            mode: n.mode,
            parent: n.parent,
            labels: n.labels,
            open_tabs: vec![],
            capabilities: vec!["rewind".into()],
            session_id: n.session_id,
            cwd: n.cwd,
            archived: false,
            archived_at: None,
            created_at: now,
            updated_at: now,
            last_turn_at: None,
            last_user_message_at: None,
            last_usage: None,
            session_metrics: Vec::new(),
            background_tasks: 0,
            background: n.background,
            hidden: n.hidden,
        };
        let token = issue_token_for(&self.ctx, &agent, n.account.as_deref()).await?;
        let rt = AgentRt::new(
            self.ctx.clone(),
            self.providers.clone(),
            self.draining.clone(),
            agent.clone(),
            auto_title,
            0,
            0,
        );
        {
            let mut st = rt.st.lock().await;
            st.token = Some(token);
            st.options = n.options;
            st.system_prompt = n.system_prompt.clone();
            st.tool_policy = n.tool_policy.clone();
        }
        paseo_core::lock(&self.map).insert(agent.id.clone(), rt.clone());
        if let Err(e) = insert_agent(
            &self.ctx,
            &agent,
            auto_title,
            n.create_op,
            n.system_prompt,
            n.tool_policy,
            n.account,
            n.subscriber,
        )
        .await
        {
            paseo_core::lock(&self.map).remove(&agent.id);
            let _ = self.ctx.auth.revoke_agent(&agent.id).await;
            return Err(internal(e));
        }
        let options = rt.st.lock().await.options.clone();
        if !options.is_empty() {
            store::save_options(&self.ctx, &agent.id, &options).await?;
        }
        tracing::info!(agent = %agent.id, provider = %agent.provider, "agent created");
        agent_api::record(
            &self.ctx,
            &agent.id,
            "agent.started",
            json!({"agent_id": agent.id, "workspace_id": agent.workspace_id, "provider": agent.provider}),
        )
        .await;
        Ok(rt)
    }

    pub async fn import(&self, n: NewAgent) -> ApiResult<Agent> {
        let rt = self.insert(n).await?;
        {
            let mut st = rt.st.lock().await;
            st.busy = true;
            rt.update(&mut st, |a| a.status = AgentStatus::Starting)
                .await;
        }
        let mut res = rt.ensure_live(SessionStart::Import).await.map(drop);
        if res.is_ok() {
            res = match self.ctx.workspace(&rt.agent().workspace_id).await {
                Ok(ws) if ws.archived => Err(ApiError::conflict("workspace is no longer active")),
                found => found.map(drop),
            };
            if res.is_err() {
                rt.stop_process().await;
            }
        }
        let mut st = rt.st.lock().await;
        match res {
            Ok(_) => {
                let effects = st.tl.end_turn();
                rt.apply(&mut st, effects).await;
                let title = match st.importing.take().and_then(|m| m.title) {
                    Some(title) => Some(title),
                    None => store::items(&self.ctx, &st.agent.id, Page::After(None, None))
                        .await?
                        .into_iter()
                        .find(|r| r.kind == TimelineKind::UserMessage)
                        .and_then(|r| r.data["text"].as_str().map(|t| first_line(t, 60))),
                };
                st.auto_title = title.is_none();
                rt.update(&mut st, |a| {
                    a.status = AgentStatus::Idle;
                    a.title = title.unwrap_or_else(|| "Imported session".into());
                })
                .await;
                let agent = st.agent.clone();
                match rt.pop_queue(&mut st).await {
                    Some(next) => rt.start_turn(&mut st, next).await,
                    None => st.busy = false,
                }
                Ok(agent)
            }
            Err(e) => {
                st.busy = false;
                let id = st.agent.id.clone();
                drop(st);
                let _load = self.load_lock.lock().await;
                paseo_core::lock(&self.map).remove(&id);
                let _ = self.ctx.auth.revoke_agent(&id).await;
                let gone = id.clone();
                self.ctx
                    .changes
                    .write(move |tx| {
                        store::delete_agent(tx, &gone)?;
                        tx.remove(AGENTS_TOPIC, &gone)?;
                        Ok(())
                    })
                    .await
                    .map_err(internal)?;
                Err(e)
            }
        }
    }

    pub async fn account_changed(&self, account_id: &str) -> ApiResult<u64> {
        let grants = self
            .ctx
            .auth
            .account_permissions(account_id)
            .await
            .map_err(internal)?;
        if grants.is_some_and(|g| g.contains(paseo_core::Permission::WorkspaceWrite)) {
            return Ok(0);
        }
        let started = store::agents_of_account(&self.ctx, account_id).await?;
        let mut cancelled = 0;
        for rt in self.all() {
            let running = {
                let st = rt.st.lock().await;
                ((st.busy || st.provider_turn.is_some())
                    && (started.contains(&st.agent.id)
                        || st.turn_account.as_deref() == Some(account_id)))
                .then(|| st.agent.id.clone())
            };
            if let Some(agent) = running {
                tracing::info!(%agent, account = %account_id, "account may no longer run agents; cancelling its turn");
                match rt.cancel(ACCOUNT_CHANGED_BY).await {
                    Ok(()) => cancelled += 1,
                    Err(e) => tracing::warn!(%agent, "cancel for a changed account: {}", e.message),
                }
            }
        }
        Ok(cancelled)
    }

    pub fn busy(&self) -> usize {
        let rts: Vec<Arc<AgentRt>> = paseo_core::lock(&self.map).values().cloned().collect();
        rts.iter()
            .filter(|rt| {
                rt.st
                    .try_lock()
                    .map_or(true, |st| st.busy && st.recovery_wait.is_none())
            })
            .count()
    }

    pub async fn recover(&self) -> ApiResult<usize> {
        self.sync_provider_caps().await?;
        let cfg: AgentsConfig = self.ctx.config.section("agents").unwrap_or_default();
        let candidates = store::recovery_candidates(&self.ctx).await?;
        let mut interrupted_count = 0;
        let mut resumable = 0;
        let slots = recovery::Slots::new();
        for (a, interrupted) in candidates {
            let rt = self.runtime(&a.id).await?;
            let will_reprompt = interrupted && cfg.resume_on_startup && a.session_id.is_some();
            let has_queued_work = rt.has_saved_queue().await;
            if interrupted {
                rt.recover(!will_reprompt && !has_queued_work).await;
                interrupted_count += 1;
            }
            if rt.switch_waits().await {
                if will_reprompt {
                    Self::resume_switch_after_restart(&rt).await;
                }
                crate::fleet::watch(&self.ctx, &a.id);
            }
            resumable += usize::from(will_reprompt);
            let reprompt = will_reprompt.then(|| Prompt {
                text: cfg
                    .resume_prompt
                    .clone()
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| RESUME_PROMPT.into()),
                uploaded_images: Vec::new(),
                images: vec![],
                sender: "daemon".into(),
                source: None,
                switch: None,
                origin: None,
            });
            let reprompt = match rt.switch_waits().await {
                true => None,
                false => reprompt,
            };
            if has_queued_work || reprompt.is_some() {
                rt.start_recovery(reprompt, &slots).await;
            }
        }
        let mut orphaned: std::collections::BTreeSet<String> =
            store::open_permission_agents(&self.ctx)
                .await?
                .into_iter()
                .collect();
        orphaned.extend(
            attention::list(&self.ctx)
                .await?
                .into_iter()
                .filter(|a| a.kind == AttentionKind::PermissionPending)
                .map(|a| a.target),
        );
        for id in orphaned {
            if let Ok(rt) = self.runtime(&id).await {
                rt.close_orphaned_permissions().await;
            }
        }
        if interrupted_count > 0 {
            tracing::info!(
                interrupted = interrupted_count,
                resumable,
                "recovered agents after restart"
            );
        }
        Ok(interrupted_count)
    }

    async fn resume_switch_after_restart(rt: &Arc<AgentRt>) {
        let mut st = rt.st.lock().await;
        AgentRt::resume_after_switch(&mut st);
        let queue = st.queue.clone();
        if let Err(e) = rt.replace_queue(&mut st, queue, None).await {
            tracing::warn!(agent = %st.agent.id, "could not save the switch to resume: {e}");
        }
    }

    pub(crate) async fn delete(&self, id: &str) -> ApiResult<()> {
        let rt = self.runtime(id).await?;
        let _load = self.load_lock.lock().await;
        let id = {
            let mut st = rt.st.lock().await;
            if st.deleted {
                return Ok(());
            }
            if !st.agent.archived {
                return Err(ApiError::conflict("archive the agent before deleting it"));
            }
            st.deleted = true;
            if let Some(live) = st.live.take() {
                rt.kill_conn(&live.conn).await;
            }
            let a = &st.agent;
            tracing::info!(agent = %a.id, provider = %a.provider, "agent deleted");
            a.id.clone()
        };
        paseo_core::lock(&self.map).remove(&id);
        let _ = self.ctx.auth.revoke_agent(&id).await;
        attention::clear_for_agent(&self.ctx, &id, None).await;
        crate::subscriptions::forget(&self.ctx, &id).await;
        self.ctx
            .changes
            .write(move |tx| {
                store::delete_agent(tx, &id)?;
                tx.execute(
                    "DELETE FROM changes WHERE topic=?1 AND key=?2",
                    [TIMELINE_TOPIC, id.as_str()],
                )?;
                tx.remove(AGENTS_TOPIC, &id)?;
                Ok(())
            })
            .await
            .map_err(internal)
    }

    async fn launch_idle_release_hook(&self, settings: &crate::idle_cleanup::IdleCleanup) {
        let hook = &settings.hook;
        let runtimes = self.all();
        let lock_idle_runtimes = async {
            let mut states = Vec::with_capacity(runtimes.len());
            for rt in &runtimes {
                let state = rt.st.lock().await;
                if state.busy
                    || state.inflight.is_some()
                    || matches!(
                        state.agent.status,
                        AgentStatus::Starting | AgentStatus::Running | AgentStatus::Blocked
                    )
                    || (!settings.force && !state.queue.is_empty())
                    || !state.perm_items.is_empty()
                    || rt.adapter_running()
                {
                    return None;
                }
                states.push(state);
            }
            Some(states)
        };
        let Ok(Some(states)) = tokio::time::timeout(SHUTDOWN_LOCK, lock_idle_runtimes).await else {
            return;
        };
        if crate::idle_cleanup::load(&self.ctx).await.as_ref().ok() != Some(settings) {
            return;
        }
        let registered = paseo_core::lock(&self.map);
        if self.ctx.cancel.is_cancelled()
            || registered.len() != runtimes.len()
            || runtimes.iter().any(|rt| {
                registered
                    .get(&rt.agent().id)
                    .is_none_or(|current| !Arc::ptr_eq(rt, current))
            })
        {
            return;
        }
        #[cfg(unix)]
        let mut command = {
            let mut command = tokio::process::Command::new("sh");
            command.arg("-c").arg(hook);
            command
        };
        #[cfg(not(unix))]
        let mut command = {
            let mut command = tokio::process::Command::new("cmd");
            command.arg("/C").arg(hook);
            command
        };
        let child = command
            .current_dir(&self.ctx.config.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        drop(states);
        drop(registered);
        match child {
            Ok(mut child) => {
                tokio::spawn(async move {
                    match child.wait().await {
                        Ok(status) if status.success() => {}
                        Ok(status) => tracing::warn!(%status, "Idle release hook failed"),
                        Err(error) => {
                            tracing::warn!(%error, "Could not wait for idle release hook")
                        }
                    }
                });
            }
            Err(error) => tracing::warn!(%error, "Could not start idle release hook"),
        }
    }

    pub fn idle_stop(&self) -> Duration {
        let cfg: AgentsConfig = self.ctx.config.section("agents").unwrap_or_default();
        Duration::from_secs(cfg.idle_stop_secs.unwrap_or(3600))
    }

    pub async fn pending_permissions(&self) -> Vec<PendingPermission> {
        let mut all = vec![];
        for rt in self.all() {
            all.extend(rt.pending_permissions().await);
        }
        all.sort_by_key(|p| p.created_at);
        all
    }

    pub async fn shutdown(&self) {
        self.shut_down
            .get_or_init(|| async {
                self.probe_stop.cancel();
                drop(paseo_core::lock(&self.probes));
                drop(paseo_core::lock(&self.workspace_probes));
                self.probe_tasks.close();
                let listings: Vec<_> = paseo_core::lock(&self.listings.pending)
                    .values()
                    .cloned()
                    .collect();
                futures::future::join_all(listings).await;
                let all = self.all();
                let agents = futures::future::join_all(all.iter().map(|rt| rt.stop_process()));
                futures::future::join(agents, self.probe_tasks.wait()).await;
            })
            .await;
    }

    pub async fn archive_workspace(&self, workspace_id: &str) -> ApiResult<usize> {
        let live =
            store::list_agents(&self.ctx, Some(workspace_id.to_string()), Some(false)).await?;
        let mut n = 0;
        for agent in live {
            let rt = self.runtime(&agent.id).await?;
            if rt.agent().archived {
                continue;
            }
            rt.archive().await?;
            n += 1;
        }
        Ok(n)
    }

    pub(crate) async fn rewind(&self, id: &str, rev: u64, files: bool) -> ApiResult<RewindResult> {
        let rt = self.runtime(id).await?;
        let done = rt.rewind(rev, files).await?;
        let me = rt.agent();
        let mut retired_agents = vec![];
        if let Some(since) = done.first_created_at {
            let parent = agent_ref(&self.ctx.host_id, &me.id);
            for child in store::children(&self.ctx, &parent).await? {
                if child.created_at < since || child.workspace_id != me.workspace_id {
                    continue;
                }
                let c = self.runtime(&child.id).await?;
                self.archive_runtime(&c).await?;
                retired_agents.push(child.id);
            }
        }
        store::note_children(&self.ctx, done.retirement, &retired_agents).await?;
        Ok(RewindResult {
            agent: rt.agent(),
            retired_items: done.retired,
            retired_agents,
            files_before_op: done.files_before_op,
        })
    }

    pub(crate) async fn undo_rewind(&self, id: &str) -> ApiResult<RewindUndone> {
        let rt = self.runtime(id).await?;
        let children = rt.undo_rewind().await?;
        for id in &children {
            self.runtime(id).await?.unarchive().await?;
        }
        Ok(RewindUndone {
            agent: rt.agent(),
            restored_agents: children,
        })
    }

    pub(crate) async fn work(&self, id: &str) -> ApiResult<Work> {
        Ok(self.runtime(id).await?.work().await)
    }

    pub(crate) async fn archive(&self, id: &str) -> ApiResult<Agent> {
        let agent = self.archive_runtime(&self.runtime(id).await?).await?;
        self.ctx.events.emit(
            "agent.archived",
            json!({"agent_id": agent.id, "workspace_id": agent.workspace_id}),
        );
        Ok(agent)
    }

    pub(crate) async fn archive_self(&self, id: &str) -> ApiResult<Agent> {
        let rt = self.runtime(id).await?;
        let mut changes = rt.watch.subscribe();
        let active = |st: &State| st.busy || st.provider_turn.is_some();
        let (agent, turn, in_turn) = {
            let st = rt.st.lock().await;
            (st.agent.clone(), st.turn, active(&st))
        };
        let ctx = self.ctx.clone();
        tokio::spawn(async move {
            let wait = async {
                while active(&*rt.st.lock().await) {
                    if changes.changed().await.is_err() {
                        break;
                    }
                }
                tokio::time::sleep(SELF_ARCHIVE_DELAY).await;
            };
            tokio::select! {
                _ = wait => {}
                _ = ctx.cancel.cancelled() => return,
            }
            let id = {
                let st = rt.st.lock().await;
                let ended = !in_turn || (st.agent.status == AgentStatus::Idle && !st.cancelled);
                if st.agent.archived || st.deleted {
                    return;
                }
                if st.turn != turn || active(&st) || !ended {
                    tracing::info!(agent = %st.agent.id, "self-archive dropped: the turn did not end cleanly, or another began");
                    return;
                }
                st.agent.id.clone()
            };
            let Some(agents) = ctx.services.get::<Agents>() else {
                return;
            };
            let me = agent_ref(&ctx.host_id, &id);
            if let Err(e) = crate::subscriptions::ARCHIVED_BY
                .scope(Some(me), agents.archive(&id))
                .await
            {
                tracing::warn!(agent = %id, "self-archive failed: {e}");
            }
        });
        Ok(agent)
    }

    async fn archive_runtime(&self, rt: &Arc<AgentRt>) -> ApiResult<Agent> {
        let agent = rt.archive().await?;
        let mut stack = vec![agent.clone()];
        while let Some(parent) = stack.pop() {
            let me = agent_ref(&self.ctx.host_id, &parent.id);
            for child in store::children(&self.ctx, &me).await? {
                let c = match self.runtime(&child.id).await {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::warn!("archiving child {}: {e}", child.id);
                        continue;
                    }
                };
                let mut st = c.st.lock().await;
                if st.deleted
                    || st.agent.archived
                    || st.agent.parent.as_deref() != Some(me.as_str())
                {
                    continue;
                }
                if st.agent.workspace_id != parent.workspace_id || !st.agent.open_tabs.is_empty() {
                    c.detach_locked(&mut st).await?;
                } else {
                    stack.push(c.archive_locked(st).await?);
                }
            }
        }
        Ok(agent)
    }
}

const PROVIDER_CAPS: &[&str] = &["btw"];

fn provider_caps(providers: &Providers, provider: &str) -> Vec<String> {
    let mut caps = vec![];
    if providers.side(provider).is_some() {
        caps.push("btw".to_string());
    }
    caps
}

pub fn merge_live(
    events: BoxStream<'static, SubEvent>,
    live: broadcast::Receiver<TimelineItem>,
    seq: u64,
) -> BoxStream<'static, SubEvent> {
    struct S {
        events: BoxStream<'static, SubEvent>,
        live: Option<broadcast::Receiver<TimelineItem>>,
        seq: u64,
        sent: Sent,
    }
    enum Next {
        Live(Result<TimelineItem, RecvError>),
        Logged(Option<SubEvent>),
    }
    async fn recv(
        rx: &mut Option<broadcast::Receiver<TimelineItem>>,
    ) -> Result<TimelineItem, RecvError> {
        match rx {
            Some(rx) => rx.recv().await,
            None => std::future::pending().await,
        }
    }
    let s = S {
        events,
        live: Some(live),
        seq,
        sent: Sent::default(),
    };
    futures::stream::unfold(s, |mut s| async move {
        loop {
            let next = {
                let S { events, live, .. } = &mut s;
                tokio::select! {
                    biased;
                    r = recv(live) => Next::Live(r),
                    e = events.next() => Next::Logged(e),
                }
            };
            match next {
                Next::Live(Ok(row)) => {
                    let Ok(item) = serde_json::to_value(&row) else {
                        continue;
                    };
                    let Some(delta) = s.sent.shape(item, false) else {
                        continue;
                    };
                    let seq = s.seq;
                    return Some((SubEvent::Delta { seq, delta }, s));
                }
                Next::Live(Err(RecvError::Lagged(_))) => {}
                Next::Live(Err(RecvError::Closed)) => s.live = None,
                Next::Logged(None) => return None,
                Next::Logged(Some(SubEvent::Delta { seq, delta })) => {
                    s.seq = seq;
                    let delta = match delta {
                        Value::Object(mut m) if m.get("op") == Some(&json!("upsert")) => {
                            let item = m.remove("item").unwrap_or(Value::Null);
                            match s.sent.shape(item, true) {
                                Some(d) => d,
                                None => continue,
                            }
                        }
                        other => {
                            if let Some(id) = other["id"].as_str() {
                                s.sent.open.remove(id);
                            }
                            other
                        }
                    };
                    return Some((SubEvent::Delta { seq, delta }, s));
                }
                Next::Logged(Some(ev)) => return Some((ev, s)),
            }
        }
    })
    .boxed()
}

#[derive(Default)]
struct Sent {
    open: HashMap<String, OpenText>,
}

struct OpenText {
    rest: Value,
    text: String,
    units: usize,
}

impl Sent {
    fn shape(&mut self, mut item: Value, logged: bool) -> Option<Value> {
        let Some(id) = item["id"].as_str().map(str::to_string) else {
            return Some(json!({"op": "upsert", "item": item}));
        };
        if item["done"] == true {
            self.open.remove(&id);
            return Some(json!({"op": "upsert", "item": item}));
        }
        let rev = item.as_object_mut().and_then(|m| m.remove("rev"));
        let text = match item.get_mut("data").and_then(Value::as_object_mut) {
            Some(d) => match d.remove("text") {
                Some(Value::String(t)) => Some(t),
                Some(other) => {
                    d.insert("text".into(), other);
                    None
                }
                None => None,
            },
            None => None,
        };
        let full = |item: &Value, text: Option<&str>| {
            let mut item = item.clone();
            if let (Some(t), Some(d)) = (text, item["data"].as_object_mut()) {
                d.insert("text".into(), json!(t));
            }
            if let (Some(r), Some(m)) = (&rev, item.as_object_mut()) {
                m.insert("rev".into(), r.clone());
            }
            json!({"op": "upsert", "item": item})
        };
        let Some(text) = text else {
            self.open.remove(&id);
            return Some(full(&item, None));
        };
        if let Some(o) = self.open.get_mut(&id)
            && o.rest == item
        {
            if let Some(suffix) = text.strip_prefix(o.text.as_str()) {
                if suffix.is_empty() && !logged {
                    return None;
                }
                let offset = o.units;
                o.units += suffix.encode_utf16().count();
                let mut d = json!({"op": "append", "id": id, "offset": offset, "text": suffix});
                if let Some(r) = rev {
                    d["rev"] = r;
                }
                o.text = text;
                return Some(d);
            }
            if o.text.starts_with(text.as_str()) {
                return None;
            }
        }
        let d = full(&item, Some(&text));
        let units = text.encode_utf16().count();
        self.open.insert(
            id,
            OpenText {
                rest: item,
                text,
                units,
            },
        );
        Some(d)
    }
}

struct ProbeHandler;

#[async_trait]
impl Handler for ProbeHandler {
    async fn notification(&self, _conn: &Arc<Conn>, _method: &str, _params: Value) {}
    async fn request(
        &self,
        _conn: &Arc<Conn>,
        method: &str,
        _params: Value,
    ) -> Result<Value, RpcError> {
        Err(RpcError::method_not_found(method))
    }
    async fn closed(&self, _conn: &Arc<Conn>) {}
}

async fn probe(
    ctx: Ctx,
    providers: Arc<Providers>,
    id: String,
    launch: Launch,
    stop: CancellationToken,
    replaced: Arc<AtomicBool>,
) -> Result<(), String> {
    let started = Instant::now();
    let resp = probe_session(&ctx, &providers, &id, &launch, stop, None, None).await?;
    let per_model = providers
        .plugin(&id)
        .is_some_and(|p| p.thinking_per_model());
    let r = reported(&resp, per_model);
    tracing::info!(
        "probed provider {id}: {} models, {} modes in {:?}",
        r.models.len(),
        r.modes.len(),
        started.elapsed()
    );
    if replaced.load(Ordering::SeqCst) {
        return Ok(());
    }
    let cat = Catalog {
        models: r.models,
        modes: r.modes,
    };
    providers
        .remember(&ctx, &id, cat)
        .await
        .map_err(|error| error.to_string())
}

async fn probe_workspace(
    ctx: Ctx,
    providers: Arc<Providers>,
    id: String,
    launch: Launch,
    stop: CancellationToken,
    cwd: PathBuf,
) -> Result<Catalog, String> {
    let resp = probe_session(&ctx, &providers, &id, &launch, stop, None, Some(&cwd)).await?;
    let per_model = providers
        .plugin(&id)
        .is_some_and(|p| p.thinking_per_model());
    let r = reported(&resp, per_model);
    Ok(Catalog {
        models: r.models,
        modes: r.modes,
    })
}

async fn probe_session(
    ctx: &Ctx,
    providers: &Providers,
    id: &str,
    launch: &Launch,
    stop: CancellationToken,
    draft: Option<crate::api::DraftControlsParams>,
    cwd: Option<&Path>,
) -> Result<Value, String> {
    let temp;
    let dir: &Path = match cwd {
        Some(cwd) => cwd,
        None => {
            temp = tempfile::Builder::new()
                .prefix("paseo-probe-")
                .tempdir()
                .map_err(|error| error.to_string())?;
            temp.path()
        }
    };
    let conn =
        Conn::spawn(launch, dir, Arc::new(ProbeHandler)).map_err(|error| error.to_string())?;
    if let Some(pid) = conn.pid() {
        procs::record(ctx, pid, &format!("probe:{id}")).await;
    }
    let handshake = tokio::time::timeout(PROBE_TIMEOUT, async {
        conn.request("initialize", initialize_params()).await?;
        let mut resp = conn
            .request(
                "session/new",
                json!({"cwd": dir.to_string_lossy(), "mcpServers": []}),
            )
            .await?;
        if let Some(draft) = draft {
            let session = resp["sessionId"]
                .as_str()
                .ok_or_else(|| RpcError::internal("Missing probe session id"))?
                .to_owned();
            let want = Selection {
                mode: draft.mode,
                model: draft.model,
                thought_level: draft.thought_level,
            };
            apply_selection(&conn, &session, &mut resp, want).await?;
        }
        Ok::<_, RpcError>(resp)
    });
    let res = tokio::select! {
        r = handshake => Some(r),
        _ = stop.cancelled() => None,
        _ = ctx.cancel.cancelled() => None,
    };
    conn.kill().await;
    if let Some(pid) = conn.pid() {
        procs::stop_group(pid, PROBE_GRACE).await;
        procs::forget(ctx, pid).await;
    }
    if cwd.is_none()
        && let Some((transcripts, state)) = providers.transcripts_in(id, &launch.env)
    {
        transcripts.discard_unused(&state, dir);
    }
    let resp = match res {
        None => return Err("catalog probe cancelled".into()),
        Some(Ok(Ok(response))) => response,
        Some(Ok(Err(error))) => return Err(error.to_string()),
        Some(Err(_)) => return Err(format!("no session within {PROBE_TIMEOUT:?}")),
    };
    Ok(resp)
}

/// Client-only projection. Keep tool arguments off the agent-facing list and get methods.
#[derive(Serialize, JsonSchema)]
pub(crate) struct AgentDirectoryRow {
    #[serde(flatten)]
    agent: Agent,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    controls: Vec<ConfigOption>,
    #[serde(skip_serializing_if = "Option::is_none")]
    awaited_agents: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pending_permissions: Vec<PendingPermission>,
}

impl AgentDirectoryRow {
    fn new(agent: Agent, config: &Value, pending_permissions: Vec<PendingPermission>) -> Self {
        let mut controls = AgentRt::select_options(config);
        controls.retain(|o| !matches!(o.category.as_deref(), Some("mode" | "model")));
        Self {
            agent,
            controls,
            awaited_agents: None,
            pending_permissions,
        }
    }
    fn live(st: &State, agent: Agent) -> Self {
        let mut row = Self::new(
            agent,
            &st.config_options,
            AgentRt::permission_rows(st, true),
        );
        row.awaited_agents = st.wait_count();
        row
    }
}

async fn save_agent(ctx: &Ctx, st: &State) -> anyhow::Result<()> {
    let a = AgentDirectoryRow::live(st, st.agent.clone());
    let auto_title = st.auto_title;
    ctx.changes
        .write(move |tx| {
            store::save_agent(tx, &a.agent, auto_title)?;
            tx.upsert(AGENTS_TOPIC, &a)?;
            Ok(())
        })
        .await
}

async fn insert_agent(
    ctx: &Ctx,
    a: &Agent,
    auto_title: bool,
    create_op: Option<String>,
    system_prompt: Option<String>,
    tool_policy: Option<ToolPolicy>,
    account: Option<String>,
    subscriber: Option<String>,
) -> anyhow::Result<()> {
    let tool_policy = tool_policy.map(|p| serde_json::to_string(&p)).transpose()?;
    let a = a.clone();
    ctx.changes
        .write(move |tx| {
            store::save_agent(tx, &a, auto_title)?;
            if let Some(me) = subscriber {
                crate::subscriptions::insert(tx, &me, &a.id, a.parent.is_some())?;
            }
            if let Some(account) = &account {
                tx.execute(
                    "UPDATE agents SET account_id=?2 WHERE id=?1",
                    rusqlite::params![a.id, account],
                )?;
            }
            if let Some(prompt) = &system_prompt {
                tx.execute(
                    "UPDATE agents SET system_prompt=?2 WHERE id=?1",
                    rusqlite::params![a.id, prompt],
                )?;
            }
            if let Some(policy) = &tool_policy {
                tx.execute(
                    "UPDATE agents SET tool_policy=?2 WHERE id=?1",
                    rusqlite::params![a.id, policy],
                )?;
            }
            if let Some(op) = &create_op {
                store::set_create_op(tx, &a.id, op)?;
            }
            tx.upsert(AGENTS_TOPIC, &a)?;
            Ok(())
        })
        .await
}

async fn issue_token(ctx: &Ctx, a: &Agent) -> ApiResult<String> {
    let account = store::agent_account(ctx, &a.id).await?;
    issue_token_for(ctx, a, account.as_deref()).await
}

async fn issue_token_for(ctx: &Ctx, a: &Agent, account: Option<&str>) -> ApiResult<String> {
    ctx.auth.revoke_agent(&a.id).await.map_err(internal)?;
    let (_, token) = ctx
        .auth
        .issue_agent_for(&format!("agent:{}", a.id), &a.id, &a.workspace_id, account)
        .await
        .map_err(internal)?;
    Ok(token)
}

fn mcp_url(listen: &str) -> String {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    let addr = match listen.parse::<SocketAddr>() {
        Ok(mut a) => {
            if a.ip().is_unspecified() {
                a.set_ip(match a.ip() {
                    IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
                    IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
                });
            }
            a
        }
        Err(_) => {
            let port = listen
                .rsplit_once(':')
                .and_then(|(_, p)| p.parse().ok())
                .unwrap_or(0);
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
        }
    };
    format!("http://{addr}/mcp")
}

fn pairs(m: &std::collections::BTreeMap<String, String>) -> Vec<Value> {
    m.iter()
        .map(|(k, v)| json!({"name": k, "value": v}))
        .collect()
}

pub fn mcp_servers(
    ctx: &Ctx,
    pc: &ProjectConfig,
    token: &str,
    http: bool,
    inject_paseo: bool,
) -> Vec<Value> {
    let mut out = vec![];
    if http && inject_paseo {
        out.push(json!({
            "type": "http",
            "name": "paseo",
            "url": mcp_url(ctx.config.server.listen.primary()),
            "headers": [{"name": "Authorization", "value": format!("Bearer {token}")}],
        }));
    }
    for (name, s) in &pc.mcp {
        if let Some(url) = &s.url {
            if http {
                out.push(
                    json!({"type": "http", "name": name, "url": url, "headers": pairs(&s.headers)}),
                );
            }
        } else if let Some(cmd) = &s.command {
            out.push(json!({"name": name, "command": cmd, "args": s.args, "env": pairs(&s.env)}));
        }
    }
    out
}

fn choices(v: &Value, list: &str, id_key: &str, current: &str) -> (Vec<Choice>, Option<String>) {
    let items = v[list]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| {
                    let id = m[id_key].as_str()?.to_string();
                    let name = m["name"]
                        .as_str()
                        .map(String::from)
                        .unwrap_or_else(|| id.clone());
                    let description = m["description"]
                        .as_str()
                        .filter(|d| !d.is_empty())
                        .map(String::from);
                    Some(Choice {
                        id,
                        name,
                        description,
                        ..Default::default()
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let cur = v[current].as_str().map(String::from);
    (mark_default(items, cur.as_deref()), cur)
}

fn mark_default(mut list: Vec<Choice>, current: Option<&str>) -> Vec<Choice> {
    for c in &mut list {
        c.is_default = current == Some(c.id.as_str());
    }
    list
}

fn model_meta(resp: &Value) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    for m in resp["models"]["availableModels"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(id) = m["modelId"].as_str() {
            out.insert(id.to_string(), m["_meta"].clone());
        }
    }
    let opts = resp["configOptions"].as_array().into_iter().flatten();
    for o in opts.filter(|o| o["category"] == "model") {
        for c in o["options"].as_array().into_iter().flatten() {
            let inner = c["options"].as_array();
            for c in inner.map_or_else(|| vec![c], |g| g.iter().collect()) {
                if let Some(id) = c["value"].as_str() {
                    out.entry(id.to_string())
                        .or_insert_with(|| c["_meta"].clone());
                }
            }
        }
    }
    out
}

fn model_thinking(meta: &Value, is_default: bool, session: &[Choice]) -> Vec<Choice> {
    let session_default = session.iter().find(|c| c.is_default).map(|c| c.id.clone());
    if meta["supportsReasoningEffort"] == false {
        return vec![];
    }
    let explicit = meta["reasoningEfforts"].as_array();
    let levels: Vec<Value>;
    let efforts = match explicit {
        Some(efforts) => efforts,
        None => match meta["thinking_levels"].as_array() {
            Some(list)
                if list
                    .iter()
                    .all(|l| l.as_str().is_some_and(|l| !l.is_empty())) =>
            {
                levels = list
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|l| json!({"id": l, "label": capitalize(l)}))
                    .collect();
                &levels
            }
            _ => return session.to_vec(),
        },
    };
    if efforts.is_empty() {
        return vec![];
    }
    let ids: Vec<Option<&str>> = efforts
        .iter()
        .map(|e| e["value"].as_str().or_else(|| e["id"].as_str()))
        .collect();
    let unique: std::collections::HashSet<_> = ids.iter().flatten().collect();
    if ids.iter().any(Option::is_none) || unique.len() != ids.len() {
        return session.to_vec();
    }
    let ids: Vec<&str> = ids.into_iter().flatten().collect();
    let marked = efforts
        .iter()
        .zip(&ids)
        .find(|(e, _)| e["default"] == true)
        .map(|(_, id)| id.to_string());
    let default = [
        session_default.clone().filter(|_| is_default),
        meta["reasoningEffort"].as_str().map(String::from),
        marked,
        session_default.filter(|_| explicit.is_none()),
    ]
    .into_iter()
    .flatten()
    .find(|d| ids.contains(&d.as_str()));
    efforts
        .iter()
        .zip(ids)
        .map(|(e, id)| Choice {
            id: id.to_string(),
            name: e["label"].as_str().unwrap_or(id).to_string(),
            description: e["description"].as_str().map(String::from),
            is_default: default.as_deref() == Some(id),
            ..Default::default()
        })
        .collect()
}

fn capitalize(value: &str) -> String {
    let mut chars = value.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn initialize_params() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "clientCapabilities": {
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
            "elicitation": {"form": {}},
            "_meta": paseo_provider::acp::air_client_meta(),
        },
        "clientInfo": {"name": "paseo", "version": paseo_protocol::BUILD_VERSION},
    })
}

struct Reported {
    modes: Vec<Choice>,
    cur_mode: Option<String>,
    mode_cfg: Option<String>,
    models: Vec<Choice>,
    cur_model: Option<String>,
    model_cfg: Option<String>,
}

fn reported(resp: &Value, per_model: bool) -> Reported {
    let (mut modes, mut cur_mode) =
        choices(&resp["modes"], "availableModes", "id", "currentModeId");
    let (mut models, mut cur_model) = choices(
        &resp["models"],
        "availableModels",
        "modelId",
        "currentModelId",
    );
    let (mut mode_cfg, mut model_cfg) = (None, None);
    if modes.is_empty()
        && let Some((id, list, cur)) = config_select(&resp["configOptions"], "mode")
    {
        (modes, cur_mode, mode_cfg) = (list, cur, Some(id));
    }
    if models.is_empty()
        && let Some((id, list, cur)) = config_select(&resp["configOptions"], "model")
    {
        (models, cur_model, model_cfg) = (list, cur, Some(id));
    }
    let session_thinking = config_select(&resp["configOptions"], "thought_level")
        .map(|(_, list, _)| list)
        .unwrap_or_default();
    if let Some(current) = cur_model.as_deref()
        && let Some((base, _)) = current.strip_suffix(']').and_then(|id| id.rsplit_once('['))
        && !models.iter().any(|model| model.id == current)
        && let Some((_, choices, _)) = config_select(&resp["configOptions"], "model")
        && let Some(choice) = choices.into_iter().find(|choice| choice.id == base)
    {
        let mut variant = choice.clone();
        variant.id = current.to_string();
        variant.is_default = true;
        models.push(variant);
        for effort in &session_thinking {
            let id = format!("{base}[{}]", effort.id);
            if !models.iter().any(|model| model.id == id) {
                let mut variant = choice.clone();
                variant.id = id;
                variant.is_default = false;
                models.push(variant);
            }
        }
    }
    let meta = model_meta(resp);
    for m in &mut models {
        let own = meta.get(&m.id).unwrap_or(&Value::Null);
        let session: &[Choice] = if per_model && !m.is_default {
            &[]
        } else {
            &session_thinking
        };
        m.thinking_options = model_thinking(own, m.is_default, session);
        m.default_thinking_option_id = m
            .thinking_options
            .iter()
            .find(|c| c.is_default)
            .map(|c| c.id.clone());
    }
    Reported {
        modes,
        cur_mode,
        mode_cfg,
        models,
        cur_model,
        model_cfg,
    }
}

fn config_select(opts: &Value, category: &str) -> Option<(String, Vec<Choice>, Option<String>)> {
    let o = opts
        .as_array()?
        .iter()
        .find(|o| o["category"] == category && o["type"] == "select")?;
    let id = o["id"].as_str()?.to_string();
    Some((
        id,
        option_choices(o),
        o["currentValue"].as_str().map(String::from),
    ))
}

fn option_choices(o: &Value) -> Vec<Choice> {
    let (list, cur) = choices(o, "options", "value", "currentValue");
    if !list.is_empty() {
        return list;
    }
    let list = o["options"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|g| choices(g, "options", "value", "currentValue").0)
        .collect();
    mark_default(list, cur.as_deref())
}

fn find_option<'a>(opts: &'a Value, key: &str) -> Option<&'a Value> {
    let selects = || {
        opts.as_array()
            .into_iter()
            .flatten()
            .filter(|o| o["type"] == "select")
    };
    selects()
        .find(|o| o["id"] == key)
        .or_else(|| selects().find(|o| o["category"] == key))
}

fn is_mode_option(o: &Value, mode_cfg: Option<&str>) -> bool {
    o["category"] == "mode" || mode_cfg.is_some_and(|id| o["id"] == id)
}

fn forget_choices(opts: &mut Value) {
    for o in opts.as_array_mut().into_iter().flatten() {
        if o["type"] == "select" && o["category"] != "mode" && o["category"] != "model" {
            o["options"] = json!([]);
        }
    }
}

fn after_set(opts: &mut Value, reply: &Value, cfg: Option<&str>, value: &str) {
    if reply["configOptions"].is_array() {
        *opts = reply["configOptions"].clone();
    } else if let Some(cfg) = cfg
        && let Some(o) = opts
            .as_array_mut()
            .and_then(|a| a.iter_mut().find(|o| o["id"] == cfg))
    {
        o["currentValue"] = json!(value);
    }
}

async fn set_value(
    conn: &Conn,
    session_id: &str,
    cfg: Option<&str>,
    what: &str,
    value: &str,
) -> Result<Value, RpcError> {
    match cfg {
        Some(id) => {
            conn.request(
                "session/set_config_option",
                json!({"sessionId": session_id, "configId": id, "value": value}),
            )
            .await
        }
        None => {
            let key = format!("{what}Id");
            conn.request(
                &format!("session/set_{what}"),
                json!({"sessionId": session_id, key: value}),
            )
            .await
        }
    }
}

#[derive(Default)]
pub(crate) struct Selection {
    pub mode: Option<String>,
    pub model: Option<String>,
    pub thought_level: Option<String>,
}

pub(crate) async fn apply_selection(
    conn: &Conn,
    session: &str,
    resp: &mut Value,
    want: Selection,
) -> Result<(), RpcError> {
    let report = reported(resp, false);
    let opts = &mut resp["configOptions"];
    for (kind, requested, current, cfg) in [
        ("mode", want.mode, report.cur_mode, report.mode_cfg),
        ("model", want.model, report.cur_model, report.model_cfg),
    ] {
        if let Some(want) = requested
            && current.as_ref() != Some(&want)
        {
            let reply = set_value(conn, session, cfg.as_deref(), kind, &want).await?;
            after_set(opts, &reply, cfg.as_deref(), &want);
        }
    }
    if let Some(want) = want.thought_level
        && let Some((cfg, _, current)) = config_select(opts, "thought_level")
        && current.as_ref() != Some(&want)
    {
        let reply = set_value(conn, session, Some(&cfg), "option", &want).await?;
        after_set(opts, &reply, Some(&cfg), &want);
    }
    Ok(())
}

pub fn first_line(s: &str, max: usize) -> String {
    let line = s
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    if line.chars().count() <= max {
        return line.to_string();
    }
    let cut: String = line.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

pub(crate) fn is_background(agent: bool, workspace: bool) -> bool {
    agent || workspace
}

pub(crate) fn raises_attention(agent: bool, workspace: bool) -> bool {
    !is_background(agent, workspace)
}

pub(crate) async fn without_background(ctx: &Ctx, agents: &mut Vec<Agent>) {
    let mut workspace_background: HashMap<String, bool> = HashMap::new();
    let mut kept = Vec::with_capacity(agents.len());
    for agent in std::mem::take(agents) {
        let bg = match workspace_background.get(&agent.workspace_id) {
            Some(bg) => *bg,
            None => {
                let bg = ctx
                    .workspace(&agent.workspace_id)
                    .await
                    .is_ok_and(|w| w.background);
                workspace_background.insert(agent.workspace_id.clone(), bg);
                bg
            }
        };
        if !is_background(agent.background, bg) {
            kept.push(agent);
        }
    }
    *agents = kept;
}

async fn raise_attention(
    ctx: &Ctx,
    agent_background: bool,
    kind: AttentionKind,
    id: &str,
    ws: &str,
    title: &str,
) {
    let workspace_background =
        !agent_background && ctx.workspace(ws).await.is_ok_and(|w| w.background);
    if kind == AttentionKind::AgentFinished
        && crate::subscriptions::awaiting_children(ctx, id).await
    {
        return;
    }
    if raises_attention(agent_background, workspace_background) {
        attention::raise_for_agent(ctx, kind, id, ws, title).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_background_agent_or_workspace_is_background_and_raises_no_attention() {
        assert!(!is_background(false, false));
        assert!(is_background(true, false), "its own flag");
        assert!(is_background(false, true), "its workspace's flag");
        assert!(raises_attention(false, false));
        assert!(!raises_attention(true, false));
        assert!(!raises_attention(false, true));
        assert!(!raises_attention(true, true));
    }

    fn allow() -> Value {
        json!({"outcome": "selected", "optionId": "allow"})
    }

    #[tokio::test]
    async fn an_answer_already_sent_beats_a_withdrawal() {
        let (tx, rx) = oneshot::channel();
        let token = CancellationToken::new();
        tx.send(allow()).expect("send");
        token.cancel();
        let withdraw = async { panic!("withdrew an answered request") };
        let got = answer_or_withdrawn(rx, &token, withdraw).await;
        assert_eq!(got, Ok(Some(allow())));
    }

    #[tokio::test]
    async fn a_withdrawal_before_any_answer_cancels_the_request() {
        let (_tx, rx) = oneshot::channel::<Value>();
        let token = CancellationToken::new();
        token.cancel();
        let got = answer_or_withdrawn(rx, &token, async { true }).await;
        assert_eq!(got, Err(RpcError::request_cancelled()));
    }

    #[tokio::test]
    async fn a_withdrawal_that_loses_to_respond_delivers_the_answer() {
        let (tx, rx) = oneshot::channel();
        let token = CancellationToken::new();
        token.cancel();
        let withdraw = async move {
            tx.send(allow()).expect("send");
            false
        };
        let got = answer_or_withdrawn(rx, &token, withdraw).await;
        assert_eq!(got, Ok(Some(allow())));
    }

    #[tokio::test]
    async fn a_withdrawal_after_the_turn_cancelled_does_not_hang() {
        let (tx, rx) = oneshot::channel::<Value>();
        let token = CancellationToken::new();
        token.cancel();
        let withdraw = async move {
            drop(tx);
            false
        };
        let got = answer_or_withdrawn(rx, &token, withdraw).await;
        assert_eq!(got, Ok(None));
    }

    fn version(text: &str, done: bool, rev: u64) -> Value {
        json!({"id": "i1", "agent_id": "a", "index": 0, "kind": "assistant_message",
               "data": {"text": text}, "done": done, "created_at": 1, "rev": rev})
    }

    #[test]
    fn open_text_items_stream_as_appends() {
        let mut s = Sent::default();
        let d = s.shape(version("hé", false, 1), false).expect("delta");
        assert_eq!(d["op"], "upsert");
        assert_eq!(d["item"]["data"]["text"], "hé");
        assert_eq!(d["item"]["rev"], 1);
        let d = s.shape(version("hé😀", false, 1), false).expect("delta");
        assert_eq!(
            d,
            json!({"op": "append", "id": "i1", "offset": 2, "text": "😀", "rev": 1})
        );
        let d = s.shape(version("hé😀!", false, 2), true).expect("delta");
        assert_eq!(d["offset"], 4);
        assert!(s.shape(version("hé😀!", false, 2), false).is_none());
        assert!(s.shape(version("hé", false, 1), true).is_none());
        let d = s.shape(version("hé😀!", false, 3), true).expect("delta");
        assert_eq!(
            d,
            json!({"op": "append", "id": "i1", "offset": 5, "text": "", "rev": 3})
        );
        let d = s.shape(version("other", false, 3), false).expect("delta");
        assert_eq!(d["op"], "upsert");
        let mut v = version("other!", false, 3);
        v["data"]["sender"] = json!("x");
        assert_eq!(s.shape(v, false).expect("delta")["op"], "upsert");
        let d = s.shape(version("other!!", true, 4), true).expect("delta");
        assert_eq!(d["op"], "upsert");
        assert!(s.open.is_empty());
    }

    #[test]
    fn timeline_deltas_match_their_declared_type() {
        let mut s = Sent::default();
        let deltas = [
            s.shape(version("hé", false, 1), false),
            s.shape(version("hé😀", false, 2), false),
            s.shape(version("hé😀", true, 3), false),
        ];
        for d in deltas.into_iter().map(|d| d.expect("delta")) {
            let typed: crate::api::TimelineDelta =
                serde_json::from_value(d.clone()).expect("typed");
            assert_eq!(serde_json::to_value(typed).expect("json"), d);
        }
    }

    #[test]
    fn first_line_truncates() {
        assert_eq!(first_line("\n  fix the bug  \nmore", 60), "fix the bug");
        let long = "a".repeat(100);
        assert_eq!(first_line(&long, 60).chars().count(), 60);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_kills_the_adapter_while_the_state_is_locked() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let config = paseo_core::config::Config::load(dir.path())?;
        let ctx = Ctx::with_db(config, paseo_core::db::Db::open_in_memory()?)?;
        store::init_schema(&ctx)?;
        ctx.db.with(|c| procs::init_schema(c))?;
        let providers = Arc::new(Providers::load(&ctx)?);
        let agent = Agent {
            id: "agt_1".into(),
            labels: Default::default(),
            workspace_id: "wks_1".into(),
            provider: "fake".into(),
            title: "t".into(),
            status: AgentStatus::Running,
            model: None,
            mode: None,
            parent: None,
            open_tabs: vec![],
            capabilities: vec![],
            session_id: None,
            cwd: None,
            archived: false,
            archived_at: None,
            created_at: 0,
            updated_at: 0,
            last_turn_at: None,
            last_user_message_at: None,
            last_usage: None,
            session_metrics: Vec::new(),
            background_tasks: 0,
            background: false,
            hidden: false,
        };
        let rt = AgentRt::new(
            ctx.clone(),
            providers,
            Default::default(),
            agent,
            false,
            0,
            0,
        );
        let launch = paseo_provider::acp::Launch {
            command: "sleep".into(),
            args: vec!["30".into()],
            ..Default::default()
        };
        let handler: Arc<dyn Handler> = rt.clone();
        let conn = Conn::spawn(&launch, dir.path(), handler)?;
        *rt.proc_slot() = Some(conn.clone());
        let pid = conn.pid().ok_or_else(|| anyhow::anyhow!("no pid"))?;
        procs::record(&ctx, pid, "agt_1").await;
        assert!(procs::identity(pid).is_some());

        let held = rt.st.lock().await;
        let stopper = tokio::spawn({
            let rt = rt.clone();
            async move { rt.stop_process().await }
        });
        let t0 = Instant::now();
        while procs::identity(pid).is_some() && t0.elapsed() < Duration::from_secs(3) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(procs::identity(pid).is_none(), "adapter survived shutdown");
        assert!(!stopper.is_finished());
        stopper.await?;
        assert!(t0.elapsed() >= SHUTDOWN_LOCK - Duration::from_millis(500));
        drop(held);
        assert!(rt.proc_slot().is_none());
        let rows: i64 = ctx
            .db
            .call(|c| Ok(c.query_row("SELECT COUNT(*) FROM agent_processes", [], |r| r.get(0))?))
            .await?;
        assert_eq!(rows, 0);
        Ok(())
    }

    #[test]
    fn catalog_keeps_descriptions_defaults_and_thinking() {
        let claude = json!({
            "modes": {"currentModeId": "auto", "availableModes": [
                {"id": "default", "name": "Manual", "description": "Always ask"},
                {"id": "auto", "name": "Auto"}]},
            "configOptions": [
                {"id": "model", "category": "model", "type": "select", "currentValue": "default",
                 "options": [{"value": "default", "name": "Default", "description": "Opus"},
                             {"value": "haiku", "name": "Haiku"}]},
                {"id": "effort", "category": "thought_level", "type": "select", "currentValue": "medium",
                 "options": [{"value": "low", "name": "Low"}, {"value": "medium", "name": "Medium"}]}]
        });
        let r = reported(&claude, false);
        assert_eq!(r.modes[0].description.as_deref(), Some("Always ask"));
        assert!(r.modes[1].is_default && !r.modes[0].is_default);
        assert!(r.models[0].is_default);
        assert_eq!(r.models[0].description.as_deref(), Some("Opus"));
        let ids: Vec<&str> = r.models[1]
            .thinking_options
            .iter()
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(ids, ["low", "medium"]);
        assert_eq!(
            r.models[0].default_thinking_option_id.as_deref(),
            Some("medium")
        );
        let own = json!({
            "models": {"currentModelId": "m1", "availableModels": [
                {"modelId": "m1", "name": "One", "_meta": {"reasoningEffort": "hi",
                    "reasoningEfforts": [{"id": "lo", "label": "Lo"}, {"id": "hi", "label": "Hi"}]}},
                {"modelId": "m2", "name": "Two", "_meta": {"supportsReasoningEffort": false}},
                {"modelId": "m3", "name": "Three"}]},
            "configOptions": [{"id": "e", "category": "thought_level", "type": "select",
                "currentValue": "x", "options": [{"value": "x", "name": "X"}]}]
        });
        let r = reported(&own, false);
        assert_eq!(r.models[0].thinking_options.len(), 2);
        assert_eq!(
            r.models[0].default_thinking_option_id.as_deref(),
            Some("hi")
        );
        assert!(r.models[1].thinking_options.is_empty());
        assert_eq!(r.models[2].thinking_options[0].id, "x");
    }

    fn thinking_by_model(r: &Reported) -> Vec<(String, Vec<String>, Option<String>)> {
        r.models
            .iter()
            .map(|m| {
                let ids = m.thinking_options.iter().map(|c| c.id.clone()).collect();
                (m.id.clone(), ids, m.default_thinking_option_id.clone())
            })
            .collect()
    }

    #[test]
    fn each_model_gets_its_own_thinking_levels_from_model_option_thinking_levels() {
        let vibe = json!({
            "configOptions": [
                {"id": "model", "name": "Model", "category": "model", "type": "select",
                 "currentValue": "subq", "options": [
                    {"value": "subq", "name": "SubQ", "_meta": {"thinking_levels": ["low", "high", "max"]}},
                    {"value": "ember", "name": "Ember", "_meta": {"thinking_levels":
                        ["minimal", "low", "medium", "high", "xhigh", "max"]}},
                    {"value": "flash", "name": "Flash", "_meta": {"thinking_levels": ["off", "high"]}}]},
                {"id": "thinking", "name": "Thinking", "category": "thought_level", "type": "select",
                 "currentValue": "high", "options": [
                    {"value": "low", "name": "Low"}, {"value": "high", "name": "High"},
                    {"value": "max", "name": "Max"}]}]
        });
        let r = reported(&vibe, false);
        let strs = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let high = Some("high".to_string());
        assert_eq!(
            thinking_by_model(&r),
            [
                ("subq".into(), strs(&["low", "high", "max"]), high.clone()),
                (
                    "ember".into(),
                    strs(&["minimal", "low", "medium", "high", "xhigh", "max"]),
                    high.clone()
                ),
                ("flash".into(), strs(&["off", "high"]), high),
            ]
        );
        assert_eq!(r.models[2].thinking_options[0].name, "Off");
    }

    #[test]
    fn non_active_model_with_reasoning_efforts_naming_no_default_has_none() {
        let reply = json!({
            "models": {"currentModelId": "active", "availableModels": [
                {"modelId": "active", "name": "Active"},
                {"modelId": "other", "name": "Other", "_meta": {"reasoningEfforts":
                    [{"id": "low", "label": "Low"}, {"id": "high", "label": "High"}]}}]},
            "configOptions": [{"id": "t", "category": "thought_level", "type": "select",
                "currentValue": "high", "options": [{"value": "low", "name": "Low"},
                                                    {"value": "high", "name": "High"}]}]
        });
        let r = reported(&reply, false);
        assert_eq!(r.models[1].thinking_options.len(), 2);
        assert_eq!(r.models[1].default_thinking_option_id, None);
    }

    #[test]
    fn thinking_levels_model_never_defaults_to_a_level_it_does_not_list() {
        let reply = json!({
            "models": {"currentModelId": "active", "availableModels": [
                {"modelId": "active", "name": "Active"},
                {"modelId": "flash", "name": "Flash", "_meta": {"thinking_levels": ["off", "high"]}}]},
            "configOptions": [{"id": "t", "category": "thought_level", "type": "select",
                "currentValue": "max", "options": [{"value": "low", "name": "Low"},
                    {"value": "high", "name": "High"}, {"value": "max", "name": "Max"}]}]
        });
        let r = reported(&reply, false);
        assert_eq!(r.models[1].thinking_options.len(), 2);
        assert_eq!(r.models[1].default_thinking_option_id, None);
    }

    #[test]
    fn catalog_includes_new_codex_default_missing_from_legacy_models() {
        let reply = json!({
            "models": {"currentModelId": "new-astra[medium]", "availableModels": [
                {"modelId": "old-astra[medium]", "name": "Old Astra"}]},
            "configOptions": [
                {"id": "model", "category": "model", "type": "select", "currentValue": "new-astra",
                 "options": [{"value": "old-astra", "name": "Old Astra"},
                             {"value": "new-astra", "name": "New Astra"}]},
                {"id": "effort", "category": "thought_level", "type": "select", "currentValue": "medium",
                 "options": [{"value": "medium", "name": "Medium"}, {"value": "high", "name": "High"}]}
            ]
        });
        let reported = reported(&reply, false);
        let ids = reported
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            ["old-astra[medium]", "new-astra[medium]", "new-astra[high]"]
        );
        assert!(reported.models[1].is_default);
        assert_eq!(reported.cur_model.as_deref(), Some("new-astra[medium]"));
        assert_eq!(reported.model_cfg, None);
    }

    #[test]
    fn mcp_url_rewrites_wildcard() {
        assert_eq!(mcp_url("0.0.0.0:7767"), "http://127.0.0.1:7767/mcp");
        assert_eq!(mcp_url("127.0.0.1:1"), "http://127.0.0.1:1/mcp");
        assert_eq!(mcp_url("10.0.0.0:7767"), "http://10.0.0.0:7767/mcp");
        assert_eq!(mcp_url("[::]:7767"), "http://[::1]:7767/mcp");
        assert_eq!(mcp_url("[fd00::1]:9"), "http://[fd00::1]:9/mcp");
        assert_eq!(mcp_url("myhost:7767"), "http://127.0.0.1:7767/mcp");
    }

    fn worker_question_item(questions: Value) -> Value {
        let mut properties = serde_json::Map::new();
        for (i, q) in questions.as_array().expect("questions").iter().enumerate() {
            let one_of: Vec<Value> = q["options"]
                .as_array()
                .expect("options")
                .iter()
                .map(|o| json!({"const": o["label"], "title": o["label"]}))
                .collect();
            let select = json!({"type": "string", "oneOf": one_of});
            let mut p = json!({"title": q["header"], "description": q["question"]});
            if q["multiSelect"] == true {
                p["type"] = json!("array");
                p["items"] = select;
            } else {
                p.as_object_mut()
                    .expect("object")
                    .extend(select.as_object().cloned().expect("object"));
            }
            properties.insert(format!("question_{i}"), p);
            properties.insert(format!("question_{i}_custom"), json!({"type": "string"}));
        }
        let params = json!({"toolCallId": "toolu_1", "mode": "form", "message": "AskUserQuestion",
            "requestedSchema": {"type": "object", "properties": properties}});
        let input = json!({"questions": questions});
        let parsed = elicitation::parse(&params, Some(&input)).expect("a form Paseo shows");
        json!({
            "question": true,
            "fields": elicitation::fields(&parsed),
            "detail": {"type": "plain_text", "questions": elicitation::detail_questions(&parsed)},
            "options": [{"id": "submit", "kind": "allow_once"}, {"id": "dismiss", "kind": "reject_once"}],
        })
    }

    fn decide(item: &Value, answers: Value) -> Result<Value, String> {
        let params: PermissionDecisionParams = serde_json::from_value(
            json!({"id": "agt", "request_id": "perm", "behavior": "allow", "answers": answers}),
        )
        .expect("params");
        let (option, answers) = params.resolve(item).map_err(|e| e.to_string())?;
        assert_eq!(option, elicitation::SUBMIT);
        elicitation::accept_content(item, &answers.expect("answers"))
    }

    #[test]
    fn app_answers_keyed_by_header_and_text_are_one_answer_each() {
        let text = "You wrote: \"Grand rule to the Repo: No more counts is allowed. Comments\". Which rule do you mean?";
        let item = worker_question_item(json!([{"question": text, "header": "Counts rule",
            "multiSelect": false, "options": [{"label": "No counts in code comments"},
            {"label": "No count figures in output"}, {"label": "Rule in AGENTS.md only"}]}]));
        let pick = "No counts in code comments";
        assert_eq!(
            decide(&item, json!({"Counts rule": pick, text: pick})),
            Ok(json!({"question_0": pick}))
        );
        let other = "Both, and a guard";
        assert_eq!(
            decide(&item, json!({"Counts rule": other, text: other})),
            Ok(json!({"question_0_custom": other}))
        );
    }

    #[test]
    fn app_answers_to_questions_sharing_their_text_stay_with_their_question() {
        let item = worker_question_item(json!([
            {"question": "Which one?", "header": "Server", "options": [{"label": "A"}, {"label": "B"}]},
            {"question": "Which one?", "header": "Client", "multiSelect": true,
             "options": [{"label": "C"}, {"label": "D"}]},
            {"question": "Proceed?", "header": "Client", "options": [{"label": "Yes"}, {"label": "No"}]},
        ]));
        let answers = json!({
            "Server": "A", "Client": "C, D", "Client (2)": "No",
            "Which one?": "C, D", "Proceed?": "No",
        });
        assert_eq!(
            decide(&item, answers),
            Ok(json!({"question_0": "A", "question_1": ["C", "D"], "question_2": "No"}))
        );
    }
}

#[cfg(test)]
mod queued_persistence_tests {
    use super::*;

    #[test]
    fn queue_row_without_steer_loads_as_an_ordinary_prompt() {
        let row = Queued {
            id: "prm_old".into(),
            created_at: 1,
            p: Prompt {
                text: "hello".into(),
                uploaded_images: Vec::new(),
                images: vec![],
                sender: "phone".into(),
                source: None,
                switch: None,
                origin: None,
            },
            steer: true,
            admitted: false,
            held: false,
            batch: Vec::new(),
        };
        let mut old = serde_json::to_value(vec![row]).expect("serialize");
        old[0].as_object_mut().expect("object").remove("steer");
        let loaded: VecDeque<Queued> = serde_json::from_value(old).expect("old row loads");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "prm_old");
        assert!(!loaded[0].steer);
        assert!(!loaded[0].held);
    }
}
