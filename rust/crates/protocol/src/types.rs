//! Domain types shared by daemon crates and generated clients (D5).
//!
//! IDs are opaque strings with a kind prefix (`prj_`, `wks_`, `agt_`, `trm_`,
//! `att_`). Across a cluster, an object is addressed by `(host, id)`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub type Timestamp = i64; // unix millis

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Project {
    pub id: String,
    /// Absolute path of the main checkout or directory.
    pub path: String,
    pub name: String,
    /// User override. When present, also the effective display name in `name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_name: Option<String>,
    /// Set when `path` is a jj repo; absent for a plain directory. Paseo
    /// refuses git repos without jj (docs/jj.md, decision 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jj: Option<ProjectJj>,
    pub created_at: Timestamp,
    /// Normalized URL of the repository's `origin` (else first) remote,
    /// `host/owner/repo` (no scheme, user, port or `.git`; host lowercased).
    /// Two clones of one remote are two projects with the same `remote`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    /// Cross-host identity: the same key on two hosts means the same
    /// repository. `remote:<remote>` (path lowercased on GitHub, which ignores
    /// its case) when `remote` is a network remote; absent with no remote or
    /// a local-path remote, which names a different repository on every host.
    /// Derived from `remote`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Every remote of the repository, as `key` values (`remote:<host>/<path>`),
    /// sorted and deduplicated. Remotes with no key (local paths, `file://`)
    /// are left out. Clients join checkouts that share a remote when no root
    /// commit links them. Empty from a daemon that predates it, or with no
    /// network remote; clients then use `key` alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remotes: Vec<String>,
    /// Cross-fork identity: the commit id of the repository's first commit
    /// (the root of `trunk()`'s first-parent history, else `@`'s). Clones and
    /// forks share it when their remotes differ. Clients group by it before
    /// any remote. Absent for a plain directory, a repo without commits, a
    /// shallow clone (its history is not complete, so its root is not the
    /// repository's), or until the daemon has read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_commit: Option<String>,
    /// The repository is a shallow clone: its history is cut at a boundary,
    /// so `root_commit` is absent. `git fetch --unshallow` in the checkout
    /// completes it; the daemon then learns the root on its own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shallow: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct ProjectJj {
    /// A `.git` sits next to `.jj`, so git tools work in the project.
    pub colocated: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceKind {
    /// The project's own directory: jj's `default` workspace, or a plain
    /// directory.
    Main,
    /// A secondary jj workspace (`jj workspace add`), or a git worktree from
    /// before jj.
    Added,
}

/// The jj workspace behind a Paseo workspace.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct WorkspaceJjInfo {
    /// jj's workspace name: `default` for Main, `paseo-<slug>` for workspaces
    /// the daemon adds.
    pub name: String,
    /// The workspace is also a git worktree (detached `HEAD`).
    pub colocated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct LocalCheckout {
    /// Absent on a detached HEAD.
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Workspace {
    pub id: String,
    /// A Git checkout observed inside a managed directory, independent of project membership.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_checkout: Option<LocalCheckout>,
    pub project_id: String,
    pub kind: WorkspaceKind,
    pub path: String,
    pub title: String,
    /// Absent for a plain directory and for git worktrees made before jj.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jj: Option<WorkspaceJjInfo>,
    /// The bookmark push and pull requests use. Only a name: jj gets the
    /// bookmark on the first push.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bookmark: Option<String>,
    /// Set on workspaces `workspace.create` made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub populate: Option<Populate>,
    /// The build caches `workspace.create` looked at (docs/workspace-caches.md). Set only on
    /// the create result; `workspace.list` does not return it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caches: Vec<WorkspaceCache>,
    pub archived: bool,
    /// True when the daemon created this workspace; archive deletes only those.
    pub created_by_daemon: bool,
    pub created_at: Timestamp,
    /// Archive this workspace (and its daemon-made directory) when its pull
    /// request merges (V7 change-request watch). Set with `workspace.update`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_archive_on_merge: bool,
    /// Starred by a user; clients pin favorites above the project groups. Set with
    /// `workspace.update`. Shared by every device connected to this daemon.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub favorite: bool,
    /// When a client last opened the workspace, unix ms, on any device. Set by
    /// `workspace.open` (at most once a minute per workspace); omitted until the first open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_opened_at: Option<Timestamp>,
    /// When the workspace was last archived, unix ms. Absent while it is active, and for
    /// workspaces archived before the daemon recorded the time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<Timestamp>,
    /// Who created the workspace: the client device (`kind: device`) or the agent
    /// (`kind: agent`, `source_id: <host>/<agent id>`). Absent when nobody is known, such as
    /// a project opened before origins were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<crate::MessageOrigin>,
    /// Background: hidden from default listings, sidebars and notifications until a client
    /// asks for background items. Set at creation; absent when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
    /// Hidden: kept out of the app's sidebar until someone opens it from a link or a subagent
    /// list. Lists still return it, and it raises attention as usual. Absent when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
}

/// How a new workspace got its files (docs/jj.md, "Methods, best first").
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PopulateMethod {
    /// macOS APFS `clonefile(2)`: copy-on-write, ignored files included.
    Clonefile,
    /// btrfs subvolume snapshot of the source, or of a base subvolume
    /// kept in step with it: copy-on-write, ignored files included.
    Snapshot,
    /// Linux `FICLONE` per file (btrfs, XFS with reflink, bcachefs).
    Ficlone,
    /// Windows block cloning per file (ReFS, Dev Drive).
    Refs,
    /// No copy-on-write: jj wrote the tracked files from the store.
    Checkout,
}

/// What populating a new workspace did: `ms` covers filling the directory
/// (the clone, if any, plus jj adopting or writing the files).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct Populate {
    pub method: PopulateMethod,
    pub ms: u64,
}

/// How the daemon answers the permission requests and questions an agent raises (TS
/// `ToolPolicy`). It sits on top of the provider's mode: it only decides requests the provider
/// sends to the daemon.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct ToolPolicy {
    /// Approved without asking anyone.
    pub preapproved: Vec<ToolRef>,
    /// What happens to every other request. Absent means `ask`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmatched: Option<UnmatchedPermission>,
    /// What the agent is told when `deny` refuses a request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deny_message: Option<String>,
}

