// Drop-in DaemonClient for the app that speaks the Rust daemon protocol
// (rust/API.md). Public names and signatures follow
// packages/client/src/daemon-client.ts for the methods the app's core loop
// uses; everything else is installed by ./unsupported and fails with a clear
// "not supported by this host" error.

import type {
  AgentPermissionRequest,
  AgentPermissionResponse,
} from "@getpaseo/protocol/agent-types";
import type { HostDirectory } from "@getpaseo/protocol/hosts";
import type { PaseoConfigRaw, ProjectConfigRpcError } from "@getpaseo/protocol/paseo-config-schema";
import type {
  AgentSkillSelection,
  AgentSkillsSaveResult,
  AgentSkillsStatus,
  AgentSnapshotPayload,
  CreationSnapshot,
  FileVersion,
  FileWriteResult,
  MutableDaemonConfig,
  MutableDaemonConfigPatch,
  PluginListItem,
  ProjectPlacementPayload,
  ServerInfoStatusPayload,
  SessionOutboundMessage,
  UsageReportEntry,
  WorkspaceDescriptorPayload,
} from "@getpaseo/protocol/messages";
import { Connection, type ConnectionState } from "./connection";
import {
  type DaemonAuthFailureReason,
  DaemonAuthenticationError,
  DaemonConnectionError,
  DaemonRpcError,
  getDaemonAuthFailureReason,
  notSupported,
} from "./errors";
import {
  iso,
  attentionReason,
  type TerminalInfo,
  toAgentSnapshot,
  toCheckoutStatus,
  toDaemonConfig,
  agentModelId,
  splitEffort,
  toModelDefinitions,
  toModes,
  toHostDirectory,
  toParsedDiffFile,
  toPlacement,
  toPluginListItem,
  toPermissionRequest,
  pickPermissionOption,
  questionAnswers,
  toProjectDescriptor,
  diffParams,
  toSetupSnapshot,
  toTerminalInfo,
  toUsageReportEntry,
  toWorkspaceDescriptor,
  workspaceBucket,
} from "./map";
import { Collection, type CollectionChange } from "./mirror";
import { createOwned, type OwnedController, type OwnedSubscription } from "./owned";
import { type PendingPermission, TimelineProjector, type StreamMessage } from "./timeline";
import type { DaemonTransport, DaemonTransportFactory, WebSocketFactory } from "./transport-types";
import type {
  CreateAgentRequestOptions,
  CreateWorkspaceRequestOptions,
  FetchAgentHistoryOptions,
  FileReadResult,
  OldDaemonClient,
  OldDaemonClientConfig,
} from "./old-client";
import { installAbsent } from "./absent";
import { PROJECT_CONFIG_PATH, paseoConfigToToml, tomlToPaseoConfig } from "./project-config";
import { installUnsupported } from "./unsupported";
import { createWebSocketTransportFactory, defaultWebSocketFactory } from "./websocket-transport";
import type {
  Agent,
  AgentOption,
  Attention,
  AttentionKind,
  DirSuggestion,
  FileChunk,
  GroqKeyStatus,
  NotifyConfig,
  NotifySubscribeUrl,
  ProjectTrust,
  PermissionRow,
  FileContent,
  FileEntry,
  GitBranches,
  SkillList,
  SkillSelection,
  DaemonStatus,
  ProviderInfo,
  ProviderSession,
  ScriptInfo,
  GitDiffFile,
  GitLogEntry,
  GitStatus,
  HostInfo,
  HostInfoResult,
  PluginInfo,
  Project,
  SetupSummary,
  Terminal,
  UsageReportWire,
  Welcome,
  Workspace,
  WorkspaceSetup,
} from "./wire";

export {
  DaemonAuthenticationError,
  DaemonConnectionError,
  DaemonRpcError,
  getDaemonAuthFailureReason,
  notSupported,
  type ConnectionState,
  type DaemonAuthFailureReason,
  type DaemonTransport,
  type DaemonTransportFactory,
};

// ---------------------------------------------------------------- public types

export interface Logger {
  debug(obj: object, msg?: string): void;
  info(obj: object, msg?: string): void;
  warn(obj: object, msg?: string): void;
  error(obj: object, msg?: string): void;
}

export interface DaemonClientTrace {
  isEnabled(): boolean;
  beginSection(name: string, args?: Record<string, string>): void;
  endSection(): void;
}

export interface PluginClientBundle {
  id: string;
  clientBundleHash: string;
  clientBundle: string;
}

export interface PluginClientBundleStore {
  load(): Promise<PluginClientBundle[]>;
  replace(bundles: PluginClientBundle[]): Promise<void>;
}

/**
 * The old client's config, so the app's `satisfies DaemonClientConfig` checks
 * keep their literal types. The adapter reads url, clientType, appVersion,
 * password/authHeader, localCredential, the transport, logger, timeouts and reconnect;
 * the rest (e2ee, capabilities, providerSnapshots, ...) is accepted
 * and ignored because the Rust protocol has no equivalent.
 */
export interface DaemonClientConfig extends Omit<
  OldDaemonClientConfig,
  "transportFactory" | "webSocketFactory" | "logger" | "trace" | "createPluginClientBundleStore"
> {
  /** The Rust daemon's client token (`paseo token issue`). The app's password field carries it. */
  password?: string;
  /** `Bearer <token>` also works. */
  authHeader?: string;
  transportFactory?: DaemonTransportFactory;
  webSocketFactory?: WebSocketFactory;
  logger?: Logger;
  trace?: DaemonClientTrace;
  createPluginClientBundleStore?: (serverId: string) => PluginClientBundleStore;
}

type Outbound<T extends SessionOutboundMessage["type"]> = Extract<
  SessionOutboundMessage,
  { type: T }
>;

export interface FetchAgentsEntry {
  agent: AgentSnapshotPayload;
  project: ProjectPlacementPayload;
}
/** The old wire payload. The adapter never sends `sync`: every answer is a full snapshot. */
export type FetchAgentsPayload = Outbound<"fetch_agents_response">["payload"];
export interface FetchAgentsOptions {
  scope?: string;
  filter?: {
    includeArchived?: boolean;
    archived?: boolean;
    workspaceId?: string;
    [key: string]: unknown;
  };
  includeBackground?: boolean;
  sort?: unknown;
  page?: { limit?: number; cursor?: string };
  sync?: unknown;
  subscribe?: { subscriptionId?: string };
  signal?: AbortSignal;
  requestId?: string;
  timeout?: number;
  [key: string]: unknown;
}
/** No `timelines` freshness answer: the projector always replays from the daemon. */
type TimelineSubscriptionPayload = Outbound<"agent.timeline.set_subscription.response">["payload"];
type WorkspaceSetupSubscribePayload = Outbound<"workspace.setup.subscribe.response">["payload"];
type WorkspaceSetupStatusPayload = Outbound<"workspace_setup_status_response">["payload"];
export type FetchWorkspacesPayload = Outbound<"fetch_workspaces_response">["payload"];
export interface FetchWorkspacesOptions {
  filter?: { includeBackground?: boolean; [key: string]: unknown };
  includeBackground?: boolean;
  sort?: unknown;
  page?: { limit?: number; cursor?: string };
  sync?: unknown;
  subscribe?: unknown;
  signal?: AbortSignal;
  requestId?: string;
  [key: string]: unknown;
}
export interface FetchAgentResult {
  agent: AgentSnapshotPayload;
  project: ProjectPlacementPayload | null;
}
export interface FetchAgentOptions {
  agentId: string;
  requestId?: string;
  timeout?: number;
}
export interface FetchAgentTimelineOptions {
  wholeTurns?: boolean;
  direction?: "tail" | "before" | "after";
  cursor?: { epoch: string; seq: number };
  limit?: number;
  projection?: "projected" | "canonical";
  mergeWindow?: boolean;
  requestId?: string;
  timeout?: number;
}
export type FetchAgentTimelinePayload = Outbound<"fetch_agent_timeline_response">["payload"];
export interface AgentMessageReceipt {
  deliveryStatus?: "queued";
  activeTurnBehavior?: string;
  guidance?: string;
}
export interface SendMessageOptions {
  sourceAgentId?: string;
  messageId?: string;
  activeTurnBehavior?: string;
  images?: Array<{ data: string; mimeType: string }>;
  attachments?: unknown[];
  [key: string]: unknown;
}
export type WorkspaceCreatePayload = Outbound<"workspace.create.response">["payload"];
export interface WaitForFinishResult {
  status: "idle" | "error" | "permission" | "timeout";
  final: AgentSnapshotPayload | null;
  error: string | null;
  lastMessage: string | null;
}
export type TerminalStreamEvent = { terminalId: string; subscriptionId: string } & (
  | { type: "output"; data: Uint8Array }
  | {
      type: "replay";
      replay:
        | { type: "begin"; rows?: number; cols?: number }
        | { type: "data"; data: Uint8Array }
        | { type: "end" };
    }
);
export type TerminalInputMessage =
  | { type: "input"; data: string }
  | { type: "resize"; rows: number; cols: number; intent?: "claim" | "update" }
  | { type: "mouse"; row: number; col: number; button: number; action: "down" | "up" | "move" };
// The app imports these names; the adapter has no implementation behind them,
// so they keep the old client's shapes.
export type {
  CreateAgentRequestOptions,
  CreateWorkspaceRequestOptions,
  FileReadResult,
  AgentForkContextOptions,
  AgentTimelinePromptIndexPayload,
  AgentTimelineSearchPayload,
  CreatePaseoWorktreeInput,
  CreateScheduleOptions,
  FetchAgentHistoryEntry,
  FetchAgentHistoryOptions,
  FetchAgentHistoryPageInfo,
  FetchRecentProviderSessionEntry,
  UpdateScheduleOptions,
  WorkspaceLabelListPayload,
} from "./old-client";

export type DaemonEvent =
  | { type: "agent_update"; agentId: string; payload: Outbound<"agent_update">["payload"] }
  | {
      type: "workspace_update";
      workspaceId: string;
      payload: Outbound<"workspace_update">["payload"];
    }
  | {
      type: "agent_stream";
      agentId: string;
      event: StreamMessage["payload"]["event"];
      timestamp: string;
      seq?: number;
      epoch?: string;
    }
  | { type: "status"; payload: { status: string } & Record<string, unknown> }
  | { type: "agent_permission_request"; agentId: string; request: AgentPermissionRequest }
  | {
      type: "agent_permission_resolved";
      agentId: string;
      requestId: string;
      resolution: AgentPermissionResponse;
    }
  | { type: "error"; message: string };
export type DaemonEventHandler = (event: DaemonEvent) => void;

/** A blocked agent is mid-turn, waiting on a permission. */
function isTurnActive(agent: Agent): boolean {
  return agent.status === "running" || agent.status === "blocked";
}

/**
 * Exact mode (the base picker) lists each ref on its own, a local `main` apart from a remote
 * `origin/main`, newest first, named as `workspace.set_base` takes them and `git.status`
 * reports `base`, so the picker's selection matches the current base.
 */
function exactRefSuggestions(b: GitBranches, options: { query?: string; limit?: number }) {
  const dates = b.dates ?? {};
  const query = options.query?.trim().toLowerCase() ?? "";
  const refs = [
    ...b.local.map((name) => ({ name, hasLocal: true, hasRemote: false })),
    ...b.remote
      .filter((ref) => !ref.endsWith("/HEAD"))
      .map((name) => ({ name, hasLocal: false, hasRemote: true })),
  ]
    .filter((r) => r.name.toLowerCase().includes(query))
    .sort((x, y) => (dates[y.name] ?? 0) - (dates[x.name] ?? 0))
    .slice(0, options.limit ?? 50);
  return {
    branches: refs.map((r) => r.name),
    branchDetails: refs.map((r) => ({
      name: r.name,
      hasLocal: r.hasLocal,
      hasRemote: r.hasRemote,
      committerDate: Math.floor((dates[r.name] ?? 0) / 1000),
    })),
    error: null,
  };
}

/** `features?.usageSources` gates usage reports; set while the host advertises `usage`. */
export function supportsUsageReports(features: ServerInfoStatusPayload["features"]): boolean {
  return features?.usageSources === true || features?.providerUsageList === true;
}

// ---------------------------------------------------------------- routing

/** Set by createHostChannelTransport: a client for another cluster member shares the origin's socket. */
export interface RouteMarker {
  origin: DaemonClient;
  host: string;
}
export const ROUTE = Symbol.for("paseo.app-adapter.route");

interface Message {
  type: string;
  payload?: unknown;
}

function finishStatus(status: string): WaitForFinishResult["status"] {
  if (status === "error") return "error";
  if (status === "blocked") return "permission";
  return status === "running" || status === "starting" ? "timeout" : "idle";
}

/** The row a mirror change is about: the new one for an upsert, the old one for a remove. */
function changedItem<T>(change: CollectionChange<T>): T | undefined {
  if (change.kind === "upsert") return change.item;
  return change.kind === "remove" ? change.prev : undefined;
}

function skillsState(notInstalled: boolean, opCount: number): AgentSkillsStatus["state"] {
  if (notInstalled) return "not-installed";
  return opCount > 0 ? "drift" : "up-to-date";
}

function fileKind(isText: boolean, mime: string): "text" | "image" | "binary" {
  if (isText) return "text";
  return mime.startsWith("image/") ? "image" : "binary";
}

const IMAGE_MIME: Record<string, string> = {
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  webp: "image/webp",
  bmp: "image/bmp",
  ico: "image/x-icon",
  svg: "image/svg+xml",
};

function imageMime(path: string): string | undefined {
  return IMAGE_MIME[path.slice(path.lastIndexOf(".") + 1).toLowerCase()];
}

/** `file.write` takes at most 5 MiB; larger writes go through `file.upload`. */
const FILE_WRITE_MAX = 5 * 1024 * 1024;
const UPLOAD_CHUNK = 256 * 1024;

const CLONE_TIMEOUT_MS = 5 * 60 * 1000;

/** `owner/repo` becomes a GitHub URL; a URL or scp-style address passes through. */
function cloneUrl(repo: string, protocol: "https" | "ssh" | undefined): string {
  if (/^[\w.-]+\/[\w.-]+$/.test(repo)) {
    const path = repo.replace(/\.git$/, "");
    return protocol === "ssh" ? `git@github.com:${path}.git` : `https://github.com/${path}.git`;
  }
  return repo;
}

function repoName(repo: string): string {
  return (
    repo
      .replace(/[\\/]+$/, "")
      .split(/[/:]/)
      .pop()
      ?.replace(/\.git$/, "") ?? repo
  );
}

const PAGE_INFO = { nextCursor: null, prevCursor: null, hasMore: false };
/** The attention kinds that marking read clears. */
const AGENT_READ_CLEARS: AttentionKind[] = ["agent_finished", "agent_error"];
const READ_CLEARS = new Set<AttentionKind>([...AGENT_READ_CLEARS, "terminal_waiting"]);

function tokenFrom(config: DaemonClientConfig): string | undefined {
  if (config.password) return config.password;
  const header = config.authHeader;
  if (header?.toLowerCase().startsWith("bearer ")) return header.slice(7).trim();
  return undefined;
}

function normalizePath(p: string): string {
  return p.length > 1 ? p.replace(/[\\/]+$/, "") : p;
}

/** `p` or, after `ms`, undefined; the timer is cleared when `p` settles first. */
function withDeadline<T>(p: Promise<T>, ms: number): Promise<T | undefined> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<undefined>((resolve) => {
    timer = setTimeout(() => resolve(undefined), Math.max(0, ms));
  });
  return Promise.race([p, timeout]).finally(() => clearTimeout(timer));
}

function isAbsolutePath(p: string): boolean {
  return p.startsWith("/") || /^[A-Za-z]:[\\/]/.test(p);
}

/** `p` with `\\` as `/`, `.`/`..`/empty segments folded and no trailing slash. */
function lexicalPath(p: string): string {
  const parts = p.replace(/\\/g, "/").split("/");
  const out: string[] = [];
  for (const [i, part] of parts.entries()) {
    if (part === "..") {
      if (out.length > 1) out.pop();
    } else if (part !== "." && (part !== "" || i === 0)) out.push(part);
  }
  return out.length === 1 && out[0] === "" ? "/" : out.join("/");
}

/** The non-archived workspace with the longest root that contains `abs` (already lexical). */
function deepestWorkspace(list: Iterable<Workspace>, abs: string): Workspace | undefined {
  let best: Workspace | undefined;
  let bestLen = -1;
  for (const ws of list) {
    if (ws.archived) continue;
    const root = lexicalPath(ws.path);
    const inside = abs === root || abs.startsWith(root === "/" ? "/" : `${root}/`);
    if (inside && root.length > bestLen) {
      best = ws;
      bestLen = root.length;
    }
  }
  return best;
}

function decodeBase64(b64: string): Uint8Array {
  if (typeof atob === "function") {
    const s = atob(b64);
    const out = new Uint8Array(s.length);
    for (let i = 0; i < s.length; i++) out[i] = s.charCodeAt(i);
    return out;
  }
  return new Uint8Array(Buffer.from(b64, "base64"));
}

/** Commits shared with the base that the commits list shows, as the old daemon did. */
const BASE_COMMIT_LIMIT = 10;
/** `git.commit.diff` results kept; they carry patches. */
const COMMIT_DIFF_CACHE = 50;

/** `fn` over `items`, at most `limit` at a time, results in order. */
async function mapLimit<T, R>(
  items: T[],
  limit: number,
  fn: (item: T) => Promise<R>,
): Promise<R[]> {
  const out: R[] = [];
  let next = 0;
  const worker = async () => {
    while (next < items.length) {
      const i = next++;
      out[i] = await fn(items[i]);
    }
  };
  await Promise.all(Array.from({ length: Math.min(limit, items.length) }, worker));
  return out;
}

/** The answers of a question form (`allow` with `updatedInput.answers`), if `response` is one. */
function formAnswers(response: AgentPermissionResponse): Record<string, unknown> | null {
  if (response.behavior !== "allow") return null;
  const answers = (response.updatedInput as { answers?: unknown } | undefined)?.answers;
  return answers && typeof answers === "object" && !Array.isArray(answers)
    ? (answers as Record<string, unknown>)
    : null;
}

