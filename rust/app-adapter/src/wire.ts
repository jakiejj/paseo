// Shapes of the Rust daemon protocol (rust/API.md, crates/protocol). Hand-written
// because the Rust side does not export TS types; keep in sync with
// crates/protocol/src/{envelope,types,frame}.rs.

export const PROTOCOL_VERSION = 1;

/** Binary channel 0 carries control JSON once a codec is negotiated. */
export const CONTROL_CHANNEL = 0;
export const FRAME_COMPRESSED = 1;
export const FRAME_END = 2;

export interface ApiErrorBody {
  code: string;
  message: string;
  data?: unknown;
}

export interface Welcome {
  protocol: number;
  version: string;
  codec?: string;
  host: string;
  cluster?: string;
  capabilities: string[];
  caller: string;
  /** This connection's entry in `daemon.clients`. */
  session_id?: string;
}

/** One connection as the daemon's `daemon.clients` topic lists it (`ClientSession` in core). */
export interface RsClientSession {
  sessionId: string;
  deviceKey?: string;
  principalId: string;
  name?: string;
  clientType?: string;
  appKind?: string;
  platform?: string;
  osName?: string;
  osVersion?: string;
  deviceModel?: string;
  browserName?: string;
  appVersion?: string;
  connectedAtMs: number;
  transport: string;
  remoteIp?: string;
  ipSource?: string;
}

export interface ServerMsg {
  welcome?: Welcome;
  id?: number;
  ok?: unknown;
  err?: ApiErrorBody;
  snapshot?: unknown;
  sub?: number;
  seq?: number;
  delta?: unknown;
  channel?: number;
  resync?: boolean;
  closed?: ApiErrorBody;
  /** An event streamed on the call `id` before its answer, with its value in `data`. */
  event?: string;
  data?: unknown;
}

export type CollectionDelta<T> = { op: "upsert"; item: T } | { op: "remove"; id: string };

export interface ProviderProfile {
  provider: string;
  name: string;
  model?: string;
  mode?: string;
  options: Record<string, string>;
  id?: string;
  icon?: string;
  color?: string;
  notes?: string;
  system_prompt?: string;
  thinking_option_id?: string;
  launch_options?: Record<string, unknown>;
}

export interface Project {
  id: string;
  path: string;
  name: string;
  /** Present on a jj repo (docs/jj.md); absent for a plain directory. */
  jj?: { colocated: boolean };
  created_at: number;
  /** Normalized `host/owner/repo` of the `origin` (else first) remote. */
  remote?: string;
  /** Cross-host identity: the same key on two hosts is the same repository. */
  key?: string;
}

export interface Workspace {
  id: string;
  project_id: string;
  /** `main` (jj's `default` workspace at the project root) or `added`. */
  kind: "main" | "added";
  path: string;
  title: string;
  /** The jj workspace behind it; absent for a plain directory. */
  jj?: { name: string; colocated: boolean };
  /** The bookmark push and pull requests use (a name; jj gets it on the first push). */
  bookmark?: string;
  archived: boolean;
  /** When it was last archived, unix ms; absent from daemons that predate `workspace.archive.list`. */
  archived_at?: number;
  created_by_daemon: boolean;
  created_at: number;
}

/** One row of `workspace.archive.list` (capability `workspace_archive_list`). */
export interface ArchivedWorkspaceRow {
  workspace_id: string;
  project_id: string;
  project_name: string;
  name: string;
  bookmark: string | null;
  /** Unix ms. */
  archived_at: number;
  agents: { id: string; title: string | null; provider: string }[];
}

/** `workspace.archive.list`, latest archive first; `has_more` when the list was cut at `limit`. */
export interface WorkspaceArchiveListResult {
  workspaces: ArchivedWorkspaceRow[];
  has_more: boolean;
}

/** `workspace.setup.status` / `workspace.setup`; commands run in order and a failure stops the run. */
export type SetupState = "pending" | "running" | "succeeded" | "failed";

export interface SetupCommand {
  command: string;
  status: SetupState;
  exit_code?: number;
  duration_ms?: number;
  /** Stdout and stderr interleaved; the last 64 KiB. */
  log: string;
  truncated?: boolean;
}

export interface WorkspaceSetup {
  workspace_id: string;
  status: Exclude<SetupState, "pending">;
  commands: SetupCommand[];
  started_at: number;
  finished_at?: number;
  error?: string;
}

/** An item of the `workspace.setups` collection; `id` is the workspace id. */
export interface SetupSummary {
  id: string;
  status: WorkspaceSetup["status"];
}

export type AgentStatus = "starting" | "idle" | "running" | "blocked" | "error" | "closed";