/// A tool a [`ToolPolicy`] names. A plain name never matches an MCP request: two servers can
/// expose the same name.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolRef {
    /// A tool of an MCP server, by the server's name in the session's config.
    Mcp { server: String, tool: String },
    /// A tool the provider reports without an MCP identity, by the provider's own name for it.
    Tool { name: String },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UnmatchedPermission {
    /// A person decides.
    Ask,
    /// Refused with the policy's `deny_message`.
    Deny,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Starting,
    Idle,
    Running,
    /// Waiting for a permission answer.
    Blocked,
    Error,
    Closed,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct SessionMetric {
    pub label: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<String>,
}

/// Provider session usage, independent of the account's rate limits.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_used_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_cost_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Agent {
    /// Exact key/value pairs for discovery.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub labels: std::collections::BTreeMap<String, String>,
    pub id: String,
    pub workspace_id: String,
    /// Provider id (`claude`, `codex`, or a configured ACP agent).
    pub provider: String,
    pub title: String,
    pub status: AgentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Parent agent for child agents (may live on another host: `host/id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Clients that have this agent open in a tab (`agent.tab.set`). A child
    /// open in a tab is detached, not archived, with its parent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_tabs: Vec<String>,
    /// Capabilities the session supports: `set_option`, `set_mode`, `set_model`,
    /// and `rewind` (every agent). (`steer` and `background_tasks` are reserved.)
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Provider's own session id, used to resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The folder the agent runs in, inside its workspace. Absent: the
    /// workspace path. Set on import from a subfolder, so the session
    /// resumes where it ran (Claude keys its transcripts by folder).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub archived: bool,
    /// Unix ms of the last archive. Absent on active agents and legacy records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<Timestamp>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    /// When a turn last started or ended (a user prompt accepted, or a turn run), unix ms. Only
    /// turns set it, so clients can tell real activity from record changes (renames, model and
    /// mode switches, favorites). Null until the agent has run a turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_at: Option<Timestamp>,
    /// When the user last sent a prompt, unix ms; null until one is sent. Unlike `last_turn_at`, a
    /// turn that runs without a prompt never sets it. The "last prompt" sort reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_user_message_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_usage: Option<AgentUsage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session_metrics: Vec<SessionMetric>,
    /// How many background tasks the agent's live session runs (`agent.tasks`); absent when
    /// none. Clients count them from here without listing them.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub background_tasks: u32,
    /// A background agent: hidden from default listings, and it raises no attention. Fixed at
    /// creation. Its workspace's flag also makes it background. Absent when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
    /// Hidden: no tab opens for it on its own until someone opens it from a link or a subagent
    /// list. Lists, subagent lists and attention still include it. Absent when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// One entry in an agent timeline. `kind` is ours (provider-neutral, D3);
/// `data` is the kind-specific payload. Items are upserted by `id` while
/// streaming, so deltas are idempotent.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct TimelineItem {
    pub id: String,
    pub agent_id: String,
    /// Position in the timeline; dense, starts at 0.
    pub index: u64,
    pub kind: TimelineKind,
    pub data: Value,
    /// False while the item is still streaming.
    pub done: bool,
    pub created_at: Timestamp,
    /// Per-agent revision of this version, set on items the daemon returns.
    /// Every saved item write takes the next one, so it only grows and
    /// survives restarts; a streaming version between checkpoints repeats the
    /// agent's latest. Resume `agent.timeline` with `since_rev` = the largest
    /// `rev` applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TimelineKind {
    /// `{text, sender?}` — sender is the token name that sent it.
    UserMessage,
    /// `{text}`
    AssistantMessage,
    /// `{text}`
    Thought,
    /// `{tool_call_id, title, kind, status, input?, output?, content?, locations?,
    /// tool_name?, detail?, error?}` — `detail` is the app's `ToolCallDetail`
    /// with snake_case keys (`{type:"edit", file_path, old_string, new_string}`,
    /// `shell`, `read`, `write`, `search`, `fetch`, `plan`, `plain_text`,
    /// `unknown`); `error` is a message string, set only when `status` is
    /// `failed`; `tool_name` is the agent's own tool name when it sends one.
    ToolCall,
    /// `{entries:[{content, status, priority}]}`
    Plan,
    /// `{request_id, title, tool_call_id, kind?, input?, content?, locations?,
    /// tool_name?, detail?, options:[{id,name,kind}], answer?, answered_by?}` —
    /// `detail` is the `ToolCallDetail` of the tool asking (as on `tool_call`):
    /// `{type:"plan", text}` for ExitPlanMode, `plain_text` with `questions`
    /// for AskUserQuestion; `answer` is the chosen option id, or `cancelled`;
    /// `answered_by` is the answering caller's name.
    ///
    /// A question (an ACP form elicitation, such as AskUserQuestion) also has
    /// `question: true`, `message?`, `fields` and `async?`, and its options
    /// are `submit` and `dismiss`. `detail.questions` is `[{field, question,
    /// header?, options:[{label, description?}], multi_select, allow_other}]`.
    /// Answer `submit` with `answers` on `agent.permission.respond`
    /// (`{[field, or question text, or header]: answer}`, multi-select labels
    /// joined with `", "`, then any free text); the item then keeps them in
    /// `answers`. `async: true` (codex-acp's async questions) does not block
    /// the agent.
    Permission,
    /// `{text}`
    System,
    /// `{message, code?, provider_unavailable?}` — `provider_unavailable`
    /// (`auth`, `usage_limit`, `rate_limit`) when the provider said, with a
    /// structured code, that it cannot run turns now.
    Error,
    /// `{reason, cancelled_by?}` turn boundary: `end_turn`, `cancelled`,
    /// `max_tokens`, ... `cancelled_by` is the cancelling caller's name, set
    /// only when `reason` is `cancelled`.
    TurnEnd,
    /// `{agent, rev, mode}` — first item of an agent started from another
    /// agent's transcript (`agent.create` `seed`, `agent.fork`,
    /// `agent.handoff`, `agent.rewind`): `agent` is the host-qualified
    /// source, `rev` the last source rev included, `mode` `full` or `summary`.
    SeededFrom,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Terminal {
    pub id: String,
    pub workspace_id: String,
    pub title: String,
    pub cols: u16,
    pub rows: u16,
    pub running: bool,
    /// Exit code once the process ended; `128 + signal` when a signal killed
    /// it, as shells report it (`terminal.kill` sends SIGHUP: 129).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Script name when started from project config `scripts.<name>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    pub created_at: Timestamp,
    /// What the shell is doing, when shell integration reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<TerminalActivity>,
    /// Exit code of the last command the shell ran (shell integration).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exit_code: Option<i32>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TerminalActivity {
    Idle,
    Running,
    NeedsInput,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AttentionKind {
    AgentFinished,
    PermissionPending,
    AgentError,
    TerminalWaiting,
    /// The repo's `.paseo/config.toml` has setup, teardown, scripts or MCP
    /// servers that were skipped because the project is not trusted (or the
    /// file changed since). `target` is the project path; `project.trust` clears it.
    ProjectUntrusted,
    /// A thread post mentioned the user, or landed in a thread the user
    /// created while no client watched it. `target` is the thread id
    /// (host-local); posting in the thread as the user clears it.
    ThreadPost,
}

/// Why a `terminal_waiting` item was raised.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AttentionReason {
    /// The shell reported the command finished (OSC 633 `D`).
    Finished,
    /// Quiet after input: a guess that the program waits for an answer.
    NeedsInput,
}

/// "Something wants you" (D5). One table feeds the app badge, notifications and the CLI.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Attention {
    pub id: String,
    pub kind: AttentionKind,
    /// `agt_…` or `trm_…` (a project path for `project_untrusted`).
    pub target: String,
    pub workspace_id: String,
    pub title: String,
    pub created_at: Timestamp,
    /// Set on `terminal_waiting` items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<AttentionReason>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct HostInfo {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// Reachable from this host right now (directly or by hops).
    pub reachable: bool,
    /// Hops from this host; 0 is this host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hops: Option<u32>,
}

/// One build cache a workspace create looked at (docs/workspace-caches.md).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct WorkspaceCache {
    /// The rule that named the cache.
    pub rule: String,
    /// The cache folder, relative to the workspace root.
    pub path: String,
    pub status: CacheStatus,
    /// Why it was skipped. Absent when cloned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub ms: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CacheStatus {
    Cloned,
    Skipped,
}