/** The app's `restore` option (`SubscribeTerminalRequest["restore"]`), loosely read. */
function readTerminalRestore(value: unknown): {
  mode?: string;
  size?: { rows: number; cols: number };
} {
  if (!value || typeof value !== "object") return {};
  const r = value as { mode?: unknown; size?: { rows?: unknown; cols?: unknown } };
  const rows = r.size?.rows;
  const cols = r.size?.cols;
  return {
    mode: typeof r.mode === "string" ? r.mode : undefined,
    size:
      typeof rows === "number" && typeof cols === "number" && rows > 0 && cols > 0
        ? { rows, cols }
        : undefined,
  };
}

function isCode(error: unknown, ...codes: string[]): boolean {
  return error instanceof DaemonRpcError && codes.includes(error.code);
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

interface DictationSession {
  chain: Promise<{ session: string; channel: number }>;
}

let nextRequestId = 0;

class AdapterDaemonClient {
  private readonly logger: Logger;
  /** The socket. Shared with the origin client when this one is routed to another host. */
  private readonly conn: Connection;
  /** Cluster member this client talks to through the origin; undefined for the origin itself. */
  private readonly host: string | undefined;
  private readonly ownsConnection: boolean;
  private serverInfo: ServerInfoStatusPayload | null = null;
  private hostInfo: HostInfoResult | null = null;
  private serverInfoLoad: Promise<void> | null = null;
  private disposed = false;
  /** The host's home directory, learned from `fs.suggest` for `~` paths; "" when unknown. */
  private homeDir: string | null = null;
  /** `client` for `terminal.resize`: stable for this client's life. */
  private readonly terminalClientId = `app-${Math.random().toString(36).slice(2, 12)}`;
  private readonly detach: (() => void)[] = [];

  private readonly projects: Collection<Project>;
  private readonly workspaces: Collection<Workspace>;
  private readonly agents: Collection<Agent>;
  private readonly attention: Collection<Attention>;
  private readonly terminals: Collection<Terminal>;
  private readonly setups: Collection<SetupSummary>;
  private readonly projectors = new Map<string, TimelineProjector>();
  /** Pending permissions by agent id, then request id, from `agent.permissions`. */
  private permissions = new Map<string, Map<string, PendingPermission>>();
  /** The `agent.permissions` refetch in flight, and whether another is wanted after it. */
  private permissionsLoad: Promise<void> | null = null;
  private permissionsDirty = false;

  private readonly eventHandlers = new Set<DaemonEventHandler>();
  private readonly rawHandlers = new Set<(message: SessionOutboundMessage) => void>();
  private readonly typedHandlers = new Map<
    string,
    Set<(message: SessionOutboundMessage) => void>
  >();
  /** `agent.options.list` per agent with the `set_option` capability; see loadAgentOptions. */
  private readonly agentOptions = new Map<string, AgentOption[]>();
  /**
   * When each agent's turn in progress began, from its status turning `running` (the daemon
   * sets it with the prompt's user item). Used while no timeline projector knows the prompt.
   */
  private readonly turnStarts = new Map<string, number>();
  private readonly agentOptionsLoading = new Set<string>();
  /** Stops for everything this client holds open, so `close()` ends them on a shared connection. */
  private readonly live = new Set<() => void>();
  private readonly eventFeeds = new Set<OwnedController<unknown>>();
  private readonly agentFeeds = new Set<{
    ctl: OwnedController<FetchAgentsPayload>;
    includeArchived: boolean;
  }>();
  private readonly workspaceFeeds = new Set<OwnedController<FetchWorkspacesPayload>>();
  private readonly timelineFeeds = new Set<{
    ctl: OwnedController<unknown>;
    agentIds: Set<string>;
  }>();
  private readonly lastWorkspaceJson = new Map<string, string>();
  private readonly dictation = new Map<string, DictationSession>();
  private providerLoad: Promise<ProviderInfo[]> | null = null;
  private providerList: ProviderInfo[] | null = null;
  private providersFetchedAt: string | null = null;
  private scriptWatch: { users: number; stop: () => void } | null = null;
  /** `git.commit.diff` results by workspace and sha, oldest first; see commitDiff. */
  private readonly commitDiffs = new Map<string, Promise<{ files: GitDiffFile[] }>>();

  constructor(config: DaemonClientConfig) {
    this.logger = config.logger ?? {
      debug: () => {},
      info: () => {},
      warn: (obj, msg) => console.warn(msg, obj),
      error: (obj, msg) => console.error(msg, obj),
    };
    const route = (config.transportFactory as { [ROUTE]?: RouteMarker } | undefined)?.[ROUTE];
    if (route) {
      this.conn = route.origin.conn;
      this.host = route.host;
      this.ownsConnection = false;
    } else {
      this.conn = new Connection({
        url: config.url,
        transportFactory:
          config.transportFactory ??
          createWebSocketTransportFactory(config.webSocketFactory ?? defaultWebSocketFactory),
        token: tokenFrom(config),
        credential: config.localCredential,
        clientName: config.clientId,
        connectTimeoutMs: config.connectTimeoutMs,
        reconnect: config.reconnect,
        liveness: config.livenessHeartbeat === false ? false : undefined,
      });
      this.host = undefined;
      this.ownsConnection = true;
    }
    this.projects = new Collection(this.conn, "projects", this.host);
    this.workspaces = new Collection(this.conn, "workspaces", this.host);
    this.agents = new Collection(this.conn, "agents", this.host);
    this.attention = new Collection(this.conn, "attention", this.host);
    this.terminals = new Collection(this.conn, "terminals", this.host);
    this.setups = new Collection(this.conn, "workspace.setups", this.host);

    this.detach.push(
      this.conn.onWelcome((welcome) => {
        this.serverInfoLoad = this.refreshServerInfo(welcome);
      }),
      this.agents.onChange((change) => this.onAgentsChange(change)),
      this.workspaces.onChange((change) => this.onWorkspacesChange(change)),
      this.attention.onChange((change) => this.onAttentionChange(change)),
      this.terminals.onChange((change) => {
        if (change.kind === "reset") return;
        const item = change.kind === "upsert" ? change.item : change.prev;
        if (item) this.reemitWorkspace(item.workspace_id);
      }),
      this.setups.onChange((change) => {
        if (change.kind === "reset") return;
        this.reemitWorkspace(change.kind === "upsert" ? change.item.id : change.id);
      }),
    );
  }

  // ---------------------------------------------------------------- lifecycle

  /** `createOwned`, tracked so `close()` releases it. */
  private own<T>(onRelease: () => void | Promise<void>, signal?: AbortSignal): OwnedController<T> {
    const stop = () => void ctl.subscription.release();
    const ctl = createOwned<T>(() => {
      this.live.delete(stop);
      return onRelease();
    }, signal);
    this.live.add(stop);
    return ctl;
  }

  async connect(): Promise<void> {
    await this.conn.connect();
    // A routed client joins an origin that is already welcomed, so no welcome event arrives.
    if (!this.serverInfoLoad && this.conn.welcome)
      this.serverInfoLoad = this.refreshServerInfo(this.conn.welcome);
    await this.serverInfoLoad;
  }

  async close(): Promise<void> {
    if (this.disposed) return;
    this.disposed = true;
    for (const stop of Array.from(this.live)) stop();
    for (const d of this.detach) d();
    for (const p of this.projectors.values()) p.dispose();
    this.projectors.clear();
    if (this.ownsConnection) this.conn.close();
  }

  ensureConnected(_options?: { verify?: boolean }): void {
    this.conn.ensureConnected();
  }

  setReconnectEnabled(enabled: boolean): void {
    if (this.ownsConnection) this.conn.setReconnect(enabled);
  }

  getConnectionState(): ConnectionState {
    return this.conn.getState();
  }

  subscribeConnectionStatus(listener: (status: ConnectionState) => void): () => void {
    listener(this.conn.getState());
    return this.conn.onState(listener);
  }

  get isConnected(): boolean {
    return this.conn.getState().status === "connected";
  }

  get isConnecting(): boolean {
    return this.conn.getState().status === "connecting";
  }

  get lastError(): string | null {
    return this.conn.lastError;
  }

  get authFailureReason(): DaemonAuthFailureReason | null {
    return this.conn.authFailure?.reason ?? null;
  }

  get supportsDrain(): boolean {
    return false;
  }

  getLastServerInfoMessage(): ServerInfoStatusPayload | null {
    return this.serverInfo;
  }

  measureLatency(params?: { timeoutMs?: number }): Promise<number> {
    return this.conn.measure(params?.timeoutMs ?? 5_000);
  }

  getLastLivenessRttMs(): number | null {
    return this.conn.lastRttMs;
  }

  supportsBackgroundWorkspaces(): boolean {
    return false;
  }

  /** Map the Rust host's identity and capabilities onto the old server_info status. */
  private async refreshServerInfo(welcome: Welcome): Promise<void> {
    try {
      this.hostInfo = await this.call<HostInfoResult>("host.info", {});
    } catch (error) {
      if (!this.host) {
        // After a failover the welcome names the fallback member, not this client's host,
        // so keep what `host.info` said before.
        this.hostInfo = this.hostInfo ?? {
          id: welcome.host,
          name: welcome.host,
          version: welcome.version,
          protocol: welcome.protocol,
          capabilities: welcome.capabilities,
          cluster: welcome.cluster,
        };
      } else {
        this.logger.warn({ err: error }, "host.info failed for routed host");
        return;
      }
    }
    const info = this.hostInfo;
    const dictation = info.capabilities.includes("dictation");
    this.serverInfo = {
      status: "server_info",
      protocolVersion: info.protocol,
      serverId: info.id,
      hostname: info.name,
      version: info.version,
      capabilities: {
        voice: {
          dictation: {
            enabled: dictation,
            reason: dictation ? "" : "No dictation key is set on this host",
          },
          voice: { enabled: false, reason: "Voice mode is not supported by this host" },
        },
      },
      features: {
        connectedHosts: true,
        diffSubscription: true,
        // "All changes" (merge-base vs worktree); see diffParams.
        checkoutDiffAll: true,
        terminalCollection: true,
        // observeTerminal honours `restore` (see there). Without this flag the pane
        // refuses to attach.
        "terminal-restore-modes": true,
        // Project ids are stable and `project.open` registers a folder (addProject).
        projectAdd: true,
        stableProjectIdentity: true,
        // project.create; see createProjectDirectory.
        projectCreateDirectory: true,
        // git.log / git.commit.diff; see listCheckoutCommits.
        commitsList: true,
        commitBaseClassification: true,
        // Expanded entries only (no snapshotHash); see getProvidersSnapshot.
        providersSnapshot: true,
        // vt100's formatted replay carries the input modes (DECCKM, bracketed paste, mouse).
        "terminal-input-mode-replay": true,
        // terminal.resize takes intent claim/update and a client id; see sendTerminalInput.
        "terminal-size-ownership": true,
        // file.write / fs.file / fs.entry.*; see writeFile and observeFile.
        workspaceFileEditing: true,
        fileByteWrites: true,
        fsEntryOps: true,
        fsEntryDuplicate: true,
        // git.fetch / git.discard.
        checkoutRefresh: true,
        checkoutDiscardChanges: true,
        // project.remove / project.clone (a pasted URL or owner/repo; no repository search).
        projectRemove: true,
        projectGithubClone: true,
        // skill.list / skill.select / skill.uninstall.
        skillManagement: true,
        // Rust-only surfaces the app gates on: notify.* (ntfy instead of Expo push) and
        // project.trust* with `project_untrusted` attention; see getNotifyConfig, trustProject.
        ntfyNotifications: true,
        projectTrust: true,
        // daemon.status formatted as text; see collectDiagnostics.
        daemonDiagnostics: true,
        // workspace.set_base; see setWorkspaceBaseBranch.
        workspaceBaseBranch: true,
        // workspace.setups / workspace.setup / workspace.setup.run; see observeWorkspaceSetup.
        workspaceSetupObservation: true,
        workspaceSetupRun: true,
        // usage.list; see listUsageReports.
        ...(this.hostHasUsage() ? { usageSources: true } : {}),
      },
    } as ServerInfoStatusPayload;
    this.dispatch({ type: "status", payload: this.serverInfo });
    // Agent snapshots list their provider's modes; re-send them once known.
    if (!this.providerList) {
      this.loadProviders().then(
        () => {
          for (const agent of this.agents.items.values()) this.emitAgentUpsert(agent);
          return undefined;
        },
        (error) => this.logger.debug({ err: error }, "provider.list failed"),
      );
    }
  }

  // ---------------------------------------------------------------- events

  on<T extends SessionOutboundMessage["type"]>(
    type: T,
    handler: (message: Outbound<T>) => void,
  ): () => void;
  on(handler: DaemonEventHandler): () => void;
  on(arg1: string | DaemonEventHandler, arg2?: (message: never) => void): () => void {
    if (typeof arg1 === "function") return this.subscribe(arg1);
    const set = this.typedHandlers.get(arg1) ?? new Set();
    this.typedHandlers.set(arg1, set);
    const handler = (arg2 ?? (() => {})) as (message: SessionOutboundMessage) => void;
    set.add(handler);
    return () => set.delete(handler);
  }

  subscribe(handler: DaemonEventHandler): () => void {
    this.eventHandlers.add(handler);
    return () => this.eventHandlers.delete(handler);
  }

  subscribeRawMessages(handler: (message: SessionOutboundMessage) => void): () => void {
    this.rawHandlers.add(handler);
    return () => this.rawHandlers.delete(handler);
  }

  /**
   * The old daemon filtered pushed events per subscription. The adapter has no
   * server-side feed, so every observation sees every adapter-generated event
   * and the app's handlers filter by type, as they already do.
   */
  observeEvents(
    _events: unknown[],
    options?: { signal?: AbortSignal; notifications?: boolean },
  ): OwnedSubscription<{ requestId: string }> {
    const unwatch = this.watchScripts();
    const ctl = this.own<{ requestId: string }>(() => {
      this.eventFeeds.delete(ctl as OwnedController<unknown>);
      unwatch();
    }, options?.signal);
    this.eventFeeds.add(ctl as OwnedController<unknown>);
    ctl.snapshot({ requestId: this.requestId() });
    return ctl.subscription;
  }

  private dispatch(message: Message): void {
    const msg = message as SessionOutboundMessage;
    for (const h of Array.from(this.rawHandlers)) h(msg);
    for (const h of Array.from(this.typedHandlers.get(message.type) ?? [])) h(msg);
    for (const feed of Array.from(this.eventFeeds)) feed.update(msg);
    const event = this.toDaemonEvent(message);
    if (event) for (const h of Array.from(this.eventHandlers)) h(event);
  }

  private toDaemonEvent(message: Message): DaemonEvent | null {
    const p = message.payload as Record<string, unknown>;
    switch (message.type) {
      case "agent_update":
        return {
          type: "agent_update",
          agentId: p.kind === "upsert" ? (p.agent as AgentSnapshotPayload).id : String(p.agentId),
          payload: p as DaemonEvent & never,
        };
      case "workspace_update":
        return {
          type: "workspace_update",
          workspaceId:
            p.kind === "upsert" ? (p.workspace as WorkspaceDescriptorPayload).id : String(p.id),
          payload: p as never,
        };
      case "agent_stream":
        return {
          type: "agent_stream",
          ...(p as Omit<StreamMessage["payload"], never>),
        } as DaemonEvent;
      case "status":
        return { type: "status", payload: p as { status: string } };
      case "agent_permission_request":
        return {
          type: "agent_permission_request",
          agentId: String(p.agentId),
          request: p.request as AgentPermissionRequest,
        };
      case "agent_permission_resolved":
        return {
          type: "agent_permission_resolved",
          agentId: String(p.agentId),
          requestId: String(p.requestId),
          resolution: p.resolution as AgentPermissionResponse,
        };
      default:
        return null;
    }
  }

  // ---------------------------------------------------------------- plumbing

  private requestId(given?: string): string {
    return given ?? `adapter-req-${++nextRequestId}`;
  }

  private call<T>(method: string, params: unknown, timeoutMs?: number): Promise<T> {
    return this.conn.call<T>(method, params, { host: this.host, timeoutMs });
  }

  private projector(agentId: string): TimelineProjector {
    const existing = this.projectors.get(agentId);
    if (existing) return existing;
    const p: TimelineProjector = new TimelineProjector(
      agentId,
      this.conn,
      this.host,
      () => this.agents.items.get(agentId)?.provider ?? "unknown",
      {
        stream: (message) => this.onStream(message),
        permissionChanged: () => void this.refreshPermissions(),
        idle: (id) => {
          if (this.projectors.get(id) === p && !p.held) this.projectors.delete(id);
        },
      },
    );
    this.projectors.set(agentId, p);
    return p;
  }

  private onStream(message: StreamMessage): void {
    for (const feed of Array.from(this.timelineFeeds)) {
      if (feed.agentIds.has(message.payload.agentId)) feed.ctl.update(message);
    }
    this.dispatch(message);
  }

  /** The workspace id for an old cwd-keyed request. */
  private async workspaceIdFor(cwd: string): Promise<string> {
    const want = normalizePath(cwd);
    const find = (list: Iterable<Workspace>) => {
      for (const ws of list) if (normalizePath(ws.path) === want && !ws.archived) return ws;
      return undefined;
    };
    const hit = find(this.workspaces.items.values());
    if (hit) return hit.id;
    const listed = await this.call<Workspace[]>("workspace.list", {});
    const found = find(listed);
    if (!found) throw new DaemonRpcError("not_found", `No workspace at ${cwd}`);
    return found.id;
  }

  private async workspaceById(id: string): Promise<Workspace | undefined> {
    return (
      this.workspaces.items.get(id) ??
      (await this.call<Workspace>("workspace.get", { id }).catch(() => undefined))
    );
  }

  private async projectById(id: string): Promise<Project | undefined> {
    const hit = this.projects.items.get(id);
    if (hit) return hit;
    const list = await this.call<Project[]>("project.list", {}).catch(() => [] as Project[]);
    return list.find((p) => p.id === id);
  }

  // ---------------------------------------------------------------- agents

  private agentSnapshot(agent: Agent): AgentSnapshotPayload {
    const attention = [...this.attention.items.values()].find((a) => a.target === agent.id);
    const projector = this.projectors.get(agent.id);
    const pending = this.permissions.get(agent.id);
    return toAgentSnapshot(agent, {
      workspace: this.workspaces.items.get(agent.workspace_id),
      attention,
      pendingPermissions: pending ? Array.from(pending.values(), (p) => p.request) : [],
      // While a turn runs the app times it from `lastUserMessageAt`: send the turn's prompt time.
      lastUserMessageAt:
        (isTurnActive(agent)
          ? (projector?.turnStartedAt ?? this.turnStarts.get(agent.id))
          : undefined) ??
        projector?.lastUserMessageAt ??
        undefined,
      providerModes: this.providerList?.find((p) => p.id === agent.provider)?.modes,
      options: this.agentOptions.get(agent.id),
    });
  }

  private agentEntry(agent: Agent): FetchAgentsEntry {
    const ws = this.workspaces.items.get(agent.workspace_id);
    const project = ws ? this.projects.items.get(ws.project_id) : undefined;
    const placement = ws
      ? toPlacement(ws, project)
      : ({
          projectKey: agent.workspace_id,
          projectName: agent.workspace_id,
          checkout: {
            cwd: "",
            isGit: false,
            currentBranch: null,
            remoteUrl: null,
            worktreeRoot: null,
            isPaseoOwnedWorktree: false,
            mainRepoRoot: null,
          },
        } as ProjectPlacementPayload);
    return { agent: this.agentSnapshot(agent), project: placement };
  }

  private async acquireDirectory(): Promise<() => void> {
    const collections = [
      this.projects,
      this.workspaces,
      this.agents,
      this.attention,
      this.terminals,
      this.setups,
    ];
    const releases = collections.map((c) => c.acquire());
    const release = () => {
      for (const r of releases) r();
    };
    try {
      await Promise.all(collections.map((c) => c.whenSynced()));
    } catch (error) {
      release();
      throw error;
    }
    return release;
  }

  private agentsPayload(requestId: string, includeArchived: boolean): FetchAgentsPayload {
    const entries = [...this.agents.items.values()]
      .filter((a) => includeArchived || !a.archived)
      .sort((a, b) => b.updated_at - a.updated_at)
      .map((a) => this.agentEntry(a));
    return { requestId, entries, pageInfo: PAGE_INFO };
  }

  fetchAgents(
    options: FetchAgentsOptions & { subscribe: {} },
  ): Promise<FetchAgentsPayload & { subscription: OwnedSubscription<FetchAgentsPayload> }>;
  fetchAgents(options?: FetchAgentsOptions): Promise<FetchAgentsPayload>;
  async fetchAgents(
    options?: FetchAgentsOptions,
  ): Promise<FetchAgentsPayload & { subscription?: OwnedSubscription<FetchAgentsPayload> }> {
    if (options?.subscribe) {
      const subscription = this.observeAgents(options);
      return { ...(await subscription.ready), subscription };
    }
    const release = await this.acquireDirectory();
    try {
      return this.agentsPayload(this.requestId(options?.requestId), wantsArchived(options));
    } finally {
      release();
    }
  }

  observeAgents(options: FetchAgentsOptions = {}): OwnedSubscription<FetchAgentsPayload> {
    let release: (() => void) | null = null;
    const feed = {
      ctl: this.own<FetchAgentsPayload>(() => {
        this.agentFeeds.delete(feed);
        release?.();
      }, options.signal),
      includeArchived: wantsArchived(options),
    };
    this.acquireDirectory().then(
      (r) => {
        if (feed.ctl.released) return r();
        release = r;
        this.agentFeeds.add(feed);
        feed.ctl.snapshot(
          this.agentsPayload(this.requestId(options.requestId), feed.includeArchived),
        );
        return undefined;
      },
      (error) => feed.ctl.fail(error),
    );
    return feed.ctl.subscription;
  }

  private trackTurnStart(agent: Agent, prev: Agent | undefined): void {
    if (!isTurnActive(agent)) {
      this.turnStarts.delete(agent.id);
      // A turn that ended without a `turn_end` item (a crashed adapter) must not time the next.
      if (prev && isTurnActive(prev)) this.projectors.get(agent.id)?.endTurn();
    } else if (prev && !isTurnActive(prev)) this.turnStarts.set(agent.id, agent.updated_at);
  }

  private emitAgentUpsert(agent: Agent): void {
    const entry = this.agentEntry(agent);
    const message = {
      type: "agent_update",
      payload: { kind: "upsert", agent: entry.agent, project: entry.project },
    };
    for (const feed of this.agentFeeds) {
      if (agent.archived && !feed.includeArchived) {
        feed.ctl.update({ type: "agent_update", payload: { kind: "remove", agentId: agent.id } });
      } else feed.ctl.update(message);
    }
    this.dispatch(message);
  }

  private reemitAgent(agentId: string): void {
    const agent = this.agents.items.get(agentId);
    if (agent) this.emitAgentUpsert(agent);
  }

  private onAgentsChange(change: CollectionChange<Agent>): void {
    if (change.kind === "reset") {
      this.refreshPermissions();
      for (const agent of this.agents.items.values()) this.loadAgentOptions(agent);
      return;
    }
    if (change.kind === "upsert") {
      // Raising or answering a permission upserts the agent; refetch only when it may have changed.
      const { item, prev } = change;
      this.trackTurnStart(item, prev);
      this.loadAgentOptions(item);
      if (item.status === "blocked" || prev?.status === "blocked" || this.permissions.has(item.id))
        this.refreshPermissions();
      this.emitAgentUpsert(item);
      this.reemitWorkspace(item.workspace_id);
      return;
    }
    if (this.permissions.has(change.id)) this.refreshPermissions();
    this.agentOptions.delete(change.id);
    this.turnStarts.delete(change.id);
    const message = { type: "agent_update", payload: { kind: "remove", agentId: change.id } };
    for (const feed of this.agentFeeds) feed.ctl.update(message);
    this.dispatch(message);
    if (change.prev) this.reemitWorkspace(change.prev.workspace_id);
  }

  /**
   * Refetch `agent.permissions` (every agent in scope) and send
   * `agent_permission_request` / `agent_permission_resolved` for what changed.
   * Calls while one is in flight coalesce into one more fetch after it.
   */
  private refreshPermissions(): Promise<void> {
    if (this.disposed) return Promise.resolve();
    if (this.permissionsLoad) {
      this.permissionsDirty = true;
      return this.permissionsLoad;
    }
    const load = async () => {
      do {
        this.permissionsDirty = false;
        const rows = await this.call<PermissionRow[]>("agent.permissions", {});
        this.applyPermissions(rows);
      } while (this.permissionsDirty && !this.disposed);
    };
    this.permissionsLoad = load()
      .catch((error: unknown) => this.logger.debug({ err: error }, "agent.permissions failed"))
      .finally(() => {
        this.permissionsLoad = null;
      });
    return this.permissionsLoad;
  }

  private applyPermissions(rows: PermissionRow[]): void {
    const next = new Map<string, Map<string, PendingPermission>>();
    for (const row of rows) {
      const provider = this.agents.items.get(row.agent_id)?.provider ?? "unknown";
      // The open timeline built the request from the permission item, with its tool details.
      const projector = this.projectors.get(row.agent_id);
      const request =
        projector?.pending.get(row.request_id)?.request ??
        toPermissionRequest(
          {
            data: {
              request_id: row.request_id,
              title: row.title,
              options: row.options,
              ...(row.questions
                ? {
                    question: true,
                    detail: { type: "plain_text", label: row.title, questions: row.questions },
                  }
                : {}),
            },
          } as never,
          provider,
        );
      let byId = next.get(row.agent_id);
      if (!byId) next.set(row.agent_id, (byId = new Map()));
      byId.set(row.request_id, { request, options: row.options });
    }
    const prev = this.permissions;
    this.permissions = next;
    const touched = new Set<string>();
    for (const [agentId, byId] of next) {
      for (const [requestId, pending] of byId) {
        if (prev.get(agentId)?.has(requestId)) continue;
        touched.add(agentId);
        this.dispatch({
          type: "agent_permission_request",
          payload: { agentId, request: pending.request },
        });
      }
    }
    for (const [agentId, byId] of prev) {
      for (const requestId of byId.keys()) {
        if (next.get(agentId)?.has(requestId)) continue;
        touched.add(agentId);
        // The list does not say how it was answered; the app only drops the request.
        this.dispatch({
          type: "agent_permission_resolved",
          payload: { agentId, requestId, resolution: { behavior: "allow" } },
        });
      }
    }
    for (const agentId of touched) this.reemitAgent(agentId);
  }

  async fetchAgent(
    input: FetchAgentOptions | string,
    legacy?: { requestId?: string } | string,
  ): Promise<FetchAgentResult | null> {
    void legacy;
    const agentId = typeof input === "string" ? input : input.agentId;
    let agent: Agent;
    try {
      agent =
        this.agents.items.get(agentId) ?? (await this.call<Agent>("agent.get", { id: agentId }));
    } catch (error) {
      if (isCode(error, "not_found")) return null;
      throw error;
    }
    if (!this.workspaces.items.has(agent.workspace_id)) {
      const ws = await this.workspaceById(agent.workspace_id);
      if (ws) {
        const project = await this.projectById(ws.project_id);
        return {
          agent: toAgentSnapshot(agent, { workspace: ws }),
          project: toPlacement(ws, project),
        };
      }
    }
    return this.agentEntry(agent);
  }

  async createAgent(options: CreateAgentRequestOptions): Promise<AgentSnapshotPayload> {
    const workspaceId =
      options.workspaceId ?? (await this.workspaceIdFor(options.cwd ?? options.config?.cwd ?? ""));
    const provider = options.provider ?? options.config?.provider;
    if (!provider) throw new DaemonRpcError("bad_request", "createAgent needs a provider");
    const params: Record<string, unknown> = { workspace_id: workspaceId, provider };
    const prompt = options.initialPrompt;
    if (prompt) params.prompt = prompt;
    const { model, thinking, mode, title } = createAgentSettings(options);
    Object.assign(params, await this.agentModelParams(provider, model, thinking));
    if (mode) params.mode = mode;
    if (title) params.title = title;
    // The daemon reads the idempotency key from the params, not the envelope.
    if (options.idempotencyKey) params.op = options.idempotencyKey;
    const agent = await this.conn.call<Agent>("agent.create", params, { host: this.host });
    const snapshot = this.agentSnapshot(agent);
    creationProgress(
      "agent",
      options.idempotencyKey ?? agent.id,
      options.onEvent,
    )("completed", {
      workspaceId,
      agentId: agent.id,
      agent: snapshot,
    });
    return snapshot;
  }

  /** The `model` and `options.thought_level` params of `agent.create`. */
  private async agentModelParams(
    provider: string,
    model: string | undefined,
    thinking: string | undefined,
  ): Promise<{ model?: string; options?: { thought_level: string } }> {
    const params: { model?: string; options?: { thought_level: string } } = {};
    if (model) params.model = agentModelId(await this.providerModels(provider), model, thinking);
    // A `model[effort]` id carries the effort; otherwise it is the session's thinking option.
    if (thinking && (!model || !splitEffort(String(params.model)).effort)) {
      params.options = { thought_level: thinking };
    }
    return params;
  }

  async sendAgentMessage(
    agentId: string,
    text: string,
    options: SendMessageOptions = {},
  ): Promise<AgentMessageReceipt> {
    const images = (options.images ?? []).map((i) => ({ mime: i.mimeType, base64: i.data }));
    // The app's client message id makes a retry after a reconnect a no-op.
    const op = options.messageId;
    await this.call("agent.prompt", { id: agentId, text, images, ...(op ? { op } : {}) });
    return {};
  }

  async sendMessage(
    agentId: string,
    text: string,
    options?: SendMessageOptions,
  ): Promise<AgentMessageReceipt> {
    return this.sendAgentMessage(agentId, text, options);
  }

  async cancelAgent(agentId: string): Promise<void> {
    await this.call("agent.cancel", { id: agentId });
  }

  async archiveAgent(agentId: string): Promise<{ archivedAt: string }> {
    const agent = await this.call<Agent>("agent.archive", { id: agentId });
    return { archivedAt: iso(agent?.updated_at ?? Date.now()) };
  }

  async unarchiveAgent(agentId: string): Promise<void> {
    await this.call("agent.unarchive", { id: agentId });
  }

  /** Unarchives an archived agent (`agent.unarchive`); a live one is only read (`agent.get`). */
  async refreshAgent(agentId: string, requestId?: string) {
    const agent =
      this.agents.items.get(agentId) ?? (await this.call<Agent>("agent.get", { id: agentId }));
    if (agent.archived) await this.call("agent.unarchive", { id: agentId });
    return {
      status: "agent_refreshed" as const,
      agentId,
      requestId: this.requestId(requestId),
    };
  }

  /** Renames the agent (`agent.rename`). The Rust daemon has no labels; they are dropped. */
  async updateAgent(
    agentId: string,
    updates: { name?: string; labels?: Record<string, string> },
  ): Promise<void> {
    if (updates.name !== undefined)
      await this.call("agent.rename", { id: agentId, title: updates.name });
  }

  async deleteAgent(agentId: string): Promise<void> {
    await this.call("agent.delete", { id: agentId });
  }

  /** Archives each agent and removes each terminal; the result lists what succeeded. */
  async closeItems(
    input: { agentIds?: string[]; terminalIds?: string[] },
    requestId?: string,
  ): Promise<Outbound<"close_items_response">["payload"]> {
    const [agents, terminals] = await Promise.all([
      Promise.allSettled((input.agentIds ?? []).map((id) => this.archiveAgent(id))),
      Promise.allSettled(
        (input.terminalIds ?? []).map((id) => this.call("terminal.remove", { id })),
      ),
    ]);
    return {
      agents: agents.flatMap((r, i) =>
        r.status === "fulfilled"
          ? [{ agentId: (input.agentIds ?? [])[i], archivedAt: r.value.archivedAt }]
          : [],
      ),
      terminals: terminals.map((r, i) => ({
        terminalId: (input.terminalIds ?? [])[i],
        success: r.status === "fulfilled",
      })),
      requestId: this.requestId(requestId),
    };
  }

  /**
   * The agent history screen: every agent, archived included, from the `agents` topic, newest
   * first. `search` matches title, workspace, branch and project name. One page.
   */
  async fetchAgentHistory(
    options?: FetchAgentHistoryOptions,
  ): Promise<Outbound<"fetch_agent_history_response">["payload"]> {
    const release = await this.acquireDirectory();
    try {
      const needle = options?.search?.trim().toLowerCase() ?? "";
      const entries = [...this.agents.items.values()]
        .sort((a, b) => b.updated_at - a.updated_at)
        .map((a) => this.agentEntry(a))
        .filter(
          (e) =>
            !needle ||
            [
              e.agent.title,
              e.project.projectName,
              e.project.checkout.currentBranch,
              this.workspaces.items.get(e.agent.workspaceId ?? "")?.title,
            ].some((s) => s?.toLowerCase().includes(needle)),
        );
      return { requestId: this.requestId(options?.requestId), entries, pageInfo: PAGE_INFO };
    } finally {
      release();
    }
  }

  async setAgentMode(agentId: string, modeId: string): Promise<null> {
    await this.call("agent.set_mode", { id: agentId, mode: modeId });
    return null;
  }

  /** A model listed as `model[effort]` variants keeps the agent's effort when it has one. */
  async setAgentModel(agentId: string, modelId: string | null): Promise<void> {
    if (modelId === null) return;
    const agent = this.agents.items.get(agentId);
    const models = agent ? await this.providerModels(agent.provider) : [];
    const effort = agent?.model ? splitEffort(agent.model).effort : null;
    await this.call("agent.set_model", {
      id: agentId,
      model: agentModelId(models, modelId, effort),
    });
  }

  private async providerModels(provider: string): Promise<ProviderInfo["models"]> {
    try {
      return (await this.loadProviders()).find((p) => p.id === provider)?.models ?? [];
    } catch {
      return [];
    }
  }

  /**
   * Fetch an agent's session options once it has the `set_option` capability, then re-send the
   * agent with them as `controls`/`options`. A failed fetch leaves the agent without controls.
   */
  private loadAgentOptions(agent: Agent): void {
    if (!agent.capabilities.includes("set_option")) return;
    if (this.agentOptions.has(agent.id) || this.agentOptionsLoading.has(agent.id)) return;
    void this.refreshAgentOptions(agent.id);
  }

  private async refreshAgentOptions(agentId: string): Promise<void> {
    this.agentOptionsLoading.add(agentId);
    try {
      const { options } = await this.call<{ options: AgentOption[] }>("agent.options.list", {
        id: agentId,
      });
      this.agentOptions.set(agentId, options);
      this.reemitAgent(agentId);
    } catch (error) {
      this.logger.debug({ err: error, agentId }, "agent.options.list failed");
    } finally {
      this.agentOptionsLoading.delete(agentId);
    }
  }

  /** Each key is an `agent.set_option`. ACP options have no reset, so `null` is unsupported. */
  async setAgentOptions(agentId: string, patch: Record<string, unknown>): Promise<null> {
    for (const [key, value] of Object.entries(patch)) {
      if (value === null) throw notSupported("Resetting an agent option");
      await this.call("agent.set_option", { id: agentId, key, value });
    }
    await this.refreshAgentOptions(agentId);
    return null;
  }

  /** The thinking level is the session option in the `thought_level` category. */
  async setAgentThinkingOption(agentId: string, thinkingOptionId: string | null): Promise<null> {
    if (thinkingOptionId === null) throw notSupported("Resetting the thinking option");
    // codex-acp: the effort is part of the model id, `model[effort]`.
    const current = this.agents.items.get(agentId)?.model;
    if (current && splitEffort(current).effort) {
      const model = `${splitEffort(current).model}[${thinkingOptionId}]`;
      await this.call("agent.set_model", { id: agentId, model });
      return null;
    }
    await this.call("agent.set_option", {
      id: agentId,
      key: "thought_level",
      value: thinkingOptionId,
    });
    await this.refreshAgentOptions(agentId);
    return null;
  }

  async respondToPermission(
    agentId: string,
    requestId: string,
    response: AgentPermissionResponse,
    timeoutMs?: number,
  ): Promise<void> {
    const answers = formAnswers(response);
    if (answers) {
      // A question form's answers: the daemon builds the elicitation reply from them.
      const pending =
        this.permissions.get(agentId)?.get(requestId) ??
        this.projectors.get(agentId)?.pending.get(requestId);
      const keyed = questionAnswers(pending?.request, answers);
      if (Object.keys(keyed).length === 0) {
        throw new DaemonRpcError("bad_request", `No answers for question ${requestId}`);
      }
      await this.call(
        "agent.permission.respond",
        {
          id: agentId,
          request_id: requestId,
          option_id: "submit",
          answers: keyed,
        },
        timeoutMs,
      );
      return;
    }
    const optionFor = () => {
      const pending = this.permissions.get(agentId)?.get(requestId);
      if (pending) return pickPermissionOption(pending.options, response as never);
      return this.projectors.get(agentId)?.optionFor(requestId, response as never) ?? null;
    };
    let optionId = optionFor();
    if (optionId === null) {
      // Not seen yet (no agents feed open): ask the daemon what is pending.
      this.permissionsDirty = true;
      await this.refreshPermissions();
      optionId = optionFor();
    }
    if (optionId === null) {
      throw new DaemonRpcError("not_found", `No matching option for permission ${requestId}`);
    }
    await this.call(
      "agent.permission.respond",
      { id: agentId, request_id: requestId, option_id: optionId },
      timeoutMs,
    );
  }

  /**
   * Like the old client, resolves once `agent_permission_resolved` for the
   * request has gone out, so the app's pending list has already dropped it;
   * rejects after `timeout` ms. `agent.permission.respond` returns once the
   * daemon has answered the item; the adapter's pending list then catches up
   * through `agent.permissions`.
   */
  async respondToPermissionAndWait(
    agentId: string,
    requestId: string,
    response: AgentPermissionResponse,
    timeout = 15000,
  ): Promise<{ agentId: string; requestId: string; resolution: AgentPermissionResponse }> {
    const deadline = Date.now() + timeout;
    const timedOut = () => new Error(`Timed out waiting for permission ${requestId} to resolve`);
    const pending = () => this.permissions.get(agentId)?.has(requestId) === true;
    await this.respondToPermission(agentId, requestId, response, timeout);
    while (pending()) {
      const left = deadline - Date.now();
      if (left <= 0 || this.disposed) throw timedOut();
      this.permissionsDirty = true;
      await withDeadline(this.refreshPermissions(), left);
      if (pending())
        await withDeadline(new Promise(() => {}), Math.min(100, deadline - Date.now()));
    }
    return { agentId, requestId, resolution: response };
  }

  async waitForFinish(agentId: string, timeout = 60000): Promise<WaitForFinishResult> {
    const hasTimeout = Number.isFinite(timeout) && timeout > 0;
    const agent = await this.conn.call<Agent>(
      "agent.wait",
      hasTimeout ? { id: agentId, timeout_ms: timeout } : { id: agentId },
      { host: this.host, timeoutMs: hasTimeout ? timeout + 5000 : 24 * 3600_000 },
    );
    const status = finishStatus(agent.status);
    return { status, final: this.agentSnapshot(agent), error: null, lastMessage: null };
  }

  async fetchAgentTimeline(
    agentId: string,
    options: FetchAgentTimelineOptions = {},
  ): Promise<FetchAgentTimelinePayload> {
    const projector = this.projector(agentId);
    const release = projector.acquire();
    try {
      await projector.whenSynced();
      // Older history comes from `agent.timeline.page` when the loaded rows run short.
      const limit = Math.max(1, options.limit ?? 200);
      if (options.direction === "before" && options.cursor?.epoch === projector.epoch) {
        await projector.loadBefore(options.cursor.seq, limit);
      } else if (options.direction !== "after") {
        await projector.loadBefore(projector.nextSeq, limit);
      }
    } finally {
      release();
    }
    const agent =
      this.agents.items.get(agentId) ??
      (await this.call<Agent>("agent.get", { id: agentId }).catch(() => null));
    return {
      requestId: this.requestId(options.requestId),
      agentId,
      agent: agent ? this.agentSnapshot(agent) : null,
      ...projector.page(options),
    } as FetchAgentTimelinePayload;
  }

  /**
   * `cursors` are ignored: the old daemon only read them under the
   * `timelineFreshnessCheck` feature, which this adapter does not advertise, so
   * the app never sends them and refetches the tail itself. Each projector
   * resumes from the daemon's `agent.timeline` topic on its own.
   */
  observeTimeline(
    agentIds: string[],
    options?: { signal?: AbortSignal; cursors?: Record<string, { epoch: string; seq: number }> },
  ): OwnedSubscription<TimelineSubscriptionPayload> {
    const releases = agentIds.map((id) => this.projector(id).acquire());
    const feed = {
      ctl: this.own<unknown>(() => {
        this.timelineFeeds.delete(feed);
        for (const r of releases) r();
      }, options?.signal),
      agentIds: new Set(agentIds),
    };
    this.timelineFeeds.add(feed);
    Promise.all(agentIds.map((id) => this.projector(id).whenSynced())).then(
      () => feed.ctl.snapshot({ agentIds, requestId: this.requestId() }),
      (error) => feed.ctl.fail(error),
    );
    return feed.ctl.subscription as OwnedSubscription<TimelineSubscriptionPayload>;
  }

  // ---------------------------------------------------------------- workspaces

  private workspaceDescriptor(ws: Workspace): WorkspaceDescriptorPayload {
    const agents = [...this.agents.items.values()].filter(
      (a) => a.workspace_id === ws.id && !a.archived,
    );
    const attention = [...this.attention.items.values()].filter((a) => a.workspace_id === ws.id);
    const terminals = [...this.terminals.items.values()].filter((t) => t.workspace_id === ws.id);
    const activity = agents.reduce<number | null>(
      (max, a) => (max === null || a.updated_at > max ? a.updated_at : max),
      null,
    );
    return toWorkspaceDescriptor(
      ws,
      this.projects.items.get(ws.project_id),
      workspaceBucket(agents, attention, terminals),
      activity,
      this.setups.items.get(ws.id)?.status ?? null,
    );
  }

  private workspacesPayload(requestId: string): FetchWorkspacesPayload {
    const entries = [...this.workspaces.items.values()]
      .filter((ws) => !ws.archived)
      .map((ws) => this.workspaceDescriptor(ws));
    for (const e of entries) this.lastWorkspaceJson.set(e.id, JSON.stringify(e));
    const used = new Set(entries.map((e) => e.projectId));
    const emptyProjects = [...this.projects.items.values()]
      .filter((p) => !used.has(p.id))
      .map((p) => toProjectDescriptor(p));
    return { requestId, entries, emptyProjects, pageInfo: PAGE_INFO };
  }

  /** `project.open` registers the folder (and its Main workspace, which arrives on `workspaces`). */
  async addProject(cwd: string, requestId?: string) {
    const rid = this.requestId(requestId);
    try {
      const opened = await this.call<{ project: Project }>("project.open", { path: cwd });
      return { requestId: rid, project: toProjectDescriptor(opened.project), error: null };
    } catch (error) {
      if (!(error instanceof DaemonRpcError)) throw error;
      const errorCode = error.code === "not_found" ? ("directory_not_found" as const) : null;
      return { requestId: rid, project: null, error: error.message, errorCode };
    }
  }

  /** `project.create`: makes `<parentPath>/<name>` (under home) and opens it like addProject. */
  async createProjectDirectory(input: { parentPath: string; name: string }, requestId?: string) {
    const rid = this.requestId(requestId);
    try {
      const created = await this.call<{ project: Project }>("project.create", {
        parent: input.parentPath,
        name: input.name,
      });
      return {
        requestId: rid,
        directoryPath: created.project.path,
        project: toProjectDescriptor(created.project),
        error: null,
        errorCode: null,
      };
    } catch (error) {
      if (!(error instanceof DaemonRpcError)) throw error;
      const errorCode =
        (
          {
            bad_request: "invalid_name",
            not_found: "parent_directory_not_found",
            conflict: "directory_exists",
            forbidden: "permission_denied",
          } as Record<string, string>
        )[error.code] ?? "filesystem_error";
      return {
        requestId: rid,
        directoryPath: null,
        project: null,
        error: error.message,
        errorCode,
      };
    }
  }

  /** `project.remove`; the files stay. The removed workspaces are the project's in the mirror. */
  async removeProject(projectId: string, _requestId?: string) {
    const removedWorkspaceIds = [...this.workspaces.items.values()]
      .filter((ws) => ws.project_id === projectId)
      .map((ws) => ws.id);
    await this.call("project.remove", { id: projectId });
    return { removedWorkspaceIds };
  }

  /**
   * `project.clone` into `targetDirectory/<repo>`, as the old daemon did. The
   * daemon does no `~` expansion, so a `~` path is resolved against the home
   * directory `fs.suggest` browses.
   */
  async cloneGithubProject(
    input: { repo: string; targetDirectory: string; cloneProtocol?: "https" | "ssh" },
    requestId?: string,
  ) {
    const rid = this.requestId(requestId);
    const repo = input.repo.trim();
    try {
      const url = cloneUrl(repo, input.cloneProtocol);
      const name = repoName(repo);
      const parent = await this.expandHome(input.targetDirectory.trim().replace(/[\\/]+$/, ""));
      const cloned = await this.call<{ project: Project; workspace: Workspace }>(
        "project.clone",
        { url, ...(parent ? { dir: `${parent}/${name}` } : {}) },
        CLONE_TIMEOUT_MS,
      );
      return {
        requestId: rid,
        repo,
        checkoutPath: cloned.workspace.path,
        project: toProjectDescriptor(cloned.project),
        error: null,
      };
    } catch (error) {
      return {
        requestId: rid,
        repo,
        checkoutPath: null,
        project: null,
        error: errorMessage(error),
      };
    }
  }

  /** `~` and `~/x` to absolute paths; empty when the home directory cannot be found. */
  private async expandHome(dir: string): Promise<string> {
    if (dir !== "~" && !dir.startsWith("~/")) return dir;
    if (this.homeDir === null) {
      const listed = await this.call<DirSuggestion[]>("fs.suggest", { query: "~/", limit: 1 });
      const first = listed[0]?.path;
      this.homeDir = first ? first.slice(0, first.lastIndexOf("/")) : "";
    }
    if (!this.homeDir) return "";
    return dir === "~" ? this.homeDir : `${this.homeDir}${dir.slice(1)}`;
  }

  fetchWorkspaces(
    options: FetchWorkspacesOptions & { subscribe: {} },
  ): Promise<FetchWorkspacesPayload & { subscription: OwnedSubscription<FetchWorkspacesPayload> }>;
  fetchWorkspaces(options?: FetchWorkspacesOptions): Promise<FetchWorkspacesPayload>;
  async fetchWorkspaces(
    options?: FetchWorkspacesOptions,
  ): Promise<
    FetchWorkspacesPayload & { subscription?: OwnedSubscription<FetchWorkspacesPayload> }
  > {
    if (options?.subscribe) {
      const subscription = this.observeWorkspaces(options);
      return { ...(await subscription.ready), subscription };
    }
    const release = await this.acquireDirectory();
    try {
      return this.workspacesPayload(this.requestId(options?.requestId));
    } finally {
      release();
    }
  }

  observeWorkspaces(
    options: FetchWorkspacesOptions = {},
  ): OwnedSubscription<FetchWorkspacesPayload> {
    let release: (() => void) | null = null;
    const ctl = this.own<FetchWorkspacesPayload>(() => {
      this.workspaceFeeds.delete(ctl);
      release?.();
    }, options.signal);
    this.acquireDirectory().then(
      (r) => {
        if (ctl.released) return r();
        release = r;
        this.workspaceFeeds.add(ctl);
        ctl.snapshot(this.workspacesPayload(this.requestId(options.requestId)));
        return undefined;
      },
      (error) => ctl.fail(error),
    );
    return ctl.subscription;
  }

  private emitWorkspace(message: Message): void {
    for (const ctl of this.workspaceFeeds) ctl.update(message);
    this.dispatch(message);
  }

  /** Re-send a workspace when its derived status or activity changed. */
  private reemitWorkspace(workspaceId: string): void {
    const ws = this.workspaces.items.get(workspaceId);
    if (!ws || ws.archived) return;
    const descriptor = this.workspaceDescriptor(ws);
    const json = JSON.stringify(descriptor);
    if (this.lastWorkspaceJson.get(ws.id) === json) return;
    this.lastWorkspaceJson.set(ws.id, json);
    this.emitWorkspace({
      type: "workspace_update",
      payload: { kind: "upsert", workspace: descriptor },
    });
  }

  private onWorkspacesChange(change: CollectionChange<Workspace>): void {
    if (change.kind === "reset") return;
    if (change.kind === "upsert" && !change.item.archived) {
      this.reemitWorkspace(change.item.id);
      return;
    }
    const id = change.kind === "upsert" ? change.item.id : change.id;
    if (!this.lastWorkspaceJson.delete(id)) return;
    this.emitWorkspace({ type: "workspace_update", payload: { kind: "remove", id } });
  }

  private onAttentionChange(change: CollectionChange<Attention>): void {
    if (change.kind === "reset") return;
    const item = change.kind === "upsert" ? change.item : change.prev;
    if (!item) return;
    this.reemitWorkspace(item.workspace_id);
    if (this.agents.items.has(item.target)) this.reemitAgent(item.target);
    if (change.kind === "upsert" && !change.prev) {
      const reason = attentionReason(item.kind);
      if (reason && this.agents.items.has(item.target)) {
        // The Rust daemon sends its own push notification (ntfy), so the app should not notify too.
        this.dispatch({
          type: "agent_attention_required",
          payload: {
            agentId: item.target,
            reason,
            timestamp: iso(item.created_at),
            shouldNotify: false,
          },
        });
      }
    }
  }

  async createWorkspace(
    input: CreateWorkspaceRequestOptions,
    requestId?: string,
  ): Promise<WorkspaceCreatePayload> {
    const rid = this.requestId(requestId ?? input.requestId);
    let workspace: Workspace;
    let project: Project | undefined;
    if (input.source.kind === "directory") {
      const opened = await this.conn.call<{ project: Project; workspace: Workspace }>(
        "project.open",
        { path: input.source.path },
        { host: this.host, op: input.idempotencyKey },
      );
      workspace = opened.workspace;
      project = opened.project;
      if (input.title) {
        workspace = await this.call<Workspace>("workspace.rename", {
          id: workspace.id,
          title: input.title,
        });
      }
    } else {
      const source = input.source;
      let projectId = source.projectId;
      if (!projectId) {
        if (!source.cwd) throw new DaemonRpcError("bad_request", "A worktree needs a project");
        const opened = await this.call<{ project: Project }>("project.open", { path: source.cwd });
        projectId = opened.project.id;
        project = opened.project;
      }
      const params: Record<string, unknown> = { project_id: projectId };
      const branch = source.action === "checkout" ? source.refName : source.branchName;
      if (branch) params.branch = branch;
      const base = source.action === "checkout" ? undefined : (source.baseBranch ?? source.refName);
      if (base) params.base = base;
      if (input.title) params.title = input.title;
      // The daemon reads the idempotency key from the params, not the envelope.
      if (input.idempotencyKey) params.op = input.idempotencyKey;
      workspace = await this.call<Workspace>("workspace.create", params);
      project ??= await this.projectById(projectId);
    }
    const descriptor = toWorkspaceDescriptor(workspace, project, "done", null);
    // The app navigates to the new workspace on the first snapshot that carries it.
    const progress = creationProgress("workspace", input.idempotencyKey ?? rid, input.onEvent);
    progress("workspace_ready", { workspaceId: workspace.id, workspace: descriptor });
    let agent: AgentSnapshotPayload | undefined;
    if (input.agent) {
      try {
        agent = await this.createAgent({ ...input.agent, workspaceId: workspace.id });
      } catch (error) {
        progress("failed", {
          workspaceId: workspace.id,
          workspace: descriptor,
          error: error instanceof Error ? error.message : String(error),
          failedStage: "agent",
        });
        throw error;
      }
    }
    progress("completed", {
      workspaceId: workspace.id,
      workspace: descriptor,
      ...(agent ? { agentId: agent.id, agent } : {}),
    });
    return {
      requestId: rid,
      workspace: descriptor,
      ...(agent ? { agent } : {}),
      setupTerminalId: null,
      error: null,
    } as WorkspaceCreatePayload;
  }

  // ---------------------------------------------------------------- worktree setup

  /** The setup panel: the `workspace.setup` topic, whose snapshot is null before any run. */
  observeWorkspaceSetup(
    workspaceId: string,
    options?: { signal?: AbortSignal },
  ): OwnedSubscription<WorkspaceSetupSubscribePayload> {
    const ctl = this.own<WorkspaceSetupSubscribePayload>(() => handle.close(), options?.signal);
    const rid = this.requestId();
    const snapshot = (setup: WorkspaceSetup | null) =>
      setup ? toSetupSnapshot(setup, this.workspaces.items.get(workspaceId)) : null;
    const handle = this.conn.subscribe(
      "workspace.setup",
      { workspace_id: workspaceId },
      {
        snapshot: (value) =>
          ctl.snapshot({
            requestId: rid,
            workspaceId,
            snapshot: snapshot(value as WorkspaceSetup | null),
          }),
        delta: (value) => {
          const next = snapshot(value as WorkspaceSetup | null);
          if (!next) return;
          ctl.update({
            type: "workspace_setup_progress",
            payload: {
              subscriptionId: ctl.subscription.subscriptionId ?? undefined,
              workspaceId,
              ...next,
            },
          });
        },
        closed: (error) => ctl.fail(error),
      },
      { host: this.host },
    );
    return ctl.subscription;
  }

  async fetchWorkspaceSetupStatus(
    workspaceId: string,
    requestId?: string,
  ): Promise<WorkspaceSetupStatusPayload> {
    const rid = this.requestId(requestId);
    try {
      const setup = await this.call<WorkspaceSetup>("workspace.setup.status", {
        workspace_id: workspaceId,
      });
      const ws = this.workspaces.items.get(workspaceId);
      return { requestId: rid, workspaceId, snapshot: toSetupSnapshot(setup, ws) };
    } catch (error) {
      // No run yet.
      if (isCode(error, "not_found")) return { requestId: rid, workspaceId, snapshot: null };
      throw error;
    }
  }

  /** Runs setup again; a refusal (already running, untrusted project) comes back as `error`. */
  async runWorkspaceSetup(workspaceId: string, requestId?: string) {
    const rid = this.requestId(requestId);
    try {
      await this.call("workspace.setup.run", { workspace_id: workspaceId });
      return { requestId: rid, workspaceId, started: true, error: null };
    } catch (error) {
      if (!(error instanceof DaemonRpcError)) throw error;
      return { requestId: rid, workspaceId, started: false, error: error.message };
    }
  }

  async archiveWorkspace(workspaceId: string, requestId?: string) {
    await this.call("workspace.archive", { id: workspaceId });
    return {
      requestId: this.requestId(requestId),
      workspaceId,
      archivedAt: new Date().toISOString(),
      error: null,
    };
  }

  /**
   * The diff header's base picker (`workspace.set_base`). The picker's refs come from
   * `getBranchSuggestions` in exact mode; a full `refs/heads/` or `refs/remotes/` name is
   * shortened to the form the daemon stores and reports back as `git.status` `base`.
   */
  async setWorkspaceBaseBranch(options: {
    workspaceId: string;
    baseRef: string;
    requestId?: string;
  }): Promise<{ baseRef: string | null }> {
    const base = options.baseRef.replace(/^refs\/(heads|remotes)\//, "");
    const ws = await this.call<Workspace>("workspace.set_base", {
      workspace_id: options.workspaceId,
      base,
    });
    return { baseRef: ws?.base ?? base };
  }

  async setWorkspaceTitle(
    workspaceId: string,
    title: string | null,
    _requestId?: string,
  ): Promise<{ title: string | null }> {
    const ws = await this.call<Workspace>("workspace.rename", {
      id: workspaceId,
      title: title ?? "",
    });
    return { title: ws?.title || null };
  }

  // ---------------------------------------------------------------- attention

  /** Marking read clears finished and error attention; a waiting permission stays. */
  async clearAgentAttention(agentId: string | string[]): Promise<void> {
    const ids = Array.isArray(agentId) ? agentId : [agentId];
    await Promise.all(
      ids.flatMap((id) =>
        AGENT_READ_CLEARS.map((kind) => this.call("attention.clear", { target: id, kind })),
      ),
    );
  }

  /** Mark as read; pending permissions and `project_untrusted` stay until answered or trusted. */
  async clearWorkspaceAttention(workspaceId: string | string[]): Promise<void> {
    const ids = new Set(Array.isArray(workspaceId) ? workspaceId : [workspaceId]);
    const items = await this.call<Attention[]>("attention.list", {});
    await Promise.all(
      items
        .filter((a) => ids.has(a.workspace_id) && READ_CLEARS.has(a.kind))
        .map((a) => this.call("attention.clear", { id: a.id })),
    );
  }

  // ---------------------------------------------------------------- hosts

  private selfIdentity(): { id: string; name: string } {
    return {
      id: this.hostInfo?.id ?? this.conn.welcome?.host ?? "self",
      name: this.hostInfo?.name ?? this.conn.welcome?.host ?? "self",
    };
  }

  async listHosts(): Promise<HostDirectory> {
    const self = this.selfIdentity();
    let hosts: HostInfo[] = [];
    try {
      hosts = await this.call<HostInfo[]>("host.list", {});
    } catch (error) {
      // A host without the cluster crate has no members besides itself.
      if (!isCode(error, "not_found", "unsupported", "unknown_method")) throw error;
    }
    return toHostDirectory(self.id, self.name, hosts);
  }

  /** Saved cluster members become the old "connected hosts"; routed calls set `host`. */
  observeHosts(): OwnedSubscription<HostDirectory> {
    const hosts = new Collection<HostInfo>(this.conn, "hosts", this.host);
    let release: (() => void) | null = null;
    let stop: (() => void) | null = null;
    const ctl = this.own<HostDirectory>(() => {
      stop?.();
      release?.();
    });
    const directory = () => {
      const self = this.selfIdentity();
      return toHostDirectory(self.id, self.name, [...hosts.items.values()]);
    };
    release = hosts.acquire();
    hosts.whenSynced().then(
      () => {
        ctl.snapshot(directory());
        stop = hosts.onChange(() => {
          ctl.update({
            type: "hosts.changed",
            payload: { subscriptionId: ctl.subscription.subscriptionId, directory: directory() },
          });
        });
        return undefined;
      },
      () => {
        // No `hosts` topic: this host is not in a cluster.
        ctl.snapshot(directory());
      },
    );
    return ctl.subscription;
  }

  // ---------------------------------------------------------------- terminals

  private terminalInfo(t: Terminal): TerminalInfo {
    const waiting = [...this.attention.items.values()].find(
      (a) => a.kind === "terminal_waiting" && a.target === t.id,
    );
    return toTerminalInfo(t, this.workspaces.items.get(t.workspace_id)?.path ?? "", waiting);
  }

  async listTerminals(cwd?: string, requestId?: string, options?: { workspaceId?: string }) {
    const workspaceId = options?.workspaceId ?? (cwd ? await this.workspaceIdFor(cwd) : undefined);
    const terminals = await this.call<Terminal[]>(
      "terminal.list",
      workspaceId ? { workspace_id: workspaceId } : {},
    );
    return {
      ...(cwd ? { cwd } : {}),
      terminals: terminals.map((t) => this.terminalInfo(t)),
      requestId: this.requestId(requestId),
    };
  }

  observeTerminals(input: { cwd?: string; workspaceId?: string; signal?: AbortSignal }) {
    interface Payload {
      workspaceId?: string;
      cwd?: string;
      terminals: TerminalInfo[];
    }
    const releases: (() => void)[] = [];
    let stop: (() => void) | null = null;
    const ctl = this.own<Payload>(() => {
      stop?.();
      for (const r of releases) r();
    }, input.signal);
    void (async () => {
      releases.push(this.terminals.acquire(), this.workspaces.acquire(), this.attention.acquire());
      await Promise.all([
        this.terminals.whenSynced(),
        this.workspaces.whenSynced(),
        this.attention.whenSynced(),
      ]);
      const workspaceId =
        input.workspaceId ?? (input.cwd ? await this.workspaceIdFor(input.cwd) : undefined);
      const payload = (): Payload => ({
        ...(input.workspaceId ? { workspaceId: input.workspaceId } : {}),
        ...(input.cwd ? { cwd: input.cwd } : {}),
        terminals: [...this.terminals.items.values()]
          .filter((t) => !workspaceId || t.workspace_id === workspaceId)
          .map((t) => this.terminalInfo(t)),
      });
      if (ctl.released) return;
      ctl.snapshot(payload());
      const changed = () => ctl.update({ type: "terminals_changed", payload: payload() });
      const offTerminals = this.terminals.onChange(changed);
      // terminal_waiting attention marks a finished terminal nobody is watching.
      const offAttention = this.attention.onChange((change) => {
        const item = changedItem(change);
        if (change.kind === "reset" || item?.kind === "terminal_waiting") changed();
      });
      stop = () => {
        offTerminals();
        offAttention();
      };
    })().catch((error) => ctl.fail(error));
    return ctl.subscription;
  }

  async createTerminal(
    cwd: string,
    name?: string,
    requestId?: string,
    options?: {
      agentId?: string;
      command?: string;
      args?: string[];
      workspaceId?: string;
      size?: { rows: number; cols: number };
    },
  ) {
    const rid = this.requestId(requestId);
    const workspaceId = options?.workspaceId ?? (await this.workspaceIdFor(cwd));
    const params: Record<string, unknown> = { workspace_id: workspaceId };
    if (name) params.title = name;
    if (options?.command) params.command = options.command;
    if (options?.args) params.args = options.args;
    if (options?.size) {
      params.cols = options.size.cols;
      params.rows = options.size.rows;
    }
    try {
      const terminal = await this.call<Terminal>("terminal.create", params);
      return { terminal: toTerminalInfo(terminal, cwd), error: null, requestId: rid };
    } catch (error) {
      return { terminal: null, error: errorMessage(error), requestId: rid };
    }
  }

  /**
   * Replays the screen, then streams raw output from the `terminal.output`
   * binary topic. A reconnect or resync starts over with a fresh replay.
   *
   * `restore`: the daemon has one snapshot, the screen plus its scrollback
   * (bounded by its config). `full-snapshot` and `visible-snapshot` both get
   * it; the app's emulator keeps its own `scrollbackLines` of it. `live`
   * skips the first replay's content (the caller already shows the screen);
   * later replays after a resync carry it, as bytes were lost. `size` is sent
   * first as a resize claim, so the snapshot is drawn at the caller's size
   * when the claim lands before the subscription.
   */
  observeTerminal(
    terminalId: string,
    receive: (event: TerminalStreamEvent) => void,
    options?: { restore?: unknown; signal?: AbortSignal; requestId?: string },
  ): OwnedSubscription<{ terminalId: string; slot: number; error: null; requestId: string }> {
    options?.signal?.throwIfAborted();
    const ctl = this.own<{ terminalId: string; slot: number; error: null; requestId: string }>(
      () => handle.close(),
      options?.signal,
    );
    const requestId = this.requestId(options?.requestId);
    const restore = readTerminalRestore(options?.restore);
    let skipReplay = restore.mode === "live";
    if (restore.size) {
      this.sendTerminalInput(terminalId, { type: "resize", ...restore.size, intent: "claim" });
    }
    const deliver = (event: TerminalStreamEvent) => {
      try {
        receive(event);
      } catch (error) {
        this.logger.error({ err: error }, "Terminal observer failed");
      }
    };
    const subscriptionId = () => ctl.subscription.subscriptionId ?? "";
    const handle = this.conn.subscribe(
      "terminal.output",
      { id: terminalId },
      {
        snapshot: (value, info) => {
          const snap = value as { cols?: number; rows?: number; replay?: string } | undefined;
          ctl.snapshot({ terminalId, slot: info.channel ?? 0, error: null, requestId });
          const base = { terminalId, subscriptionId: subscriptionId() };
          deliver({
            ...base,
            type: "replay",
            replay: { type: "begin", rows: snap?.rows, cols: snap?.cols },
          });
          if (snap?.replay && !skipReplay) {
            deliver({
              ...base,
              type: "replay",
              replay: { type: "data", data: new TextEncoder().encode(snap.replay) },
            });
          }
          deliver({ ...base, type: "replay", replay: { type: "end" } });
          skipReplay = false;
        },
        binary: (payload) => {
          deliver({ terminalId, subscriptionId: subscriptionId(), type: "output", data: payload });
        },
        closed: (error) => {
          // not_found after removal is a normal exit; anything else is an observation failure.
          const exit = {
            terminalId,
            ...(isCode(error, "not_found") ? {} : { error: error.message }),
          };
          ctl.update({ type: "terminal_stream_exit", payload: exit });
          if (!ctl.subscription.subscriptionId) return;
          queueMicrotask(() => void ctl.subscription.release());
        },
      },
      { host: this.host, resume: false },
    );
    return ctl.subscription;
  }

  async subscribeTerminal(
    terminalId: string,
    options?: { restore?: unknown; signal?: AbortSignal; requestId?: string },
  ) {
    const subscription = this.observeTerminal(terminalId, () => {}, options);
    return { ...(await subscription.ready), subscription };
  }

  sendTerminalInput(terminalId: string, message: TerminalInputMessage): void {
    let p: Promise<unknown> | null = null;
    if (message.type === "input")
      p = this.call("terminal.input", { id: terminalId, data: message.data });
    else if (message.type === "resize") {
      // Size ownership is per app client: a claim (focus, interaction) takes the size, an
      // update (layout change) applies only while this client holds the last claim.
      p = this.call("terminal.resize", {
        id: terminalId,
        cols: message.cols,
        rows: message.rows,
        intent: message.intent ?? "claim",
        client: this.terminalClientId,
      });
    }
    // Mouse reports have no Rust equivalent; the PTY gets them as input escapes when the app sends them that way.
    p?.catch((error) => this.logger.warn({ err: error, terminalId }, "terminal input failed"));
  }

  /** The old kill also dropped the terminal; `terminal.kill` keeps it listed, `terminal.remove` doesn't. */
  async killTerminal(terminalId: string, requestId?: string) {
    await this.call("terminal.remove", { id: terminalId });
    return { terminalId, success: true, requestId: this.requestId(requestId) };
  }

  /** `terminal.rename`; the new title arrives on the `terminals` topic. */
  async renameTerminal(input: { terminalId: string; title: string; requestId?: string }) {
    const requestId = this.requestId(input.requestId);
    try {
      await this.call("terminal.rename", { id: input.terminalId, title: input.title.trim() });
      return { requestId, success: true, error: null };
    } catch (error) {
      if (!(error instanceof DaemonRpcError)) throw error;
      return { requestId, success: false, error: error.message };
    }
  }

  /** The daemon ranges the lines: inclusive `end`, negative indices count from the bottom. */
  async captureTerminal(
    terminalId: string,
    options: { start?: number; end?: number; stripAnsi?: boolean } = {},
    requestId?: string,
  ) {
    const r = await this.call<{ lines?: string[]; total_lines: number }>("terminal.capture", {
      id: terminalId,
      start: options.start,
      end: options.end,
      strip_ansi: options.stripAnsi ?? true,
    });
    return {
      terminalId,
      lines: r.lines ?? [],
      totalLines: r.total_lines,
      requestId: this.requestId(requestId),
    };
  }

  // ---------------------------------------------------------------- git

  private async gitContext(cwd: string) {
    const workspaceId = await this.workspaceIdFor(cwd);
    const ws = await this.workspaceById(workspaceId);
    const project = ws ? await this.projectById(ws.project_id) : undefined;
    return { workspaceId, ws, project };
  }

  async getCheckoutStatus(cwd: string, options?: { requestId?: string }) {
    const rid = this.requestId(options?.requestId);
    const { workspaceId, ws, project } = await this.gitContext(cwd);
    if (project && !project.git) return toCheckoutStatus(cwd, null, ws, project, rid);
    try {
      const status = await this.call<GitStatus>("git.status", { workspace_id: workspaceId });
      return toCheckoutStatus(cwd, status, ws, project, rid);
    } catch (error) {
      if (isCode(error, "bad_request", "not_found"))
        return toCheckoutStatus(cwd, null, ws, project, rid);
      throw error;
    }
  }

  /**
   * The Rust daemon has no diff stream. Diff once, then diff again whenever the
   * `git.status` topic reports a change, delivering each result as a new snapshot.
   */
  observeDiff(compare: {
    cwd: string;
    base: { kind: string; rev?: string };
    head: { kind: string; rev?: string };
    mergeBase?: boolean;
    ignoreWhitespace?: boolean;
  }): OwnedSubscription<DiffReady> {
    let revision = 0;
    let handle: { close(): void } | null = null;
    const ctl = this.own<DiffReady>(() => handle?.close());
    const params = diffParams(compare);
    let workspaceId = "";
    let inFlight = false;
    let again = false;
    const refresh = async () => {
      if (inFlight) {
        again = true;
        return;
      }
      inFlight = true;
      try {
        do {
          again = false;
          const request = { workspace_id: workspaceId, ...params };
          const r = await this.call<{ files: GitDiffFile[] }>("git.diff", request);
          if (ctl.released) return;
          revision += 1;
          ctl.snapshot({
            phase: "ready",
            revision,
            // The old client uses "" for a sha it does not know.
            resolved: { baseSha: "", headSha: "", mergeBaseSha: "" },
            diffTooLarge: false,
            files: r.files.map(toParsedDiffFile),
          } as DiffReady);
        } while (again);
      } catch (error) {
        ctl.fail(error);
      } finally {
        inFlight = false;
      }
    };
    this.workspaceIdFor(compare.cwd).then(
      (id) => {
        if (ctl.released) return;
        workspaceId = id;
        handle = this.conn.subscribe(
          "git.status",
          { workspace_id: workspaceId },
          {
            snapshot: () => void refresh(),
            delta: () => void refresh(),
            closed: (error) => ctl.fail(error),
          },
          { host: this.host },
        );
        return undefined;
      },
      (error) => ctl.fail(error),
    );
    return ctl.subscription;
  }

  async readDiff(compare: Parameters<AdapterDaemonClient["observeDiff"]>[0]): Promise<DiffReady> {
    const observation = this.observeDiff(compare);
    try {
      return await observation.ready;
    } finally {
      void observation.release();
    }
  }

  private async gitAction(
    cwd: string,
    method: string,
    extra: Record<string, unknown>,
    requestId?: string,
  ) {
    const rid = this.requestId(requestId);
    try {
      const workspaceId = await this.workspaceIdFor(cwd);
      await this.call(method, { workspace_id: workspaceId, ...extra });
      return { cwd, success: true, error: null, requestId: rid };
    } catch (error) {
      return {
        cwd,
        success: false,
        error: { code: "UNKNOWN" as const, message: errorMessage(error) },
        requestId: rid,
      };
    }
  }

  async checkoutCommit(
    cwd: string,
    input: { message?: string; addAll?: boolean },
    requestId?: string,
  ) {
    return this.gitAction(
      cwd,
      "git.commit",
      { message: input.message ?? "", all: input.addAll ?? true },
      requestId,
    );
  }

  async checkoutPush(cwd: string, requestId?: string) {
    return this.gitAction(cwd, "git.push", {}, requestId);
  }

  async checkoutPull(cwd: string, requestId?: string) {
    return this.gitAction(cwd, "git.pull", {}, requestId);
  }

  async checkoutSwitchBranch(cwd: string, branch: string, requestId?: string) {
    const r = await this.gitAction(cwd, "git.checkout", { branch }, requestId);
    return { ...r, branch, source: "local" as const };
  }

  /** `git.fetch`; the old refresh also re-read status, which the `git.status` topic does here. */
  async checkoutRefresh(cwd: string, requestId?: string) {
    return this.gitAction(cwd, "git.fetch", {}, requestId);
  }

  /** `git.discard`. Diff paths are workspace-relative already; absolute ones under `cwd` are cut down. */
  async checkoutDiscardChanges(cwd: string, input: { paths: string[] }) {
    const root = normalizePath(cwd);
    const paths = input.paths.map((p) =>
      (p.startsWith(`${root}/`) ? p.slice(root.length + 1) : p).replace(/^(\.\/)+/, ""),
    );
    return this.gitAction(cwd, "git.discard", { paths });
  }

  /**
   * The old merge put this worktree's branch into its base. `git.merge` merges
   * into the workspace it is given, so it runs in the workspace of the same
   * project that has the base checked out (normally Main).
   */
  async checkoutMerge(
    cwd: string,
    input: { baseRef?: string; strategy?: "merge" | "squash"; requireCleanTarget?: boolean },
    requestId?: string,
  ) {
    const rid = this.requestId(requestId);
    const fail = (message: string) => ({
      cwd,
      success: false,
      error: { code: "UNKNOWN" as const, message },
      requestId: rid,
    });
    try {
      const { ws } = await this.gitContext(cwd);
      if (!ws?.branch) return fail("This workspace is not on a branch");
      const base = input.baseRef ?? ws.base ?? "main";
      const all = this.workspaces.items.size
        ? [...this.workspaces.items.values()]
        : await this.call<Workspace[]>("workspace.list", {});
      const target = all
        .filter((w) => w.project_id === ws.project_id && !w.archived && w.id !== ws.id)
        .find((w) => w.branch === base);
      if (!target) return fail(`No workspace of this project has ${base} checked out`);
      await this.call("git.merge", {
        workspace_id: target.id,
        branch: ws.branch,
        ...(input.strategy === "squash" ? { squash: true } : {}),
      });
      return { cwd, success: true, error: null, requestId: rid };
    } catch (error) {
      return fail(errorMessage(error));
    }
  }

  /** `git.merge` of the base into this workspace. */
  async checkoutMergeFromBase(
    cwd: string,
    input: { baseRef?: string; requireCleanTarget?: boolean },
    requestId?: string,
  ) {
    const rid = this.requestId(requestId);
    try {
      const { ws } = await this.gitContext(cwd);
      const branch = input.baseRef ?? ws?.base ?? "main";
      return await this.gitAction(cwd, "git.merge", { branch }, rid);
    } catch (error) {
      return {
        cwd,
        success: false,
        error: { code: "UNKNOWN" as const, message: errorMessage(error) },
        requestId: rid,
      };
    }
  }

  /**
   * `git.stash.save`, named like the old daemon's stashes. `stashed: false` (nothing to
   * save) is a success, as `git stash push` with no changes was.
   */
  async stashSave(cwd: string, options?: { branch?: string }, requestId?: string) {
    const branch = options?.branch?.trim();
    const message = `paseo-auto-stash: ${branch || "unnamed"}`;
    return this.gitAction(cwd, "git.stash.save", { message }, requestId);
  }

  /**
   * `git.stash.pop` pops the newest stash only, so any other index is refused. A conflict
   * keeps the stash and leaves markers, as `git stash pop` does; it reports MERGE_CONFLICT.
   */
  async stashPop(cwd: string, stashIndex: number, requestId?: string) {
    const rid = this.requestId(requestId);
    const fail = (code: "MERGE_CONFLICT" | "UNKNOWN", message: string) => ({
      cwd,
      success: false,
      error: { code, message },
      requestId: rid,
    });
    if (stashIndex !== 0)
      return fail("UNKNOWN", "Only the newest stash can be restored on this host");
    try {
      const workspaceId = await this.workspaceIdFor(cwd);
      await this.call("git.stash.pop", { workspace_id: workspaceId });
      return { cwd, success: true, error: null, requestId: rid };
    } catch (error) {
      if (isCode(error, "conflict")) {
        const files = ((error as DaemonRpcError).data as { conflicted?: string[] } | undefined)
          ?.conflicted;
        const named = files?.length ? `: ${files.join(", ")}` : "";
        return fail("MERGE_CONFLICT", `Restoring the stash conflicted${named}`);
      }
      if (isCode(error, "not_found")) return fail("UNKNOWN", "There is no stash to restore");
      return fail("UNKNOWN", errorMessage(error));
    }
  }

  /** `git.commit.diff` per commit, by workspace and sha. Commits never change, so it is cached. */
  private commitDiff(workspaceId: string, sha: string): Promise<{ files: GitDiffFile[] }> {
    const key = `${workspaceId}\0${sha}`;
    let p = this.commitDiffs.get(key);
    if (!p) {
      p = this.call<{ files: GitDiffFile[] }>("git.commit.diff", {
        workspace_id: workspaceId,
        sha,
      });
      p.catch(() => this.commitDiffs.delete(key));
      if (this.commitDiffs.size >= COMMIT_DIFF_CACHE) {
        const oldest = this.commitDiffs.keys().next().value;
        if (oldest !== undefined) this.commitDiffs.delete(oldest);
      }
    } else {
      this.commitDiffs.delete(key);
    }
    this.commitDiffs.set(key, p);
    return p;
  }

  /**
   * The old commits list: the workspace's own commits (`git.log` with `since_base`), then
   * up to 10 commits it shares with its base, each with its files (`git.commit.diff`).
   * Without a base every commit counts as on base. Unpushed commits are the newest
   * `ahead` ones of a tracked branch, or the workspace's own when it has no upstream.
   */
  async listCheckoutCommits(cwd: string, _requestId?: string) {
    const workspaceId = await this.workspaceIdFor(cwd);
    const status = await this.call<GitStatus>("git.status", { workspace_id: workspaceId });
    if (!status.branch) return { baseRef: null, commits: [] };
    let own: GitLogEntry[] = [];
    if (status.base) {
      own = await this.call<GitLogEntry[]>("git.log", {
        workspace_id: workspaceId,
        since_base: true,
        limit: 1000,
      });
    }
    const ownShas = new Set(own.map((c) => c.sha));
    const all = await this.call<GitLogEntry[]>("git.log", {
      workspace_id: workspaceId,
      limit: Math.min(1000, own.length + BASE_COMMIT_LIMIT),
    });
    const shared = all.filter((c) => !ownShas.has(c.sha)).slice(0, BASE_COMMIT_LIMIT);
    const entries = [...own, ...shared];
    const tracked = status.upstream !== undefined && !status.upstream_gone;
    const unpushed = new Set(tracked ? all.slice(0, status.ahead).map((c) => c.sha) : [...ownShas]);
    const files = await mapLimit(entries, 4, async (c) => {
      const diff = await this.commitDiff(workspaceId, c.sha);
      return diff.files.map((f) => ({
        path: f.path,
        additions: f.additions,
        deletions: f.deletions,
        status: f.status === "untracked" ? ("added" as const) : (f.status as "added"),
      }));
    });
    return {
      baseRef: status.base?.ref ?? null,
      commits: entries.map((c, i) => ({
        sha: c.sha,
        shortSha: c.sha.slice(0, 7),
        subject: c.subject,
        authorName: c.author,
        authorDate: new Date(c.at).toISOString(),
        isOnRemote: !unpushed.has(c.sha),
        isOnBase: !ownShas.has(c.sha),
        files: files[i],
      })),
    };
  }

  /** One file of a commit, from the cached `git.commit.diff`. */
  async getCommitFileDiff(cwd: string, sha: string, path: string, _requestId?: string) {
    const workspaceId = await this.workspaceIdFor(cwd);
    const diff = await this.commitDiff(workspaceId, sha);
    const file = diff.files.find((f) => f.path === path);
    return { file: file ? toParsedDiffFile(file) : null };
  }

  async getBranchSuggestions(
    options: { cwd: string; query?: string; limit?: number; refMode?: "exact" },
    requestId?: string,
  ) {
    const rid = this.requestId(requestId);
    try {
      const workspaceId = await this.workspaceIdFor(options.cwd);
      const b = await this.call<GitBranches>("git.branches", { workspace_id: workspaceId });
      if (options.refMode === "exact")
        return { ...exactRefSuggestions(b, options), requestId: rid };
      const local = new Set(b.local);
      const dates = b.dates ?? {};
      // Remote refs come as `origin/x`; the old list names a branch once, dated by its newest ref.
      const remote = new Set<string>();
      const committed = new Map<string, number>();
      const stamp = (name: string, ref: string) =>
        committed.set(name, Math.max(committed.get(name) ?? 0, dates[ref] ?? 0));
      for (const name of b.local) stamp(name, name);
      for (const ref of b.remote) {
        const name = ref.replace(/^[^/]+\//, "");
        if (name === "HEAD") continue;
        remote.add(name);
        stamp(name, ref);
      }
      // The daemon lists newest first; the stable sort keeps that order for undated refs.
      const names = [...committed.keys()].sort(
        (a, b2) => (committed.get(b2) ?? 0) - (committed.get(a) ?? 0),
      );
      const query = options.query?.toLowerCase() ?? "";
      const matched = names
        .filter((n) => n.toLowerCase().includes(query))
        .slice(0, options.limit ?? 50);
      return {
        branches: matched,
        branchDetails: matched.map((name) => ({
          name,
          // Unix seconds, as the old daemon sent; the app sorts them against PR update times.
          committerDate: Math.floor((committed.get(name) ?? 0) / 1000),
          hasLocal: local.has(name),
          hasRemote: remote.has(name),
        })),
        error: null,
        requestId: rid,
      };
    } catch (error) {
      return { branches: [], branchDetails: [], error: errorMessage(error), requestId: rid };
    }
  }

  // ---------------------------------------------------------------- import

  /** `agent.import` of a provider session into the workspace at `cwd` (or `workspaceId`). */
  /**
   * The import sheet's list (`agent.sessions.list`), newest first. Without a `cwd` it lists
   * every workspace directory. `query` matches title and prompts here.
   */
  async fetchRecentProviderSessions(options?: {
    cwd?: string;
    providers?: string[];
    since?: string;
    limit?: number;
    query?: string;
    requestId?: string;
  }) {
    const limit = options?.limit ?? 20;
    const provider = options?.providers?.length === 1 ? options.providers[0] : undefined;
    let dirs: string[];
    if (options?.cwd) dirs = [options.cwd];
    else {
      const release = await this.acquireDirectory();
      dirs = [...new Set([...this.workspaces.items.values()].map((w) => w.path))];
      release();
    }
    const [lists, providers] = await Promise.all([
      Promise.all(
        dirs.map((cwd) =>
          this.call<ProviderSession[]>("agent.sessions.list", {
            cwd,
            limit,
            ...(provider ? { provider } : {}),
          }),
        ),
      ),
      this.loadProviders(),
    ]);
    const since = options?.since ? Date.parse(options.since) : 0;
    const needle = options?.query?.trim().toLowerCase() ?? "";
    const entries = lists
      .flat()
      .filter((s) => !options?.providers || options.providers.includes(s.provider))
      .filter((s) => s.last_activity_at >= since)
      .filter(
        (s) =>
          !needle ||
          [s.title, s.first_prompt, s.last_prompt].some((t) => t?.toLowerCase().includes(needle)),
      )
      .sort((a, b) => b.last_activity_at - a.last_activity_at)
      .slice(0, limit)
      .map((s) => ({
        providerId: s.provider,
        providerLabel: providers.find((p) => p.id === s.provider)?.name ?? s.provider,
        providerHandleId: s.session_id,
        cwd: s.cwd,
        title: s.title ?? null,
        firstPromptPreview: s.first_prompt ?? null,
        lastPromptPreview: s.last_prompt ?? null,
        lastActivityAt: iso(s.last_activity_at),
      }));
    return { requestId: this.requestId(options?.requestId), entries };
  }

  async importAgent(
    input: { cwd?: string; workspaceId?: string; labels?: Record<string, string> } & (
      | { providerId: string; providerHandleId: string }
      | { provider: string; sessionId: string }
    ),
  ): Promise<AgentSnapshotPayload> {
    const provider = "providerId" in input ? input.providerId : input.provider;
    const sessionId = "providerHandleId" in input ? input.providerHandleId : input.sessionId;
    const workspaceId =
      input.workspaceId ??
      (input.cwd ? await this.workspaceIdFor(input.cwd) : undefined) ??
      (() => {
        throw new DaemonRpcError("bad_request", "importAgent needs a cwd or workspaceId");
      })();
    const agent = await this.call<Agent>("agent.import", {
      provider,
      session_id: sessionId,
      workspace_id: workspaceId,
    });
    return this.agentSnapshot(agent);
  }

  // ---------------------------------------------------------------- skills

  /** The old status shape from `skill.list`/`skill.select`/`skill.uninstall`. */
  private static skillsStatus(list: SkillList): AgentSkillsStatus {
    const ops: AgentSkillsStatus["ops"] = [];
    for (const s of list.skills) {
      if (s.selected && s.state === "not_installed") ops.push({ kind: "add", name: s.name });
      else if (s.selected && s.state === "outdated") ops.push({ kind: "update", name: s.name });
      else if (!s.selected && (s.state === "installed" || s.state === "outdated"))
        ops.push({ kind: "delete", name: s.name });
    }
    const installed = list.skills
      .filter((s) => s.state === "installed" || s.state === "outdated")
      .map((s) => s.name);
    // A `conflict` skill is a same-named folder the daemon leaves alone; agents still have that
    // skill, and there is nothing to install. Counting it as absent made onboarding's Continue,
    // which waits for reconcile to read as installed, do nothing on hosts with such folders.
    const heldBack = list.skills.some((s) => s.selected && s.state === "conflict");
    return {
      state: skillsState(
        list.selection === null || (installed.length === 0 && !heldBack),
        ops.length,
      ),
      ops,
      available: list.skills.map((s) => s.name),
      installed,
      selection: list.selection ?? { mode: "all" },
    };
  }

  // Project config: the app's paseo.json editor reads and writes `.paseo/config.toml` in the
  // workspace at `repoRoot`. The revision is the file's mtime and size; a write sends the mtime
  // as `if_mtime`, so a file changed since the read is `stale_project_config`.

  async readProjectConfig(
    repoRoot: string,
    requestId?: string,
  ): Promise<Outbound<"read_project_config_response">["payload"]> {
    const rid = this.requestId(requestId);
    let workspaceId: string;
    try {
      workspaceId = await this.workspaceIdFor(repoRoot);
    } catch {
      return {
        requestId: rid,
        repoRoot,
        ok: false as const,
        error: { code: "project_not_found" as const },
      };
    }
    const file = await this.readProjectConfigFile(workspaceId);
    if (!file) return { requestId: rid, repoRoot, ok: true as const, config: null, revision: null };
    try {
      return {
        requestId: rid,
        repoRoot,
        ok: true as const,
        config: tomlToPaseoConfig(file.text),
        revision: { mtimeMs: file.mtime, size: file.size },
      };
    } catch {
      return {
        requestId: rid,
        repoRoot,
        ok: false as const,
        error: { code: "invalid_project_config" as const },
      };
    }
  }

  async writeProjectConfig(input: {
    repoRoot: string;
    config: PaseoConfigRaw;
    expectedRevision: { mtimeMs: number; size: number } | null;
    requestId?: string;
  }): Promise<Outbound<"write_project_config_response">["payload"]> {
    const { repoRoot } = input;
    const rid = this.requestId(input.requestId);
    const fail = (error: ProjectConfigRpcError) => ({
      requestId: rid,
      repoRoot,
      ok: false as const,
      error,
    });
    let workspaceId: string;
    try {
      workspaceId = await this.workspaceIdFor(repoRoot);
    } catch {
      return fail({ code: "project_not_found" });
    }
    const current = await this.readProjectConfigFile(workspaceId);
    let text: string;
    try {
      text = paseoConfigToToml(input.config, current?.text ?? "");
    } catch {
      return fail({ code: "invalid_project_config" });
    }
    try {
      await this.call("file.write", {
        workspace_id: workspaceId,
        path: PROJECT_CONFIG_PATH,
        text,
        ...(input.expectedRevision
          ? { if_mtime: input.expectedRevision.mtimeMs }
          : { overwrite: false }),
      });
    } catch (error) {
      if (!isCode(error, "conflict")) return fail({ code: "write_failed" });
      const data = (error as DaemonRpcError).data as { mtime?: number; size?: number } | undefined;
      return fail({
        code: "stale_project_config",
        currentRevision:
          data?.mtime !== undefined ? { mtimeMs: data.mtime, size: data.size ?? 0 } : null,
      });
    }
    const written = await this.readProjectConfigFile(workspaceId);
    return {
      requestId: rid,
      repoRoot,
      ok: true as const,
      config: tomlToPaseoConfig(written?.text ?? text),
      revision: { mtimeMs: written?.mtime ?? 0, size: written?.size ?? 0 },
    };
  }

  /** `.paseo/config.toml` in the workspace, or null when there is none. */
  private async readProjectConfigFile(workspaceId: string) {
    try {
      return await this.call<{ text: string; size: number; mtime: number }>("file.read", {
        workspace_id: workspaceId,
        path: PROJECT_CONFIG_PATH,
      });
    } catch (error) {
      if (isCode(error, "not_found")) return null;
      throw error;
    }
  }

  /**
   * Host settings for the new-workspace screen, the workspace header menu and the host settings
   * page, from `provider.list` (cached, as for the provider snapshot); see `toDaemonConfig`.
   */
  async getDaemonConfig(
    requestId?: string,
  ): Promise<{ requestId: string; config: MutableDaemonConfig }> {
    const providers = await this.loadProviders();
    return {
      requestId: this.requestId(requestId),
      config: toDaemonConfig(providers, {
        usage: this.hostHasUsage(),
        terminalAgentHooks: this.hostInfo?.capabilities.includes("terminal_agent_hooks") === true,
      }),
    };
  }

  /**
   * The Rust daemon always serves its MCP tools to agents, so `mcp.injectIntoAgents` is on and
   * a patch of it is a no-op. Other daemon settings have no Rust equivalent. Answers the same
   * config as `getDaemonConfig`, because the app caches the returned config in its place.
   */
  async patchDaemonConfig(
    patch: MutableDaemonConfigPatch,
    requestId?: string,
  ): Promise<{ requestId: string; config: MutableDaemonConfig }> {
    const keys = Object.keys(patch);
    if (keys.some((k) => k !== "mcp")) throw notSupported("Changing these host settings");
    return this.getDaemonConfig(requestId);
  }

  /** Whether the host serves `usage.list`: it advertises the `usage` capability. */
  private hostHasUsage(): boolean {
    return this.hostInfo?.capabilities.includes("usage") === true;
  }

  /**
   * `usage.list`. The daemon streams each report as a `usage.report` event on the call, handed
   * to `onReport` as it arrives (the old `usage.list_reports.update`), then answers with every
   * report, which the call returns.
   */
  async listUsageReports(
    options?: {
      agentId?: string;
      requestId?: string;
      forceRefresh?: boolean;
      reportIds?: string[];
    },
    onReport?: (report: UsageReportEntry) => void,
  ): Promise<{ requestId: string; reports: UsageReportEntry[] }> {
    if (!this.hostHasUsage()) throw new Error("Update the host to see usage.");
    if (options?.agentId !== undefined && options.reportIds !== undefined)
      throw new Error("agentId and reportIds cannot be combined");
    const params: { force?: boolean; ids?: string[]; agent_id?: string } = {};
    if (options?.forceRefresh) params.force = true;
    if (options?.reportIds) params.ids = options.reportIds;
    if (options?.agentId !== undefined) params.agent_id = options.agentId;
    const result = await this.conn.call<{ reports: UsageReportWire[] }>("usage.list", params, {
      host: this.host,
      onEvent: (event, data) => {
        if (event === "usage.report") onReport?.(toUsageReportEntry(data as UsageReportWire));
      },
    });
    return {
      requestId: this.requestId(options?.requestId),
      reports: result.reports.map(toUsageReportEntry),
    };
  }

  /** Settings → Plugins rows from `plugin.list`; see toPluginListItem. */
  async listPlugins(): Promise<PluginListItem[]> {
    const { plugins } = await this.call<{ plugins: PluginInfo[] }>("plugin.list", {});
    return plugins.map(toPluginListItem);
  }

  // Project trust. A repo's `.paseo/config.toml` setup/teardown/scripts/mcp sections run only
  // once the project is trusted; until then the daemon raises `project_untrusted` attention
  // with the project path as target.

  /**
   * Whether the project's gated sections are trusted (`project.trust.status`). A trusted
   * project's leftover `project_untrusted` attention (raised before the trust, or for sections
   * since removed) is cleared, so the trust callout goes away instead of offering nothing.
   */
  async getProjectTrustStatus(path: string): Promise<ProjectTrust> {
    const status = await this.call<ProjectTrust>("project.trust.status", { path });
    if (status.trusted)
      await this.call("attention.clear", { target: path, kind: "project_untrusted" });
    return status;
  }

  /**
   * Trust the project's gated sections, or revoke trust (`project.trust`). Pass the `hash`
   * from the `getProjectTrustStatus` the user reviewed; it must still match, so the user trusts
   * what they were shown.
   */
  async trustProject(
    path: string,
    options: { hash: string } | { revoke: true },
  ): Promise<ProjectTrust> {
    if ("revoke" in options)
      return this.call<ProjectTrust>("project.trust", { path, revoke: true });
    return this.call<ProjectTrust>("project.trust", { path, hash: options.hash });
  }

  /**
   * Calls `listener` with every `project_untrusted` attention item (target = project path) now
   * and whenever they change. Returns the unsubscribe.
   */
  observeUntrustedProjects(
    listener: (projects: { path: string; workspaceId: string }[]) => void,
  ): () => void {
    const release = this.attention.acquire();
    let last = "";
    const emit = () => {
      const projects = [...this.attention.items.values()]
        .filter((a) => a.kind === "project_untrusted")
        .map((a) => ({ path: a.target, workspaceId: a.workspace_id }))
        .sort((a, b) => a.path.localeCompare(b.path) || a.workspaceId.localeCompare(b.workspaceId));
      const json = JSON.stringify(projects);
      if (json === last) return;
      last = json;
      listener(projects);
    };
    const off = this.attention.onChange(emit);
    this.attention
      .whenSynced()
      .then(emit, (error) => this.logger.debug({ err: error }, "attention subscription failed"));
    const stop = () => {
      this.live.delete(stop);
      off();
      release();
    };
    this.live.add(stop);
    return stop;
  }

  // Daemon status. `daemon.status` answers both the settings page's status read and the
  // diagnostics sheet.

  /** The old `daemon.get_status.response` shape, plus the Rust fields as they are. */
  async getDaemonStatus(options?: {
    requestId?: string;
    includeProviders?: boolean;
  }): Promise<Outbound<"daemon.get_status.response">["payload"]> {
    const st = await this.call<DaemonStatus>("daemon.status", {});
    return {
      ...st,
      requestId: this.requestId(options?.requestId),
      serverId: st.host_id,
      version: st.version,
      pid: st.pid,
      nodePath: "",
      startedAt: iso(Date.now() - st.uptime_secs * 1000),
      listen: st.listen,
      providers: st.providers.map((p) => ({ provider: p.id, available: p.on_path })),
    };
  }

  async collectDiagnostics(requestId?: string) {
    const st = await this.call<DaemonStatus>("daemon.status", {});
    const count = (n: number | null) => (n === null ? "unknown" : String(n));
    const lines: [string, string][] = [
      ["Host", `${st.host_name} (${st.host_id})`],
      ["Version", st.version],
      ["PID", String(st.pid)],
      ["Uptime", `${st.uptime_secs}s`],
      ["Home", st.home],
      ["Listen", st.listen],
      ["Log file", st.log_file],
      ["Agents", count(st.agents)],
      ["Terminals", count(st.terminals)],
      ["Workspaces", count(st.workspaces)],
      ...st.providers.map((p): [string, string] => [
        `Provider ${p.name}`,
        p.on_path ? "on PATH" : "not found",
      ]),
    ];
    const diagnostic = [
      `Daemon diagnostics: ${st.host_name}`,
      ...lines.map(([label, value]) => `  ${label}: ${value}`),
    ].join("\n");
    return { requestId: this.requestId(requestId), diagnostic };
  }

  // Notifications. The Rust daemon posts to ntfy instead of Expo push, so the app's push token
  // registration is a quiet no-op. Taps open `paseo://h/<hostId>/...`, which matches because
  // `server_info.serverId` is the Rust host id.

  registerPushToken(_token: string, _preferences?: unknown): void {}

  async unregisterPushToken(_token: string): Promise<void> {}

  /** This host's ntfy settings (`notify.config.get`); creates the random topic if none. */
  async getNotifyConfig(): Promise<NotifyConfig> {
    return this.call<NotifyConfig>("notify.config.get", {});
  }

  /**
   * Store ntfy settings on this host and every cluster host (`notify.config.set`). An absent
   * `topic`/`server` stays unchanged, `""` clears the override. `unreached` lists hosts that kept
   * their old settings.
   */
  async setNotifyConfig(input: {
    enabled: boolean;
    topic?: string;
    server?: string;
  }): Promise<NotifyConfig> {
    return this.call<NotifyConfig>("notify.config.set", input);
  }

  /** Subscribe links for this host's topic (`notify.subscribe_url`). */
  async getNotifySubscribeUrl(): Promise<NotifySubscribeUrl> {
    return this.call<NotifySubscribeUrl>("notify.subscribe_url", {});
  }

  // Groq key. One key per host serves dictation and the LLM; a key in config.toml wins and the
  // daemon never writes the config.

  /** Whether this host has a Groq key and its source (`groq.key.status`). Never the key. */
  async getGroqKeyStatus(): Promise<GroqKeyStatus> {
    return this.call<GroqKeyStatus>("groq.key.status", {});
  }

  /**
   * Store this host's Groq key (`groq.key.set`); `""` clears it. Fails with `conflict` when the key
   * comes from config.toml. Re-reads `host.info` afterwards, since the key turns the `dictation`
   * capability on or off, and re-sends server_info.
   */
  async setGroqKey(key: string): Promise<GroqKeyStatus> {
    const status = await this.call<GroqKeyStatus>("groq.key.set", { key });
    const welcome = this.conn.welcome;
    if (welcome) await this.refreshServerInfo(welcome);
    return status;
  }

  async getAgentSkillsStatus(): Promise<AgentSkillsStatus> {
    return AdapterDaemonClient.skillsStatus(await this.call<SkillList>("skill.list", {}));
  }

  /** Re-apply the saved selection (`skill.select` with it), installing what is missing or old. */
  async reconcileAgentSkills(): Promise<AgentSkillsStatus> {
    const list = await this.call<SkillList>("skill.list", {});
    const selection: SkillSelection = list.selection ?? { mode: "all" };
    return AdapterDaemonClient.skillsStatus(await this.call<SkillList>("skill.select", selection));
  }

  async uninstallAgentSkills(): Promise<AgentSkillsStatus> {
    return AdapterDaemonClient.skillsStatus(await this.call<SkillList>("skill.uninstall", {}));
  }

  /**
   * Removing installed skills needs the user's confirmation, as on the old
   * daemon: without every removal in `confirmedRemovals` nothing is saved.
   */
  async saveAgentSkillsSelection(
    selection: AgentSkillSelection,
    confirmedRemovals?: readonly string[],
  ): Promise<AgentSkillsSaveResult> {
    const list = await this.call<SkillList>("skill.list", {});
    const keep = (name: string) => selection.mode === "all" || selection.skills.includes(name);
    const removals = list.skills
      .filter((s) => (s.state === "installed" || s.state === "outdated") && !keep(s.name))
      .map((s) => s.name);
    const confirmed = new Set(confirmedRemovals ?? []);
    if (removals.some((name) => !confirmed.has(name))) {
      return { ...AdapterDaemonClient.skillsStatus(list), confirmationRequired: { removals } };
    }
    const saved = await this.call<SkillList>("skill.select", selection);
    return { ...AdapterDaemonClient.skillsStatus(saved), confirmationRequired: null };
  }

  /** Adopts the app's locally stored selection only when the host has none yet. */
  async importLegacyAgentSkillsSelection(selection: AgentSkillSelection) {
    const list = await this.call<SkillList>("skill.list", {});
    if (list.selection !== null) {
      return { imported: false, selection: list.selection };
    }
    const saved = await this.call<SkillList>("skill.select", selection);
    return { imported: true, selection: saved.selection ?? selection };
  }

  // ---------------------------------------------------------------- providers

  /** `provider.list`, cached per client: probing provider CLIs is slow. `refresh` re-probes. */
  private loadProviders(refresh = false): Promise<ProviderInfo[]> {
    if (refresh || !this.providerLoad) {
      const load = this.call<ProviderInfo[]>("provider.list", {}).then((list) => {
        this.providerList = list;
        this.providersFetchedAt = new Date().toISOString();
        return list;
      });
      load.catch(() => {
        if (this.providerLoad === load) this.providerLoad = null;
      });
      this.providerLoad = load;
    }
    return this.providerLoad;
  }

  private snapshotEntry(p: ProviderInfo) {
    return {
      provider: p.id,
      label: p.name,
      status: p.available ? ("ready" as const) : ("unavailable" as const),
      enabled: true,
      models: toModelDefinitions(p.id, p.models),
      modes: toModes(p.modes),
      fetchedAt: this.providersFetchedAt ?? undefined,
    };
  }

  /** Always the expanded form: no `snapshotHash`/`compactSnapshot`, so the app keeps no body cache. */
  async getProvidersSnapshot(
    options: { cwd?: string; ifNoneMatch?: string; requestId?: string } = {},
  ): Promise<Awaited<ReturnType<OldDaemonClient["getProvidersSnapshot"]>>> {
    const list = await this.loadProviders();
    return {
      ...(options.cwd ? { cwd: options.cwd } : {}),
      entries: list.map((p) => this.snapshotEntry(p)),
      generatedAt: this.providersFetchedAt ?? new Date().toISOString(),
      requestId: this.requestId(options.requestId),
    };
  }

  async refreshProvidersSnapshot(
    options: { cwd?: string; providers?: string[]; requestId?: string } = {},
  ) {
    await this.loadProviders(true);
    return { requestId: this.requestId(options.requestId), acknowledged: true };
  }

  private async providerInfo(provider: string): Promise<ProviderInfo> {
    const p = (await this.loadProviders()).find((x) => x.id === provider);
    if (!p) throw new DaemonRpcError("not_found", `Unknown provider ${provider}`);
    return p;
  }

  async listProviderModels(provider: string, options: { cwd?: string; requestId?: string } = {}) {
    const entry = this.snapshotEntry(await this.providerInfo(provider));
    return {
      provider,
      models: entry.models,
      error: null,
      fetchedAt: entry.fetchedAt ?? new Date().toISOString(),
      requestId: this.requestId(options.requestId),
    };
  }

  async listProviderModes(provider: string, options: { cwd?: string; requestId?: string } = {}) {
    const entry = this.snapshotEntry(await this.providerInfo(provider));
    return {
      provider,
      modes: entry.modes,
      error: null,
      fetchedAt: entry.fetchedAt ?? new Date().toISOString(),
      requestId: this.requestId(options.requestId),
    };
  }

  async listAvailableProviders(options: { requestId?: string } = {}) {
    const list = await this.loadProviders();
    return {
      providers: list.map((p) => ({ provider: p.id, available: p.available, error: null })),
      error: null,
      fetchedAt: this.providersFetchedAt ?? new Date().toISOString(),
      requestId: this.requestId(options.requestId),
    };
  }

  // ---------------------------------------------------------------- files

  /**
   * The workspace and workspace-relative path for an old `(cwd, path)` pair.
   * The app sends paths relative to `cwd` (`.` or empty for `cwd` itself),
   * absolute ones (the file preview), and `~` ones with `cwd: "~"`. The Rust
   * daemon serves files only inside a workspace, so the path is made absolute
   * and looked up in the deepest workspace that contains it; anything outside
   * every workspace is `forbidden` here rather than a wrong relative path.
   */
  private async fileTarget(
    cwd: string,
    path: string,
  ): Promise<{ workspaceId: string; rel: string }> {
    const trimmed = path.trim();
    const home = (p: string) => p === "~" || p.startsWith("~/");
    let abs: string;
    if (home(trimmed) || isAbsolutePath(trimmed)) {
      abs = await this.expandHome(trimmed);
    } else {
      const base = await this.expandHome(cwd.trim());
      abs = base && isAbsolutePath(base) ? `${normalizePath(base)}/${trimmed}` : "";
    }
    if (!abs) {
      throw new DaemonRpcError(
        "bad_request",
        `Cannot resolve ${path} against ${cwd}: the host's home directory is unknown`,
      );
    }
    abs = lexicalPath(abs);
    const ws =
      deepestWorkspace(this.workspaces.items.values(), abs) ??
      deepestWorkspace(await this.call<Workspace[]>("workspace.list", {}), abs);
    if (!ws)
      throw new DaemonRpcError("forbidden", `${path} is outside every workspace on this host`);
    const root = lexicalPath(ws.path);
    return {
      workspaceId: ws.id,
      rel: abs === root ? "" : abs.slice(root === "/" ? 1 : root.length + 1),
    };
  }

  /** Like the old client: the listing itself, throwing when the directory cannot be listed. */
  async listDirectory(cwd: string, path: string, _requestId?: string) {
    const { workspaceId, rel } = await this.fileTarget(cwd, path);
    const entries = await this.call<FileEntry[]>("file.list", {
      workspace_id: workspaceId,
      ...(rel ? { path: rel } : {}),
    });
    return {
      path,
      entries: entries.map((e) => ({
        name: e.name,
        path: e.path,
        kind: e.kind === "dir" ? ("directory" as const) : ("file" as const),
        size: e.size,
        modifiedAt: iso(e.mtime),
      })),
    };
  }

  async readFile(
    cwd: string,
    path: string,
    _requestId?: string,
    maxBytes?: number,
    timeout?: number,
  ): Promise<FileReadResult> {
    const { workspaceId, rel } = await this.fileTarget(cwd, path);
    let r: FileContent;
    try {
      r = await this.call<FileContent>(
        "file.read",
        { workspace_id: workspaceId, path: rel },
        timeout || undefined,
      );
    } catch (error) {
      // file.read stops at 5 MiB; larger files come in file.download chunks.
      if (!isCode(error, "bad_request")) throw error;
      return this.downloadFile(workspaceId, rel, path, maxBytes, timeout);
    }
    const bytes =
      r.text !== undefined ? new TextEncoder().encode(r.text) : decodeBase64(r.base64 ?? "");
    const mime =
      r.text !== undefined ? "text/plain" : (imageMime(rel) ?? "application/octet-stream");
    return {
      bytes:
        maxBytes !== undefined && bytes.length > maxBytes ? bytes.subarray(0, maxBytes) : bytes,
      mime,
      size: r.size,
      path,
      kind: fileKind(r.text !== undefined, mime),
      modifiedAt: iso(r.mtime),
    };
  }

  /** The whole file (up to `maxBytes`) in 4 MiB `file.download` chunks. */
  private async downloadFile(
    workspaceId: string,
    rel: string,
    path: string,
    maxBytes: number | undefined,
    timeout: number | undefined,
  ): Promise<FileReadResult> {
    const chunks: Uint8Array[] = [];
    let offset = 0;
    let size = 0;
    const limit = maxBytes ?? Number.POSITIVE_INFINITY;
    for (;;) {
      const c = await this.call<FileChunk>(
        "file.download",
        { workspace_id: workspaceId, path: rel, offset },
        timeout || undefined,
      );
      const bytes = decodeBase64(c.base64);
      chunks.push(bytes);
      offset += bytes.length;
      size = c.size;
      if (c.eof || bytes.length === 0 || offset >= limit) break;
    }
    const all = new Uint8Array(offset);
    let at = 0;
    for (const c of chunks) {
      all.set(c, at);
      at += c.length;
    }
    const stat = await this.statEntry(workspaceId, rel).catch(() => undefined);
    const mime = imageMime(rel) ?? "application/octet-stream";
    return {
      bytes: all.length > limit ? all.subarray(0, limit) : all,
      mime,
      size,
      path,
      kind: mime.startsWith("image/") ? "image" : "binary",
      modifiedAt: iso(stat?.mtime),
    };
  }

  /** One entry from its parent's `file.list`; undefined when it does not exist. */
  private async statEntry(workspaceId: string, rel: string): Promise<FileEntry | undefined> {
    const slash = rel.lastIndexOf("/");
    const parent = slash < 0 ? "" : rel.slice(0, slash);
    try {
      const entries = await this.call<FileEntry[]>("file.list", {
        workspace_id: workspaceId,
        ...(parent ? { path: parent } : {}),
      });
      return entries.find((e) => e.path === rel || e.name === rel.slice(slash + 1));
    } catch (error) {
      if (isCode(error, "not_found")) return undefined;
      throw error;
    }
  }

  private static fileVersion(cwd: string, path: string, r: FileContent): FileVersion {
    const mime =
      r.text !== undefined ? "text/plain" : (imageMime(path) ?? "application/octet-stream");
    return {
      status: "ready",
      cwd,
      path,
      size: r.size,
      modifiedAt: iso(r.mtime),
      kind: fileKind(r.text !== undefined, mime),
      mimeType: mime,
    };
  }

  /**
   * The `fs.file` topic: its snapshot and deltas are file.read results, and it
   * closes with `not_found` when the file is deleted.
   */
  observeFile(input: {
    cwd: string;
    path: string;
    signal?: AbortSignal;
  }): OwnedSubscription<{ initial: FileVersion; requestId: string }> {
    let handle: { close(): void } | null = null;
    const ctl = this.own<{ initial: FileVersion; requestId: string }>(
      () => handle?.close(),
      input.signal,
    );
    const rid = this.requestId();
    const { cwd, path } = input;
    let started = false;
    const deliver = (version: FileVersion) => {
      if (ctl.released) return;
      if (!started) {
        started = true;
        ctl.snapshot({ initial: version, requestId: rid });
        return;
      }
      ctl.update({
        type: "fs.file.update",
        payload: { subscriptionId: ctl.subscription.subscriptionId ?? "", version },
      });
    };
    this.fileTarget(cwd, path).then(
      ({ workspaceId, rel }) => {
        if (ctl.released) return;
        handle = this.conn.subscribe(
          "fs.file",
          { workspace_id: workspaceId, path: rel },
          {
            snapshot: (value) =>
              deliver(AdapterDaemonClient.fileVersion(cwd, path, value as FileContent)),
            delta: (value) =>
              deliver(AdapterDaemonClient.fileVersion(cwd, path, value as FileContent)),
            closed: (error) =>
              deliver(
                error.code === "not_found"
                  ? { status: "missing", cwd, path }
                  : { status: "error", cwd, path, error: error.message },
              ),
          },
          { host: this.host },
        );
        return undefined;
      },
      (error) => ctl.fail(error),
    );
    return ctl.subscription;
  }

  async subscribeFile(
    input: { cwd: string; path: string; signal?: AbortSignal },
    onUpdate: (version: FileVersion) => void,
  ) {
    const subscription = this.observeFile(input);
    const first = await subscription.ready;
    let seenFirst = false;
    subscription.subscribe({
      snapshot: (snapshot) => {
        // The first delivery is `initial`; a later one (re-delivery) is an update.
        if (!seenFirst) {
          seenFirst = true;
          return;
        }
        onUpdate(snapshot.initial);
      },
      update: (message) => {
        if (message.type === "fs.file.update") onUpdate(message.payload.version);
      },
    });
    return {
      initial: first.initial,
      subscription,
      unsubscribe: () => subscription.release(),
    };
  }

  /**
   * Compare-and-write: stat, then `file.write` (or `file.upload` over 5 MiB).
   * The check is not atomic; the daemon has no `if_mtime` on writes yet.
   */
  async writeFile(input: {
    cwd: string;
    path: string;
    content: string;
    contentEncoding?: "utf-8" | "base64";
    expectedModifiedAt: string;
    expectedRevision?: string;
  }): Promise<FileWriteResult> {
    const { cwd, path } = input;
    try {
      const { workspaceId, rel } = await this.fileTarget(cwd, path);
      const base64 = input.contentEncoding === "base64";
      const bytes = base64 ? decodeBase64(input.content) : new TextEncoder().encode(input.content);
      // The daemon checks the mtime and renames under one lock; a mismatch is `conflict`.
      const if_mtime = Date.parse(input.expectedModifiedAt);
      try {
        if (bytes.length > FILE_WRITE_MAX) {
          await this.upload(
            { workspace_id: workspaceId, path: rel, overwrite: true, if_mtime },
            bytes,
          );
        } else {
          await this.call("file.write", {
            workspace_id: workspaceId,
            path: rel,
            if_mtime,
            ...(base64 ? { base64: input.content } : { text: input.content }),
          });
        }
      } catch (error) {
        if (!isCode(error, "conflict")) throw error;
        const data = (error as DaemonRpcError).data as
          | { mtime: number; size: number }
          | { missing: true };
        return {
          status: "conflict",
          version:
            "missing" in data
              ? { status: "missing", cwd, path }
              : { status: "ready", cwd, path, size: data.size, modifiedAt: iso(data.mtime) },
        };
      }
      const after = await this.statEntry(workspaceId, rel);
      return { status: "written", modifiedAt: iso(after?.mtime), size: after?.size ?? 0 };
    } catch (error) {
      return { status: "error", error: errorMessage(error) };
    }
  }

  /**
   * `file.upload`: bytes on the returned channel, `END` last, then `file.upload.finish`.
   * Without `workspace_id` the file is staged for attachments.
   */
  private async upload(params: Record<string, unknown>, bytes: Uint8Array) {
    const started = await this.call<{ upload: string; channel: number }>("file.upload", {
      ...params,
      size: bytes.length,
    });
    for (let at = 0; at < bytes.length; at += UPLOAD_CHUNK) {
      this.conn.upload(started.channel, bytes.subarray(at, at + UPLOAD_CHUNK), false);
    }
    this.conn.upload(started.channel, new Uint8Array(0), true);
    const done = await this.call<{ path: string; size: number }>("file.upload.finish", {
      upload: started.upload,
    });
    return { upload: started.upload, ...done };
  }

  private async entryOp<T extends object>(
    cwd: string,
    path: string,
    run: (workspaceId: string, rel: string) => Promise<T>,
    failed: T,
  ): Promise<T & { success: boolean; error: string | null; requestId: string }> {
    const requestId = this.requestId();
    try {
      const { workspaceId, rel } = await this.fileTarget(cwd, path);
      return { ...(await run(workspaceId, rel)), success: true, error: null, requestId };
    } catch (error) {
      return { ...failed, success: false, error: errorMessage(error), requestId };
    }
  }

  async createFileEntry(input: {
    cwd: string;
    parentPath: string;
    name: string;
    kind: "file" | "directory";
  }) {
    const base = { cwd: input.cwd, parentPath: input.parentPath };
    return this.entryOp(
      input.cwd,
      input.parentPath,
      async (workspaceId, parent) => {
        const e = await this.call<FileEntry>("fs.entry.create", {
          workspace_id: workspaceId,
          path: parent ? `${parent}/${input.name}` : input.name,
          kind: input.kind === "directory" ? "dir" : "file",
        });
        return { ...base, path: e.path as string | null };
      },
      { ...base, path: null },
    );
  }

  async renameFileEntry(input: { cwd: string; path: string; name: string }) {
    const base = { cwd: input.cwd, path: input.path };
    return this.entryOp(
      input.cwd,
      input.path,
      async (workspaceId, rel) => {
        const slash = rel.lastIndexOf("/");
        const e = await this.call<FileEntry>("fs.entry.rename", {
          workspace_id: workspaceId,
          path: rel,
          to: slash < 0 ? input.name : `${rel.slice(0, slash)}/${input.name}`,
        });
        return { ...base, renamedPath: e.path as string | null };
      },
      { ...base, renamedPath: null },
    );
  }

  async duplicateFileEntry(input: { cwd: string; path: string }) {
    const base = { cwd: input.cwd, path: input.path };
    return this.entryOp(
      input.cwd,
      input.path,
      async (workspaceId, rel) => {
        const e = await this.call<FileEntry>("fs.entry.duplicate", {
          workspace_id: workspaceId,
          path: rel,
        });
        return { ...base, duplicatedPath: e.path as string | null };
      },
      { ...base, duplicatedPath: null },
    );
  }

  async deleteFileEntry(input: { cwd: string; path: string }) {
    const base = { cwd: input.cwd, path: input.path };
    return this.entryOp(
      input.cwd,
      input.path,
      async (workspaceId, rel) => {
        await this.call("fs.entry.delete", {
          workspace_id: workspaceId,
          path: rel,
        });
        return base;
      },
      base,
    );
  }

  /**
   * `file.download_token`: a single-use token (5 min) for the daemon's
   * `/api/files/download?token=…`, which the app builds from the host's HTTP base.
   */
  async requestDownloadToken(cwd: string, path: string, requestId?: string) {
    const rid = this.requestId(requestId);
    try {
      const { workspaceId, rel } = await this.fileTarget(cwd, path);
      const t = await this.call<{
        token: string;
        file_name: string;
        mime_type: string;
        size: number;
      }>("file.download_token", {
        workspace_id: workspaceId,
        path: rel,
      });
      return {
        cwd,
        path,
        token: t.token,
        fileName: t.file_name,
        mimeType: t.mime_type,
        size: t.size,
        error: null,
        requestId: rid,
      };
    } catch (error) {
      return {
        cwd,
        path,
        token: null,
        fileName: null,
        mimeType: null,
        size: null,
        error: errorMessage(error),
        requestId: rid,
      };
    }
  }

  /**
   * Attachments: `file.upload` without a workspace stages the file under the daemon's home;
   * `file.upload.finish` returns its absolute path, which the agent reads.
   */
  async uploadFile(input: {
    fileName: string;
    mimeType: string;
    bytes: Uint8Array | ArrayBuffer;
    requestId?: string;
  }): ReturnType<OldDaemonClient["uploadFile"]> {
    const requestId = this.requestId(input.requestId);
    const bytes = input.bytes instanceof Uint8Array ? input.bytes : new Uint8Array(input.bytes);
    try {
      const { upload, path, size } = await this.upload({ path: input.fileName }, bytes);
      return {
        requestId,
        file: {
          type: "uploaded_file",
          id: upload,
          fileName: input.fileName,
          mimeType: input.mimeType,
          size,
          path,
        },
        error: null,
      };
    } catch (error) {
      return { requestId, file: null, error: errorMessage(error) };
    }
  }

  /**
   * With `cwd`: files in that workspace (`file.search`, which returns files only).
   * Without: directories for adding a project (`fs.suggest`).
   */
  async getDirectorySuggestions(
    options: {
      query: string;
      limit?: number;
      cwd?: string;
      includeFiles?: boolean;
      includeDirectories?: boolean;
      matchMode?: "fuzzy" | "suffix";
    },
    requestId?: string,
  ) {
    const rid = this.requestId(requestId);
    try {
      if (options.cwd) {
        if (options.includeFiles === false)
          return { directories: [], entries: [], error: null, requestId: rid };
        const workspaceId = await this.workspaceIdFor(options.cwd);
        const paths = await this.call<string[]>("file.search", {
          workspace_id: workspaceId,
          query: options.query,
          ...(options.limit ? { limit: options.limit } : {}),
        });
        return {
          directories: [],
          entries: paths.map((path) => ({ path, kind: "file" as const })),
          error: null,
          requestId: rid,
        };
      }
      const dirs = await this.call<DirSuggestion[]>("fs.suggest", {
        query: options.query,
        ...(options.limit ? { limit: Math.min(options.limit, 100) } : {}),
      });
      return {
        directories: dirs.map((d) => d.path),
        entries: dirs.map((d) => ({ path: d.path, kind: "directory" as const })),
        error: null,
        requestId: rid,
      };
    } catch (error) {
      return { directories: [], entries: [], error: errorMessage(error), requestId: rid };
    }
  }

  // ---------------------------------------------------------------- scripts

  private scriptPayload(workspaceId: string, s: ScriptInfo) {
    // The newest exited run of this script, for its exit code.
    let last: Terminal | undefined;
    for (const t of this.terminals.items.values()) {
      if (
        t.workspace_id === workspaceId &&
        t.script === s.name &&
        (!last || t.created_at > last.created_at)
      )
        last = t;
    }
    return {
      scriptName: s.name,
      type: "script" as const,
      hostname: "",
      port: null,
      proxyUrl: null,
      lifecycle: s.terminal_id ? ("running" as const) : ("stopped" as const),
      health: null,
      exitCode: s.terminal_id ? null : (last?.exit_code ?? null),
      terminalId: s.terminal_id ?? null,
    };
  }

  private async scripts(workspaceId: string) {
    const list = await this.call<ScriptInfo[]>("script.list", { workspace_id: workspaceId });
    return list.map((s) => this.scriptPayload(workspaceId, s));
  }

  async listWorkspaceScripts(workspaceId: string, requestId?: string) {
    const rid = this.requestId(requestId);
    try {
      return { requestId: rid, workspaceId, scripts: await this.scripts(workspaceId), error: null };
    } catch (error) {
      return { requestId: rid, workspaceId, error: errorMessage(error) };
    }
  }

  async startWorkspaceScript(workspaceId: string, scriptName: string, requestId?: string) {
    const rid = this.requestId(requestId);
    try {
      const t = await this.call<Terminal>("script.start", {
        workspace_id: workspaceId,
        name: scriptName,
      });
      return { requestId: rid, workspaceId, scriptName, terminalId: t.id, error: null };
    } catch (error) {
      return {
        requestId: rid,
        workspaceId,
        scriptName,
        terminalId: null,
        error: errorMessage(error),
      };
    }
  }

  private async scriptOperation(
    method: "script.start" | "script.stop",
    workspaceId: string,
    scriptName: string,
    requestId?: string,
  ) {
    const rid = this.requestId(requestId);
    try {
      await this.call<Terminal>(method, { workspace_id: workspaceId, name: scriptName });
      const scripts = await this.scripts(workspaceId);
      return {
        requestId: rid,
        workspaceId,
        scriptName,
        script: scripts.find((s) => s.scriptName === scriptName) ?? null,
        scripts,
        error: null,
      };
    } catch (error) {
      return { requestId: rid, workspaceId, scriptName, error: errorMessage(error) };
    }
  }

  async startWorkspaceScriptWithStatus(
    workspaceId: string,
    scriptName: string,
    requestId?: string,
  ) {
    return this.scriptOperation("script.start", workspaceId, scriptName, requestId);
  }

  async stopWorkspaceScript(workspaceId: string, scriptName: string, requestId?: string) {
    return this.scriptOperation("script.stop", workspaceId, scriptName, requestId);
  }

  /**
   * While anyone observes events, watch the terminals collection and push a
   * `script_status_update` when a script's terminal starts or exits. The Rust
   * daemon has no script event; a script run is a terminal with `script` set.
   */
  private watchScripts(): () => void {
    if (!this.scriptWatch) {
      const release = this.terminals.acquire();
      const off = this.terminals.onChange((change) => {
        const t = changedItem(change);
        if (!t?.script) return;
        if (change.kind === "upsert" && change.prev && change.prev.running === t.running) return;
        void this.scripts(t.workspace_id).then(
          (scripts) =>
            this.dispatch({
              type: "script_status_update",
              payload: { workspaceId: t.workspace_id, scripts },
            }),
          (error) => this.logger.warn({ err: error }, "script status refresh failed"),
        );
      });
      this.scriptWatch = { users: 0, stop: () => (off(), release()) };
    }
    const watch = this.scriptWatch;
    watch.users++;
    return () => {
      if (--watch.users > 0 || this.scriptWatch !== watch) return;
      this.scriptWatch = null;
      watch.stop();
    };
  }

  // ---------------------------------------------------------------- dictation

  async startDictationStream(dictationId: string, format: string): Promise<void> {
    const started = this.call<{ session: string; channel: number }>("dictation.start", {
      mime: format,
    });
    // Chunks are chained on this promise so uploads keep their order.
    started.catch(() => undefined);
    this.dictation.set(dictationId, { chain: started });
    await started;
  }

  sendDictationStreamChunk(
    dictationId: string,
    _seq: number,
    audio: string,
    _format: string,
  ): void {
    const s = this.dictation.get(dictationId);
    if (!s) throw new DaemonRpcError("not_found", `No dictation stream ${dictationId}`);
    s.chain = s.chain.then((started) => {
      this.conn.upload(started.channel, decodeBase64(audio), false);
      return started;
    });
  }

  async finishDictationStream(
    dictationId: string,
    _finalSeq: number,
  ): Promise<{ dictationId: string; text: string }> {
    const s = this.dictation.get(dictationId);
    if (!s) throw new DaemonRpcError("not_found", `No dictation stream ${dictationId}`);
    this.dictation.delete(dictationId);
    const started = await s.chain;
    this.conn.upload(started.channel, new Uint8Array(0), true);
    const r = await this.call<{ text: string }>("dictation.finish", { session: started.session });
    return { dictationId, text: r.text };
  }

  cancelDictationStream(dictationId: string): void {
    const s = this.dictation.get(dictationId);
    if (!s) return;
    this.dictation.delete(dictationId);
    s.chain
      .then((started) => this.call("dictation.cancel", { session: started.session }))
      .catch((error) => this.logger.warn({ err: error }, "dictation cancel failed"));
  }
}

export interface DiffReady {
  phase: "ready";
  revision: number;
  resolved: { baseSha: string; headSha: string; mergeBaseSha: string };
  diffTooLarge: boolean;
  files: ReturnType<typeof toParsedDiffFile>[];
}

/** The agent settings of a create request: each top-level option wins over `config`. */
function createAgentSettings(options: CreateAgentRequestOptions) {
  return {
    model: options.model ?? options.config?.model,
    thinking: options.thinkingOptionId ?? options.config?.thinkingOptionId,
    mode: options.modeId ?? options.config?.modeId,
    title: options.title ?? options.config?.title,
  };
}

function wantsArchived(options: FetchAgentsOptions | undefined): boolean {
  const f = options?.filter;
  return f?.includeArchived === true || f?.archived === true || options?.scope === "all";
}

installAbsent(AdapterDaemonClient.prototype);
installUnsupported(AdapterDaemonClient.prototype);

/**
 * The app's view of the client: the adapter's own members, plus every other
 * old-client member with its old signature. Those are installed at runtime by
 * ./unsupported and fail with "not supported by this host".
 */
export interface DaemonClient
  extends AdapterDaemonClient, Omit<OldDaemonClient, keyof AdapterDaemonClient> {}
export const DaemonClient = AdapterDaemonClient as unknown as {
  new (config: DaemonClientConfig): DaemonClient;
  prototype: DaemonClient;
};

type CreationPhase = CreationSnapshot["phase"];

/**
 * The old daemon streamed creation progress; the Rust calls answer once, so
 * the adapter reports the phases itself as each call returns.
 */
function creationProgress(
  kind: CreationSnapshot["kind"],
  idempotencyKey: string,
  onEvent: ((snapshot: CreationSnapshot) => void) | undefined,
): (phase: CreationPhase, fields: Partial<CreationSnapshot>) => void {
  let revision = 0;
  return (phase, fields) => {
    if (!onEvent) return;
    revision += 1;
    onEvent({
      kind,
      idempotencyKey,
      revision,
      phase,
      workspaceId: null,
      agentId: null,
      error: null,
      ...fields,
    });
  };
}