export interface Agent {
  id: string;
  workspace_id: string;
  provider: string;
  title: string;
  status: AgentStatus;
  model?: string;
  mode?: string;
  parent?: string;
  /** Clients with the agent open in a tab (`agent.tab.set`). */
  open_tabs?: string[];
  capabilities: string[];
  session_id?: string;
  archived: boolean;
  created_at: number;
  updated_at: number;
  /** How many background tasks the live session runs; absent when none. */
  background_tasks?: number;
}

/** One of `agent.tasks`' tasks: what an agent's session left running outside its turn. */
export interface BackgroundTask {
  /** Explicit provider capability when available. */
  can_stop?: boolean;
  /** What `agent.task.stop` takes as `task_id`. */
  id: string;
  /** `shell` (a command), `monitor`, or `other`. */
  kind: string;
  /** What the agent said the task is for. */
  description?: string;
  command?: string;
  cwd?: string;
  pid?: number;
  /** When it started, ms since the epoch. */
  started_at: number;
  output_path?: string;
}

export interface TimelineItem {
  id: string;
  agent_id: string;
  index: number;
  kind:
    | "user_message"
    | "assistant_message"
    | "thought"
    | "tool_call"
    | "plan"
    | "permission"
    | "system"
    | "error"
    | "turn_end";
  data: Record<string, unknown>;
  done: boolean;
  created_at: number;
  /** The agent's write counter at this item's last saved write; resume with `since_rev`. */
  rev?: number;
}

export interface PermissionOption {
  id: string;
  name: string;
  /** ACP option kind: allow_once, allow_always, reject_once, reject_always. */
  kind: string;
}

export interface Terminal {
  id: string;
  workspace_id: string;
  title: string;
  cols: number;
  rows: number;
  running: boolean;
  exit_code?: number;
  script?: string;
  created_at: number;
  /** From shell integration (OSC 633); unset without it. */
  activity?: "idle" | "running" | "needs_input";
  /** The last command's exit code (OSC 633 `D`). */
  last_exit_code?: number;
}

/** A session select config option, from `agent.options.list`. */
export interface AgentOption {
  id: string;
  name: string;
  /** ACP category: `mode`, `model`, `thought_level`, or another. */
  category?: string;
  current?: string;
  choices: Choice[];
}

export type AttentionKind =
  | "agent_finished"
  | "permission_pending"
  | "agent_error"
  | "terminal_waiting"
  /** Target is the project path: its `.paseo/config.toml` gated sections were skipped until `project.trust`. */
  | "project_untrusted"
  /** Target is the host-local thread id: a post mentioned the user, or landed in a thread the user created while unwatched. */
  | "thread_post";

export interface Attention {
  id: string;
  kind: AttentionKind;
  target: string;
  workspace_id: string;
  title: string;
  created_at: number;
  /** `terminal_waiting` only: the command finished, or the terminal went quiet and may want input. */
  reason?: "finished" | "needs_input";
}

export interface HostInfo {
  id: string;
  name: string;
  address?: string;
  reachable: boolean;
  hops?: number;
  /** host.list entries also carry the version and build revision a member gossips. */
  version?: string;
  revision?: string;
  /** The member's build label, e.g. `2612140748-c8c76e54`; absent from older hosts. */
  version_label?: string;
}

export interface HostInfoResult {
  id: string;
  name: string;
  version: string;
  revision?: string;
  /** What to show people for this build, e.g. `2612140748-c8c76e54`. */
  version_label?: string;
  protocol: number;
  capabilities: string[];
  cluster?: string;
  /** What the calling credential may do on this host. */
  own_capabilities?: string[];
}

/** Encode a binary frame `[flags u8][channel u16 BE][payload]`. */
export function encodeFrame(flags: number, channel: number, payload: Uint8Array): Uint8Array {
  const out = new Uint8Array(3 + payload.length);
  out[0] = flags;
  out[1] = (channel >> 8) & 0xff;
  out[2] = channel & 0xff;
  out.set(payload, 3);
  return out;
}

export function decodeFrame(
  data: Uint8Array,
): { flags: number; channel: number; payload: Uint8Array } | null {
  if (data.length < 3) return null;
  return { flags: data[0], channel: (data[1] << 8) | data[2], payload: data.subarray(3) };
}

/** `provider.list` entry. */
/** `daemon.status`. The counts are null when the daemon could not read them. */
export interface DaemonStatus {
  host_id: string;
  host_name: string;
  version: string;
  revision?: string;
  version_label?: string;
  uptime_secs: number;
  pid: number;
  home: string;
  listen: string;
  log_file: string;
  agents: number | null;
  terminals: number | null;
  workspaces: number | null;
  providers: { id: string; name: string; on_path: boolean }[];
}

/** `agent.sessions.list` row: a provider session that can be imported. */
export interface ProviderSession {
  provider: string;
  session_id: string;
  cwd: string;
  title?: string;
  first_prompt?: string;
  last_prompt?: string;
  last_activity_at: number;
}

/** A model, mode or option choice (`provider.list`, `agent.options.list`). */
export interface Choice {
  id: string;
  name: string;
  description?: string;
  /** What a new session starts with. */
  is_default?: boolean;
  /** Models only: the thinking (reasoning effort) levels. */
  thinking_options?: Choice[];
  default_thinking_option_id?: string;
  /** Modes only: the app's icon name (`ShieldOff`). Absent from daemons before Full access. */
  icon?: string;
  /** Modes only: the app's color tier (`dangerous`). Absent from daemons before Full access. */
  color_tier?: string;
}

export interface ProviderInfo {
  id: string;
  name: string;
  available: boolean;
  enabled?: boolean;
  models: Choice[];
  modes: Choice[];
  /**
   * The mode new agents start in, when the provider's plugin declares one (Antigravity's Full
   * access). Absent otherwise, and from daemons before it.
   */
  default_mode?: string;
}

/** `file.list` entry; `path` is relative to the workspace root. */
export interface FileEntry {
  name: string;
  path: string;
  kind: "file" | "dir" | "symlink";
  size: number;
  /** ms since the epoch. */
  mtime?: number;
}

/** `file.read`: `text` for UTF-8 files, `base64` otherwise. */
export interface FileContent {
  text?: string;
  base64?: string;
  size: number;
  binary: boolean;
  /** ms since the epoch. */
  mtime?: number;
}

/** `fs.suggest` entry: an absolute directory. */
export interface DirSuggestion {
  path: string;
  name: string;
  git: boolean;
}

/** `script.list` entry; `terminal_id` is the running instance. */
export interface ScriptInfo {
  name: string;
  command: string;
  terminal_id?: string;
}

/** A `jj.bookmarks` entry (docs/jj.md, "Types"). */
export interface JjBookmark {
  name: string;
  /** Absent when deleted locally, or conflicted. */
  change_id?: string;
  conflict: boolean;
  remotes: { remote: string; change_id?: string; tracked: boolean; synced: boolean }[];
}

/** `file.download` chunk. */
export interface FileChunk {
  base64: string;
  offset: number;
  size: number;
  eof: boolean;
}

/** `skill.list` / `skill.select` / `skill.uninstall`. */
export type SkillSelection = { mode: "all" } | { mode: "custom"; skills: string[] };
export interface SkillList {
  /** `null` until chosen; nothing installs before that. */
  selection: SkillSelection | null;
  targets: string[];
  skills: {
    name: string;
    description: string;
    custom: boolean;
    selected: boolean;
    state: "not_installed" | "installed" | "outdated" | "conflict";
  }[];
  errors?: string[];
}

/** `agent.commands.list`. */
export interface CommandsList {
  commands: { name: string; description: string; argument_hint: string; kind: string }[];
}

/** `notify.config.get` / `notify.config.set`. `unreached` lists cluster hosts that kept old settings. */
export interface NotifyConfig {
  enabled: boolean;
  topic: string;
  server: string;
  subscribe_url: string;
  unreached?: string[];
}

/**
 * `groq.key.status` / `groq.key.set`: whether this host has a Groq key and where it comes from
 * (`config` = config.toml, `stored` = `groq.key.set`). Never carries the key.
 */
export interface GroqKeyStatus {
  set: boolean;
  source: "config" | "stored" | "none";
}

/** `notify.subscribe_url`: `url` opens anywhere (QR code); `app_url` is the ntfy Android deep link. */
export interface NotifySubscribeUrl {
  url: string;
  app_url: string;
  topic: string;
  server: string;
}

/** `agent.timeline.page`: oldest first; pass the first item's `index` as `before` for the next page. */
export interface TimelinePage {
  items: TimelineItem[];
  has_more: boolean;
}

/** One row of `agent.permissions`: a request still waiting for an answer. */
export interface PermissionRow {
  agent_id: string;
  request_id: string;
  title: string;
  tool_call_id?: string;
  options: PermissionOption[];
  item_id: string;
  created_at: number;
  /** A question item's `detail.questions` (snake_case keys). */
  questions?: unknown[];
}

/** `project.trust` / `project.trust.status`. `hash` is null when the repo file has no gated sections. */
export interface ProjectTrust {
  trusted: boolean;
  hash: string | null;
  sections: string[];
}

/** `plugin.list` entry. `contributes` lists the plugin's contribution kinds. */
export interface PluginInfo {
  id: string;
  name: string;
  builtin: boolean;
  enabled: boolean;
  status: "ok" | "failed" | "stopped";
  error?: string;
  contributes?: unknown;
}

/**
 * `usage.list` / `usage.report` entry: the TS `UsageReportEntry` with every key in snake_case,
 * nested ones too (`report.plan_label`, `windows[].used_pct`, `problem.expires_at`, ...).
 */
export interface UsageReportWire {
  id: string;
  source_id: string;
  source_label: string;
  fetched_at: string;
  [key: string]: unknown;
}
