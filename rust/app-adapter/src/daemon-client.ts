// Drop-in DaemonClient for the app that speaks the Rust daemon protocol
// (rust/API.md). Public names and signatures follow
// packages/client/src/daemon-client.ts for the methods the app's core loop
// uses; everything else is installed by ./unsupported and fails with a clear
// "not supported by this host" error.

import type {
  AgentPermissionRequest,
  AgentPermissionResponse,
  AgentProvider,
} from "@getpaseo/protocol/agent-types";
import type { HostDirectory } from "@getpaseo/protocol/hosts";
import type {
  AgentBackgroundWorkItemPayload,
  AgentConfigApply,
  AgentProfile,
  AgentSkillSelection,
  AgentSkillsSaveResult,
  AgentSkillsStatus,
  AgentSnapshotPayload,
  CreationSnapshot,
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
  AgentProviderSwitchError,
  createHelloRejectedError,
  type DaemonAuthFailureReason,
  DaemonAuthenticationError,
  DaemonConnectionError,
  type DaemonHelloRejection,
  DaemonHelloRejectedError,
  DaemonRpcError,
  getDaemonAuthFailureReason,
  getDaemonHelloRejection,
  normalizeHelloRejection,
  notSupported,
} from "./errors";
import {
  iso,
  toAgentSnapshot,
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
  toUsageReportEntry,
  toWorkspaceDescriptor,
} from "./map";
import { createOwned, type OwnedController, type OwnedSubscription } from "./owned";
import type { DaemonTransport, DaemonTransportFactory, WebSocketFactory } from "./transport-types";
import type {
  CreateAgentRequestOptions,
  CreateWorkspaceRequestOptions,
  FetchAgentHistoryOptions,
  OldDaemonClient,
  OldDaemonClientConfig,
} from "./old-client";
import { installAbsent } from "./absent";
import { installUnsupported } from "./unsupported";
import {
  SUBAGENT_EPOCH,
  subagentSeq,
  toSubagentDescriptor,
  toSubagentTimelineItem,
  type WireSubagentList,
  type WireSubagentTimeline,
} from "./subagents";
import { createWebSocketTransportFactory, defaultWebSocketFactory } from "./websocket-transport";
import type {
  Agent,
  Attention,
  BackgroundTask,
  CollectionDelta,
  AttentionKind,
  GroqKeyStatus,
  NotifyConfig,
  NotifySubscribeUrl,
  ProjectTrust,
  PermissionRow,
  GitBranches,
  SkillList,
  SkillSelection,
  CommandsList,
  DaemonStatus,
  ProviderInfo,
  ProviderProfile,
  ProviderSession,
  GitDiffFile,
  GitLogEntry,
  GitStatus,
  HostInfo,
  HostInfoResult,
  PluginInfo,
  Project,
  Terminal,
  UsageReportWire,
  Welcome,
  Workspace,
} from "./wire";

export {
  AgentProviderSwitchError,
  createHelloRejectedError,
  DaemonAuthenticationError,
  DaemonConnectionError,
  type DaemonHelloRejection,
  DaemonHelloRejectedError,
  DaemonRpcError,
  getDaemonAuthFailureReason,
  getDaemonHelloRejection,
  normalizeHelloRejection,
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
  /** How often open background work observations re-list `agent.tasks`; default 5 s. */
  backgroundWorkPollMs?: number;
}

type Outbound<T extends SessionOutboundMessage["type"]> = Extract<
  SessionOutboundMessage,
  { type: T }
>;

/** Rust-only: one host's calls and subscriptions, for the app's subscription store. */
export interface RustTopicSource {
  subscribe(
    topic: string,
    params: unknown,
    handlers: {
      snapshot(value: unknown, info: { resumed: boolean; seq?: number }): void;
      delta(value: unknown): void;
      binary?(payload: Uint8Array): void;
      closed(error: Error): void;
      /** The socket dropped; the connection resubscribes after it reconnects. */
      interrupted?(error: Error): void;
      /** No reconnect is coming (auth failure, version mismatch) or the client was disposed. */
      stalled?(error: Error): void;
    },
    /** `resume: false`: the params (a function, read on every send) carry the resume point. */
    options?: { from?: number; resume?: boolean },
  ): { close(): void };
  /** `timeoutMs` replaces the connection's default call timeout (`project.clone` runs long). */
  call(method: string, params: unknown, options?: { timeoutMs?: number }): Promise<unknown>;
  /** `listener(method, params)` after each call of this client succeeds. */
  onCalled(listener: (method: string, params: unknown) => void): () => void;
  /**
   * The name the daemon knows this client by (welcome `caller`, the token's name), which it
   * records as the author of the client's posts, checkpoints and prompts. Null before a welcome.
   */
  callerName(): string | null;
}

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
export interface FetchAgentResult {
  agent: AgentSnapshotPayload;
  project: ProjectPlacementPayload | null;
}
export interface FetchAgentOptions {
  agentId: string;
  requestId?: string;
  timeout?: number;
}
export interface AgentMessageReceipt {
  deliveryStatus?: "queued";
  activeTurnBehavior?: string;
  guidance?: string;
}
interface ListCommandsDraft {
  provider: string;
  cwd: string;
}
interface ListCommandsInput {
  agentId: string;
  requestId?: string;
  draftConfig?: ListCommandsDraft;
}
// The old client's two call shapes: an options object, or an agent id with a request id or options.
function listCommandsInput(
  input: string | ListCommandsInput,
  legacy?: string | Omit<ListCommandsInput, "agentId">,
): ListCommandsInput {
  if (typeof input !== "string") return input;
  if (typeof legacy === "string") return { agentId: input, requestId: legacy };
  return { agentId: input, ...legacy };
}
export interface SwitchAgentProviderOptions {
  provider: string;
  model?: string | null;
  modeId?: string | null;
  thinkingOptionId?: string | null;
  providerOptions?: Record<string, unknown>;
  text: string;
  messageId?: string;
  images?: Array<{ data: string; mimeType: string }>;
  attachments?: unknown[];
  activeTurnBehavior?: "queue";
}
export interface SwitchAgentProviderResult {
  agent?: AgentSnapshotPayload;
  deliveryStatus?: "queued";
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
// The app imports these names; the adapter has no implementation behind them,
// so they keep the old client's shapes.
export type {
  CreateAgentRequestOptions,
  CreateWorkspaceRequestOptions,
  FileReadResult,
  AgentForkContextOptions,
  AgentTimelinePromptIndexPayload,
  AgentTimelineSearchOptions,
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

/** An old `agent_stream` payload. The adapter sends none: Rust builds read `agent.timeline`. */
interface StreamMessage {
  type: "agent_stream";
  payload: {
    agentId: string;
    event: Record<string, unknown> & { type: string };
    timestamp: string;
    seq?: number;
    epoch?: string;
  };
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

/**
 * The old client sends `expectedProvider` so a host that switched the agent's provider meanwhile
 * refuses the change. The Rust daemon has no provider switch, so the provider cannot have moved.
 */
interface ProviderGuard {
  expectedProvider?: string;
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

// Provider subagents; see the "provider subagents" section of DaemonClient.
type ProviderSubagentListPayload = Awaited<ReturnType<OldDaemonClient["listProviderSubagents"]>>;
type ProviderSubagentTimelinePayload = Awaited<
  ReturnType<OldDaemonClient["fetchProviderSubagentTimeline"]>
>;
type FetchProviderSubagentTimelineOptions = NonNullable<
  Parameters<OldDaemonClient["fetchProviderSubagentTimeline"]>[2]
>;
const SUBAGENT_POLL_ACTIVE_MS = 2_500;
const SUBAGENT_POLL_IDLE_MS = 15_000;
const SUBAGENT_WATCH_MS = 30 * 60_000;
/** Pages of 1000 rows one poll pushes per subagent; the panel refetches past that. */
const SUBAGENT_PUSH_PAGES = 5;

interface SubagentWatch {
  parentAgentId: string;
  provider: string | null;
  cwd: string | null;
  /** Each listed subagent's descriptor as last sent, by id. */
  known: Map<string, string>;
  /** Index of the last item sent per subagent whose timeline the app fetched; -1 for none. */
  timelines: Map<string, number>;
  active: boolean;
  /** When the app last listed or fetched; polling stops SUBAGENT_WATCH_MS later. */
  askedAt: number;
  timer?: ReturnType<typeof setTimeout>;
  stop: () => void;
}

function finishStatus(status: string): WaitForFinishResult["status"] {
  if (status === "error") return "error";
  if (status === "blocked") return "permission";
  return status === "running" || status === "starting" ? "timeout" : "idle";
}

function skillsState(notInstalled: boolean, opCount: number): AgentSkillsStatus["state"] {
  if (notInstalled) return "not-installed";
  return opCount > 0 ? "drift" : "up-to-date";
}

/** `file.upload` sends bytes in chunks of this size. */
const UPLOAD_CHUNK = 256 * 1024;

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
  /**
   * Routed only: whether the origin can reach `host`, from the origin's `hosts` topic. `null`
   * until the first snapshot. The origin's socket staying up says nothing about the member
   * behind it, so a routed client reports itself disconnected while this is false.
   */
  private routeReachable: boolean | null = null;
  private readonly routeListeners = new Set<(s: ConnectionState) => void>();
  private routeWaiters: (() => void)[] = [];
  private serverInfo: ServerInfoStatusPayload | null = null;
  private hostInfo: HostInfoResult | null = null;
  private serverInfoLoad: Promise<void> | null = null;
  private commandsRequests = 0;
  private disposed = false;
  /** The host's home directory, learned from `fs.suggest` for `~` paths; "" when unknown. */
  private readonly detach: (() => void)[] = [];

  private readonly eventHandlers = new Set<DaemonEventHandler>();
  private readonly rawHandlers = new Set<(message: SessionOutboundMessage) => void>();
  private readonly typedHandlers = new Map<
    string,
    Set<(message: SessionOutboundMessage) => void>
  >();
  /** Agents each `archiveWorkspace` archived, for `undoWorkspaceArchive`. */
  private readonly archivedWorkspaceAgents = new Map<string, string[]>();
  /** Stops for everything this client holds open, so `close()` ends them on a shared connection. */
  private readonly live = new Set<() => void>();
  private readonly eventFeeds = new Set<OwnedController<unknown>>();
  /** Open observeAgentBackgroundWork feeds; see pollBackgroundWork. */
  private readonly workFeeds = new Set<OwnedController<unknown>>();
  /** Agents the app listed while a feed was open, with the items last sent for each. */
  private readonly workAgents = new Map<string, string>();
  /** When the adapter first saw each task, by `${agentId}\n${taskId}`: RS reports no start time. */
  private readonly workSeen = new Map<string, string>();
  private workTimer: ReturnType<typeof setTimeout> | undefined;
  private readonly workPollMs: number;
  /** See RustTopicSource.onCalled. */
  private readonly callListeners = new Set<(method: string, params: unknown) => void>();
  private topicSource: RustTopicSource | null = null;
  private readonly dictation = new Map<string, DictationSession>();
  private providerLoad: Promise<ProviderInfo[]> | null = null;
  private providerList: ProviderInfo[] | null = null;
  private providersFetchedAt: string | null = null;
  /** `git.commit.diff` results by workspace and sha, oldest first; see commitDiff. */
  private readonly commitDiffs = new Map<string, Promise<{ files: GitDiffFile[] }>>();

  constructor(config: DaemonClientConfig) {
    this.workPollMs = config.backgroundWorkPollMs ?? 5_000;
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
      this.watchRoute(route.host);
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
    this.detach.push(
      this.conn.onWelcome((welcome) => {
        this.serverInfoLoad = this.refreshServerInfo(welcome);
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
    await this.routeKnown();
    const unreachable = this.unreachable();
    if (unreachable) throw new DaemonConnectionError(unreachable);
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
    if (this.ownsConnection) this.conn.close();
  }

  ensureConnected(_options?: { verify?: boolean }): void {
    this.conn.ensureConnected();
  }

  /** Follow the origin's `hosts` topic for whether `host` is reachable through it. */
  private watchRoute(host: string): void {
    const reachable = new Map<string, boolean>();
    const settle = () => {
      const next = reachable.get(host) ?? false;
      if (next === this.routeReachable) return;
      this.routeReachable = next;
      const waiters = this.routeWaiters;
      this.routeWaiters = [];
      for (const w of waiters) w();
      const state = this.getConnectionState();
      for (const l of this.routeListeners) l(state);
    };
    const sub = this.conn.subscribe(
      "hosts",
      {},
      {
        snapshot: (value) => {
          reachable.clear();
          for (const h of (Array.isArray(value) ? value : []) as HostInfo[])
            reachable.set(h.id, h.reachable);
          settle();
        },
        delta: (value) => {
          const d = value as CollectionDelta<HostInfo>;
          if (d.op === "upsert") reachable.set(d.item.id, d.item.reachable);
          else reachable.delete(d.id);
          settle();
        },
        // A host outside a cluster refuses the topic: nothing to wait for.
        closed: () => {
          const waiters = this.routeWaiters;
          this.routeWaiters = [];
          for (const w of waiters) w();
        },
      },
    );
    this.detach.push(() => {
      sub.close();
      for (const w of this.routeWaiters) w();
      this.routeWaiters = [];
    });
  }

  /** Routed: wait (briefly) for the first word on whether the origin reaches the host. */
  private routeKnown(timeoutMs = 5_000): Promise<void> {
    if (this.host === undefined || this.routeReachable !== null) return Promise.resolve();
    let timer: ReturnType<typeof setTimeout> | undefined;
    const known = new Promise<void>((resolve) => this.routeWaiters.push(resolve));
    const late = new Promise<void>((resolve) => {
      timer = setTimeout(resolve, timeoutMs);
    });
    return Promise.race([known, late]).finally(() => clearTimeout(timer));
  }

  private unreachable(): string | null {
    return this.host !== undefined && this.routeReachable === false
      ? `Host ${this.host} is not reachable from the host this app is connected to`
      : null;
  }

  setReconnectEnabled(enabled: boolean): void {
    if (this.ownsConnection) this.conn.setReconnect(enabled);
  }

  getConnectionState(): ConnectionState {
    return this.routed(this.conn.getState());
  }

  /** A routed client is connected only while its origin is and reaches the host. */
  private routed(state: ConnectionState): ConnectionState {
    const unreachable = this.unreachable();
    return state.status === "connected" && unreachable
      ? { status: "disconnected", reason: unreachable }
      : state;
  }

  subscribeConnectionStatus(listener: (status: ConnectionState) => void): () => void {
    listener(this.getConnectionState());
    const off = this.conn.onState((s) => listener(this.routed(s)));
    if (this.host === undefined) return off;
    this.routeListeners.add(listener);
    return () => {
      off();
      this.routeListeners.delete(listener);
    };
  }

  get isConnected(): boolean {
    return this.getConnectionState().status === "connected";
  }

  get isConnecting(): boolean {
    return this.getConnectionState().status === "connecting";
  }

  get lastError(): string | null {
    return this.unreachable() ?? this.conn.lastError;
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
    const unreachable = this.unreachable();
    if (unreachable) return Promise.reject(new DaemonConnectionError(unreachable));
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
        ...(info.capabilities.includes("agent_profiles")
          ? { agentProfiles: true, agentConfigApply: true }
          : {}),
        diffSubscription: true,
        // agent.tasks / agent.task.stop, polled; see observeAgentBackgroundWork. Agents without
        // `background_tasks` list nothing, and only listed items carry `canStop`.
        agentBackgroundWork: true,
        agentBackgroundWorkStop: true,
        // "All changes" (merge-base vs worktree); see view-models/git-diff.ts diffParams.
        checkoutDiffAll: true,
        terminalCollection: true,
        // The pane reads `terminal.output` itself (terminal-stream-controller.rust.ts); it
        // refuses to attach without this flag.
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
        // file.write / fs.file / fs.entry.*, served by the app's host-files (packages/app/src/host-files).
        workspaceFileEditing: true,
        // The chat outline and find, served from the store's timeline
        // (packages/app/src/timeline/store-timeline-owner.rust.ts).
        agentTimelinePromptIndex: true,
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
        // workspace.setups / workspace.setup / workspace.setup.run; the app holds the topics
        // (panels/use-workspace-setup-snapshot.rust.ts).
        workspaceSetupObservation: true,
        workspaceSetupRun: true,
        // usage.list; see listUsageReports.
        ...(this.hostHasUsage() ? { usageSources: true } : {}),
        // workspace.unarchive + agent.unarchive; see undoWorkspaceArchive.
        workspaceArchiveUndo: true,
        // agent.subagents / agent.subagent.timeline; see listProviderSubagents.
        ...(info.capabilities.includes("provider_switching") ? { providerSwitching: true } : {}),
        ...(info.capabilities.includes("provider_subagents")
          ? {
              providerSubagents: true,
              projectedSubagentTimeline: true,
              providerSubagentNesting: true,
            }
          : {}),
      },
    } as ServerInfoStatusPayload;
    this.dispatch({ type: "status", payload: this.serverInfo });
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
    const ctl = this.own<{ requestId: string }>(() => {
      this.eventFeeds.delete(ctl as OwnedController<unknown>);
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

  // ---------------------------------------------------------------- provider subagents
  //
  // The daemon reads subagents from the provider's transcripts on each call and pushes
  // nothing, so a parent the app listed is polled: every SUBAGENT_POLL_ACTIVE_MS while its
  // list is `active`, every SUBAGENT_POLL_IDLE_MS otherwise, until SUBAGENT_WATCH_MS after
  // the app last asked. Changes go out as `agent.provider_subagents.update`, and timelines
  // the app fetched get their new rows.

  private readonly subagentWatches = new Map<string, SubagentWatch>();

  async listProviderSubagents(
    parentAgentId: string,
    options: { requestId?: string; timeout?: number } = {},
  ): Promise<ProviderSubagentListPayload> {
    const watch = this.subagentWatch(parentAgentId);
    const { subagents } = await this.readSubagents(watch);
    watch.known = new Map(subagents.map((s) => [s.id, JSON.stringify(s)]));
    return { requestId: this.requestId(options.requestId), parentAgentId, subagents, error: null };
  }

  async fetchProviderSubagentTimeline(
    parentAgentId: string,
    subagentId: string,
    options: FetchProviderSubagentTimelineOptions = {},
  ): Promise<ProviderSubagentTimelinePayload> {
    const watch = this.subagentWatch(parentAgentId);
    const direction = options.direction ?? "tail";
    // A cursor from another epoch is from another source: answer the tail and say so.
    const stale = options.cursor !== undefined && options.cursor.epoch !== SUBAGENT_EPOCH;
    const seq = stale ? undefined : options.cursor?.seq;
    const params: Record<string, unknown> = { id: parentAgentId, subagent: subagentId };
    if (typeof options.limit === "number") params.limit = options.limit;
    if (seq !== undefined && direction === "after") params.after = seq - 1;
    if (seq !== undefined && direction === "before") params.before = seq - 1;
    const page = await this.call<WireSubagentTimeline>(
      "agent.subagent.timeline",
      params,
      options.timeout,
    );
    const first = page.items[0];
    const last = page.items.at(-1);
    if (!page.has_newer) {
      const seen = watch.timelines.get(subagentId) ?? -1;
      watch.timelines.set(subagentId, Math.max(seen, last?.index ?? -1));
    }
    const rows = page.items.flatMap((item) => {
      const mapped = toSubagentTimelineItem(item);
      return mapped
        ? [{ item: mapped, timestamp: iso(item.created_at), seq: subagentSeq(item) }]
        : [];
    });
    const maxSeq = last ? subagentSeq(last) : 0;
    return {
      requestId: this.requestId(options.requestId),
      parentAgentId,
      subagentId,
      provider: watch.provider,
      direction: stale ? "tail" : direction,
      epoch: SUBAGENT_EPOCH,
      projection: "projected",
      startCursor: first ? { epoch: SUBAGENT_EPOCH, seq: subagentSeq(first) } : null,
      endCursor: last ? { epoch: SUBAGENT_EPOCH, seq: maxSeq } : null,
      reset: stale,
      staleCursor: stale,
      gap: false,
      window: { minSeq: first ? 1 : 0, maxSeq, nextSeq: maxSeq + 1 },
      hasOlder: page.has_older,
      hasNewer: page.has_newer,
      rows,
      error: null,
    };
  }

  private subagentWatch(parentAgentId: string): SubagentWatch {
    let watch = this.subagentWatches.get(parentAgentId);
    if (!watch) {
      const stop = () => {
        clearTimeout(this.subagentWatches.get(parentAgentId)?.timer);
        this.subagentWatches.delete(parentAgentId);
        this.live.delete(stop);
      };
      watch = {
        parentAgentId,
        provider: null,
        cwd: null,
        known: new Map(),
        timelines: new Map(),
        active: false,
        askedAt: 0,
        stop,
      };
      this.subagentWatches.set(parentAgentId, watch);
      this.live.add(stop);
    }
    watch.askedAt = Date.now();
    return watch;
  }

  private async readSubagents(
    watch: SubagentWatch,
  ): Promise<{ subagents: ProviderSubagentListPayload["subagents"] }> {
    const id = watch.parentAgentId;
    const [list, agent] = await Promise.all([
      this.call<WireSubagentList>("agent.subagents", { id }),
      watch.provider ? Promise.resolve(null) : this.agentById(id),
    ]);
    if (agent) {
      watch.provider = agent.provider;
      watch.cwd = (await this.workspaceById(agent.workspace_id))?.path ?? null;
    }
    watch.active = list.active;
    this.scheduleSubagentPoll(watch);
    const provider = watch.provider ?? "unknown";
    return {
      subagents: list.subagents.map((s) => toSubagentDescriptor(s, id, provider, watch.cwd)),
    };
  }

  private scheduleSubagentPoll(watch: SubagentWatch): void {
    if (this.disposed || watch.timer !== undefined) return;
    if (Date.now() - watch.askedAt > SUBAGENT_WATCH_MS) {
      watch.stop();
      return;
    }
    const delay = watch.active ? SUBAGENT_POLL_ACTIVE_MS : SUBAGENT_POLL_IDLE_MS;
    watch.timer = setTimeout(() => {
      watch.timer = undefined;
      void this.pollSubagents(watch).catch((err: unknown) => {
        this.logger.debug({ err }, "agent.subagents poll failed");
        this.scheduleSubagentPoll(watch);
      });
    }, delay);
  }

  private async pollSubagents(watch: SubagentWatch): Promise<void> {
    if (this.disposed || this.subagentWatches.get(watch.parentAgentId) !== watch) return;
    const { subagents } = await this.readSubagents(watch);
    const next = new Map<string, string>();
    for (const subagent of subagents) {
      const key = JSON.stringify(subagent);
      next.set(subagent.id, key);
      if (watch.known.get(subagent.id) === key) continue;
      this.dispatch({
        type: "agent.provider_subagents.update",
        payload: { kind: "upsert", subagent },
      });
      await this.pushSubagentRows(watch, subagent.id);
    }
    for (const id of watch.known.keys()) {
      if (next.has(id)) continue;
      watch.timelines.delete(id);
      this.dispatch({
        type: "agent.provider_subagents.update",
        payload: { kind: "remove", parentAgentId: watch.parentAgentId, subagentId: id },
      });
    }
    watch.known = next;
  }

  /** Rows after the last one a fetched timeline holds, as `timeline` updates. */
  private async pushSubagentRows(watch: SubagentWatch, subagentId: string): Promise<void> {
    const last = watch.timelines.get(subagentId);
    if (last === undefined) return;
    let after: number = last;
    for (let pages = 0; pages < SUBAGENT_PUSH_PAGES; pages++) {
      const page: WireSubagentTimeline = await this.call<WireSubagentTimeline>(
        "agent.subagent.timeline",
        {
          id: watch.parentAgentId,
          subagent: subagentId,
          after: after < 0 ? undefined : after,
          limit: 1000,
        },
      );
      for (const raw of page.items) {
        after = raw.index;
        const item = toSubagentTimelineItem(raw);
        if (!item) continue;
        this.dispatch({
          type: "agent.provider_subagents.update",
          payload: {
            kind: "timeline",
            parentAgentId: watch.parentAgentId,
            subagentId,
            provider: watch.provider ?? "unknown",
            item,
            timestamp: iso(raw.created_at),
            seq: subagentSeq(raw),
            epoch: SUBAGENT_EPOCH,
          },
        });
      }
      watch.timelines.set(subagentId, after);
      if (!page.has_newer) return;
    }
  }

  // ---------------------------------------------------------------- plumbing

  private requestId(given?: string): string {
    return given ?? `adapter-req-${++nextRequestId}`;
  }

  private call<T>(method: string, params: unknown, timeoutMs?: number): Promise<T> {
    const result = this.conn.call<T>(method, params, { host: this.host, timeoutMs });
    if (this.callListeners.size === 0) return result;
    return result.then((value) => {
      for (const listener of Array.from(this.callListeners)) listener(method, params);
      return value;
    });
  }

  /**
   * A call on the host this connection reaches, never routed on. Dictation needs it: the clip
   * streams on an upload channel of this socket, which a routed call cannot see, and the entry
   * host transcribes it itself or hands it to a cluster host with a key.
   */
  private callEntry<T>(method: string, params: unknown): Promise<T> {
    return this.conn.call<T>(method, params, {});
  }

  /** The workspace id for an old cwd-keyed request. */
  private async workspaceIdFor(cwd: string): Promise<string> {
    const want = normalizePath(cwd);
    const listed = await this.call<Workspace[]>("workspace.list", {});
    const found = listed.find((ws) => normalizePath(ws.path) === want && !ws.archived);
    if (!found) throw new DaemonRpcError("not_found", `No workspace at ${cwd}`);
    return found.id;
  }

  private async workspaceById(id: string): Promise<Workspace | undefined> {
    return this.call<Workspace>("workspace.get", { id }).catch(() => undefined);
  }

  private async projectById(id: string): Promise<Project | undefined> {
    const list = await this.call<Project[]>("project.list", {}).catch(() => [] as Project[]);
    return list.find((p) => p.id === id);
  }

  // ---------------------------------------------------------------- agents

  /**
   * An agent as the old snapshot. Pending permissions, session options, provider modes, the
   * prompt time and attention are the app's agent feed's (agent-feed.rust.ts), so they are empty.
   */
  private async loadAgentSnapshot(agent: Agent): Promise<AgentSnapshotPayload> {
    return toAgentSnapshot(agent, { workspace: await this.workspaceById(agent.workspace_id) });
  }

  /**
   * Rust-only, for the app's subscription store (packages/app/src/subscriptions): this client's
   * connection as calls and subscriptions on its host. The connection reconnects and resumes each
   * subscription from its last `seq`. One object per client, so the store can tell it is the same.
   */
  rustTopicSource(): RustTopicSource {
    this.topicSource ??= {
      subscribe: (topic, params, handlers, options) =>
        this.conn.subscribe(
          topic,
          params,
          {
            snapshot: (value, info) =>
              handlers.snapshot(value, {
                resumed: info.resumed,
                ...(info.seq !== undefined ? { seq: info.seq } : {}),
              }),
            delta: (value) => handlers.delta(value),
            binary: (payload) => handlers.binary?.(payload),
            // A disposed connection never answers again: a reopen on it would close at once,
            // forever. Stalled, the store waits for the host's next source instead.
            closed: (error) =>
              this.conn.getState().status === "disposed" && handlers.stalled
                ? handlers.stalled(error)
                : handlers.closed(error),
            interrupted: (error) => handlers.interrupted?.(error),
            stalled: (error) => handlers.stalled?.(error),
          },
          {
            host: this.host,
            ...(options?.from !== undefined ? { from: options.from } : {}),
            ...(options?.resume === false ? { resume: false } : {}),
          },
        ),
      call: (method, params, options) => this.call<unknown>(method, params, options?.timeoutMs),
      onCalled: (listener) => {
        this.callListeners.add(listener);
        return () => {
          this.callListeners.delete(listener);
        };
      },
      callerName: () => this.conn.welcome?.caller || null,
    };
    return this.topicSource;
  }

  /** The agent with its placement, from the workspaces and projects listed. */
  private agentEntry(
    agent: Agent,
    workspaces: ReadonlyMap<string, Workspace>,
    projects: ReadonlyMap<string, Project>,
  ): FetchAgentsEntry {
    const ws = workspaces.get(agent.workspace_id);
    const project = ws ? projects.get(ws.project_id) : undefined;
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
    return { agent: toAgentSnapshot(agent, { workspace: ws }), project: placement };
  }

  /** One `agent.get`; null when the agent is gone. */
  private async agentById(id: string): Promise<Agent | null> {
    try {
      return await this.call<Agent>("agent.get", { id });
    } catch (error) {
      if (isCode(error, "not_found")) return null;
      throw error;
    }
  }

  /** `agent.permissions` of one agent, with the options to answer each. */
  private async pendingPermissions(agentId: string): Promise<PermissionRow[]> {
    const rows = await this.call<PermissionRow[]>("agent.permissions", { id: agentId });
    return rows.filter((row) => row.agent_id === agentId);
  }

  /** A row as the app's request, for the question form's headers (see questionAnswers). */
  private permissionRequest(row: PermissionRow): AgentPermissionRequest {
    return toPermissionRequest(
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
      "unknown",
    );
  }

  async fetchAgent(
    input: FetchAgentOptions | string,
    legacy?: { requestId?: string } | string,
  ): Promise<FetchAgentResult | null> {
    void legacy;
    const agentId = typeof input === "string" ? input : input.agentId;
    const agent = await this.agentById(agentId);
    if (!agent) return null;
    const ws = await this.workspaceById(agent.workspace_id);
    const project = ws ? await this.projectById(ws.project_id) : undefined;
    return this.agentEntry(
      agent,
      new Map(ws ? [[ws.id, ws]] : []),
      new Map(project ? [[project.id, project]] : []),
    );
  }

  async createAgent(options: CreateAgentRequestOptions): Promise<AgentSnapshotPayload> {
    const workspaceId =
      options.workspaceId ?? (await this.workspaceIdFor(options.cwd ?? options.config?.cwd ?? ""));
    const provider = options.provider ?? options.config?.provider;
    if (!provider) throw new DaemonRpcError("bad_request", "createAgent needs a provider");
    const params: Record<string, unknown> = { workspace_id: workspaceId, provider };
    const prompt = options.initialPrompt;
    if (prompt) params.prompt = prompt;
    Object.assign(params, await this.agentCreationParams(provider, options));
    // The daemon reads the idempotency key from the params, not the envelope.
    if (options.idempotencyKey) params.op = options.idempotencyKey;
    const agent = await this.conn.call<Agent>("agent.create", params, { host: this.host });
    const snapshot = await this.loadAgentSnapshot(agent);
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

  private async agentCreationParams(
    provider: string,
    options: CreateAgentRequestOptions,
  ): Promise<Record<string, unknown>> {
    const params: Record<string, unknown> = {};
    const { model, thinking, mode, title } = createAgentSettings(options);
    const modelParams = await this.agentModelParams(provider, model, thinking);
    const profileOptions = stringOptions({
      ...options.config?.featureValues,
      ...options.config?.providerOptions,
      ...options.featureValues,
      ...options.providerOptions,
    });
    if (modelParams.model) params.model = modelParams.model;
    const launchOptions = { ...profileOptions, ...modelParams.options };
    if (Object.keys(launchOptions).length) params.options = launchOptions;
    const instructions = options.systemPrompt ?? options.config?.systemPrompt;
    if (instructions?.trim()) params.system_prompt = instructions;
    if (mode) params.mode = mode;
    if (title) params.title = title;
    return params;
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
    // Steering goes into the running turn when the agent supports it; the daemon sends it as the
    // next prompt when no turn runs. Without the capability it queues like any prompt.
    const steer =
      options.activeTurnBehavior === "steer" &&
      ((await this.agentById(agentId))?.capabilities.includes("steer") ?? false);
    if (steer) {
      await this.call("agent.steer", { id: agentId, text, images });
      return {};
    }
    await this.call("agent.prompt", { id: agentId, text, images, ...(op ? { op } : {}) });
    return {};
  }

  /**
   * The slash commands the agent's session offers. A draft (`draftConfig`) gets the list a
   * session of its provider last reported, in the same directory first.
   */
  async listCommands(
    input: string | ListCommandsInput,
    legacy?: string | Omit<ListCommandsInput, "agentId">,
  ): Promise<{
    agentId: string;
    commands: Array<{ name: string; description: string; argumentHint: string; kind: string }>;
    error: string | null;
    requestId: string;
  }> {
    const options = listCommandsInput(input, legacy);
    const draft = options.draftConfig;
    const res = await this.call<CommandsList>(
      "agent.commands.list",
      draft ? { provider: draft.provider, cwd: draft.cwd } : { id: options.agentId },
    );
    return {
      agentId: options.agentId,
      commands: res.commands.map((c) => ({
        name: c.name,
        description: c.description,
        argumentHint: c.argument_hint,
        kind: c.kind,
      })),
      error: null,
      requestId: options.requestId ?? `adapter-commands-${++this.commandsRequests}`,
    };
  }

  /**
   * Moves the agent to another provider and sends `text` on the new session. While a turn runs
   * the host queues both and switches when their turn comes.
   */
  async switchAgentProvider(
    agentId: string,
    options: SwitchAgentProviderOptions,
  ): Promise<SwitchAgentProviderResult> {
    const modelParams = await this.agentModelParams(
      options.provider,
      options.model ?? undefined,
      options.thinkingOptionId ?? undefined,
    );
    const res = await this.call<{ agent: Agent; prompt?: { queued: boolean } }>(
      "agent.provider.switch",
      {
        id: agentId,
        provider: options.provider,
        ...(modelParams.model ? { model: modelParams.model } : {}),
        ...(options.modeId ? { mode: options.modeId } : {}),
        options: { ...stringOptions(options.providerOptions ?? {}), ...modelParams.options },
        prompt: options.text,
        images: (options.images ?? []).map((i) => ({ mime: i.mimeType, base64: i.data })),
      },
    );
    const agent = toAgentSnapshot(res.agent, {
      workspace: await this.workspaceById(res.agent.workspace_id),
    });
    return { agent, ...(res.prompt?.queued ? { deliveryStatus: "queued" as const } : {}) };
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
    const agent = await this.call<Agent>("agent.get", { id: agentId });
    if (agent.archived) await this.call("agent.unarchive", { id: agentId });
    // `agent.unarchive` keeps the transcript, so the history never diverges.
    return {
      status: "agent_refreshed" as const,
      agentId,
      requestId: this.requestId(requestId),
      historyDiverged: false,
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
   * The agent history screen: every agent, archived included (`agent.list`), newest first.
   * `search` matches title, workspace, branch and project name. One page.
   */
  async fetchAgentHistory(
    options?: FetchAgentHistoryOptions,
  ): Promise<Outbound<"fetch_agent_history_response">["payload"]> {
    const [agents, workspaceList, projectList] = await Promise.all([
      this.call<Agent[]>("agent.list", {}),
      this.call<Workspace[]>("workspace.list", {}),
      this.call<Project[]>("project.list", {}),
    ]);
    const workspaces = new Map(workspaceList.map((w) => [w.id, w]));
    const projects = new Map(projectList.map((p) => [p.id, p]));
    const needle = options?.search?.trim().toLowerCase() ?? "";
    const entries = [...agents]
      .sort((a, b) => b.updated_at - a.updated_at)
      .map((a) => this.agentEntry(a, workspaces, projects))
      .filter(
        (e) =>
          !needle ||
          [
            e.agent.title,
            e.project.projectName,
            e.project.checkout.currentBranch,
            workspaces.get(e.agent.workspaceId ?? "")?.title,
          ].some((s) => s?.toLowerCase().includes(needle)),
      );
    return { requestId: this.requestId(options?.requestId), entries, pageInfo: PAGE_INFO };
  }

  async setAgentMode(agentId: string, modeId: string, _guard?: ProviderGuard): Promise<null> {
    await this.call("agent.set_mode", { id: agentId, mode: modeId });
    return null;
  }

  /** A model listed as `model[effort]` variants keeps the agent's effort when it has one. */
  async setAgentModel(
    agentId: string,
    modelId: string | null,
    _guard?: ProviderGuard,
  ): Promise<void> {
    if (modelId === null) return;
    const agent = await this.agentById(agentId);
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

  /** Each key is an `agent.set_option`. ACP options have no reset, so `null` is unsupported. */
  async setAgentOptions(
    agentId: string,
    patch: Record<string, unknown>,
    _guard?: ProviderGuard,
  ): Promise<null> {
    for (const [key, value] of Object.entries(patch)) {
      if (value === null) throw notSupported("Resetting an agent option");
      await this.call("agent.set_option", { id: agentId, key, value });
    }
    return null;
  }

  /** The thinking level is the session option in the `thought_level` category. */
  async setAgentThinkingOption(
    agentId: string,
    thinkingOptionId: string | null,
    _guard?: ProviderGuard,
  ): Promise<null> {
    if (thinkingOptionId === null) throw notSupported("Resetting the thinking option");
    // codex-acp: the effort is part of the model id, `model[effort]`.
    const current = (await this.agentById(agentId))?.model;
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
    return null;
  }

  async applyAgentConfig(
    agentId: string,
    config: AgentConfigApply,
    options?: { expectedProvider?: AgentProvider },
  ): Promise<null> {
    const agent = await this.agentById(agentId);
    if (!agent) throw new DaemonRpcError("not_found", "Agent not found");
    if (options?.expectedProvider && options.expectedProvider !== agent.provider) {
      throw new DaemonRpcError("conflict", "The agent's provider changed");
    }
    if (config.modelId === null || config.thinkingOptionId === null) {
      throw notSupported("Resetting the model or thinking option");
    }
    const rawOptions = { ...config.featureValues, ...config.options };
    if (Object.values(rawOptions).some((value) => value === null)) {
      throw notSupported("Resetting an agent option");
    }
    const settings = stringOptions(rawOptions);
    if (Object.keys(settings).length !== Object.keys(rawOptions).length) {
      throw notSupported("Setting a non-scalar agent option");
    }
    const currentModel = agent.model ? splitEffort(agent.model) : null;
    const model =
      config.modelId ??
      (config.thinkingOptionId && currentModel?.effort ? currentModel.model : undefined);
    const effort = config.thinkingOptionId ?? (model ? currentModel?.effort : undefined);
    const modelParams = await this.agentModelParams(agent.provider, model, effort ?? undefined);
    const resultOptions = { ...settings, ...modelParams.options };
    await this.call("agent.config.apply", {
      id: agentId,
      provider: agent.provider,
      model: modelParams.model,
      mode: config.modeId,
      options: resultOptions,
    });
    return null;
  }

  async respondToPermission(
    agentId: string,
    requestId: string,
    response: AgentPermissionResponse,
    timeoutMs?: number,
  ): Promise<void> {
    const row = (await this.pendingPermissions(agentId)).find((r) => r.request_id === requestId);
    const answers = formAnswers(response);
    if (answers) {
      // A question form's answers: the daemon builds the elicitation reply from them.
      const keyed = questionAnswers(row && this.permissionRequest(row), answers);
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
    const optionId = row ? pickPermissionOption(row.options, response as never) : null;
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
   * Like the old client, resolves once the request is no longer pending (`agent.permissions`);
   * rejects after `timeout` ms. `agent.permission.respond` returns once the daemon has answered
   * the item.
   */
  async respondToPermissionAndWait(
    agentId: string,
    requestId: string,
    response: AgentPermissionResponse,
    timeout = 15000,
  ): Promise<{ agentId: string; requestId: string; resolution: AgentPermissionResponse }> {
    const deadline = Date.now() + timeout;
    const timedOut = () => new Error(`Timed out waiting for permission ${requestId} to resolve`);
    const pending = async (left: number) => {
      const rows = await withDeadline(this.pendingPermissions(agentId), left);
      return rows === undefined || rows.some((r) => r.request_id === requestId);
    };
    await this.respondToPermission(agentId, requestId, response, timeout);
    for (;;) {
      const left = deadline - Date.now();
      if (left <= 0 || this.disposed) throw timedOut();
      if (!(await pending(left))) break;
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
    return {
      status,
      final: await this.loadAgentSnapshot(agent),
      error: null,
      lastMessage: null,
    };
  }

  // ---------------------------------------------------------------- background work

  /**
   * `agent.tasks` as the app's background work items; null when the agent cannot report any
   * (no `background_tasks` capability, or a host without the method), so the app gets an empty
   * list instead of an error.
   */
  private async backgroundWork(agentId: string): Promise<AgentBackgroundWorkItemPayload[] | null> {
    let tasks: BackgroundTask[];
    try {
      ({ tasks } = await this.call<{ tasks: BackgroundTask[] }>("agent.tasks", { id: agentId }));
    } catch (error) {
      if (isCode(error, "unsupported", "unknown_method")) return null;
      throw error;
    }
    const prefix = `${agentId}\n`;
    const live = new Set(tasks.map((task) => prefix + task.id));
    for (const key of Array.from(this.workSeen.keys()))
      if (key.startsWith(prefix) && !live.has(key)) this.workSeen.delete(key);
    const now = new Date().toISOString();
    return tasks.map((task) => {
      const key = prefix + task.id;
      const startedAt = this.workSeen.get(key) ?? now;
      this.workSeen.set(key, startedAt);
      const item: AgentBackgroundWorkItemPayload = {
        id: task.id,
        kind: task.kind,
        description: null,
        startedAt,
        // Only agents with `background_tasks` list tasks, and each one takes `agent.task.stop`.
        canStop: true,
        stopToken: task.id,
      };
      if (task.command) item.command = task.command;
      return item;
    });
  }

  async listAgentBackgroundWork(
    agentId: string,
    _options?: { requestId?: string; timeout?: number },
  ): Promise<AgentBackgroundWorkItemPayload[]> {
    const items = await this.backgroundWork(agentId);
    // The app lists its agent right after it observes, which is how the poll learns the agent.
    if (items && this.workFeeds.size > 0) this.workAgents.set(agentId, JSON.stringify(items));
    return items ?? [];
  }

  async stopAgentBackgroundWork(
    agentId: string,
    item: AgentBackgroundWorkItemPayload,
    _options?: { requestId?: string; timeout?: number },
  ): Promise<void> {
    if (!item.canStop || !item.stopToken) throw new Error("Background work cannot be stopped.");
    await this.call("agent.task.stop", { id: agentId, task_id: item.stopToken }, 30_000);
    // Drop the stopped row now rather than at the next poll.
    if (this.workAgents.has(agentId)) await this.refreshBackgroundWork(agentId);
  }

  /**
   * RS publishes no change notification for `agent.tasks`, so while any observation is open the
   * adapter polls every agent the app listed during it and sends `agent.background_work.update`
   * when that agent's list changes. The observation carries no agent id; the app lists the agent
   * it shows right after observing. The set is cleared when the last observation ends.
   */
  observeAgentBackgroundWork(options?: {
    signal?: AbortSignal;
  }): OwnedSubscription<{ requestId: string }> {
    const ctl = this.own<{ requestId: string }>(() => {
      this.workFeeds.delete(ctl as OwnedController<unknown>);
      if (this.workFeeds.size > 0) return;
      clearTimeout(this.workTimer);
      this.workTimer = undefined;
      this.workAgents.clear();
    }, options?.signal);
    this.workFeeds.add(ctl as OwnedController<unknown>);
    if (!this.workTimer) this.scheduleBackgroundWorkPoll();
    ctl.snapshot({ requestId: this.requestId() });
    return ctl.subscription;
  }

  private scheduleBackgroundWorkPoll(): void {
    this.workTimer = setTimeout(() => {
      void this.pollBackgroundWork().finally(() => {
        if (this.workFeeds.size > 0) this.scheduleBackgroundWorkPoll();
      });
    }, this.workPollMs);
  }

  private async pollBackgroundWork(): Promise<void> {
    await Promise.all(
      Array.from(this.workAgents.keys(), (agentId) => this.refreshBackgroundWork(agentId)),
    );
  }

  /** Re-list one polled agent and tell the feeds when its list changed. */
  private async refreshBackgroundWork(agentId: string): Promise<void> {
    let items: AgentBackgroundWorkItemPayload[] | null;
    try {
      items = await this.backgroundWork(agentId);
    } catch (error) {
      // A gone agent leaves the poll; anything else (a dropped socket) retries next round.
      if (isCode(error, "not_found")) this.workAgents.delete(agentId);
      return;
    }
    const last = this.workAgents.get(agentId);
    if (last === undefined) return;
    if (!items) {
      this.workAgents.delete(agentId);
      return;
    }
    const key = JSON.stringify(items);
    if (key === last) return;
    this.workAgents.set(agentId, key);
    const message = { type: "agent.background_work.update", payload: { agentId, items } };
    for (const feed of Array.from(this.workFeeds)) feed.update(message);
  }

  // ---------------------------------------------------------------- workspaces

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

  /** `project.remove`; the files stay. The removed workspaces are the project's, listed first. */
  async removeProject(projectId: string, _requestId?: string) {
    const listed = await this.call<Workspace[]>("workspace.list", {});
    const removedWorkspaceIds = listed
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
    // The archive cascades to the workspace's agents; remember which were live for the undo.
    const live = await this.call<Agent[]>("agent.list", { workspace_id: workspaceId }).catch(
      () => [] as Agent[],
    );
    await this.call("workspace.archive", { id: workspaceId });
    this.archivedWorkspaceAgents.set(
      workspaceId,
      live.filter((agent) => !agent.archived).map((agent) => agent.id),
    );
    return {
      requestId: this.requestId(requestId),
      workspaceId,
      archivedAt: new Date().toISOString(),
      error: null,
    };
  }

  /**
   * The archive toast's Undo: `workspace.unarchive`, then `agent.unarchive` for each agent the
   * archive took down. Rejects with the daemon's `conflict` (message names the branch) when the
   * worktree folder is gone, which is the usual case for a daemon-made worktree.
   */
  async undoWorkspaceArchive(workspaceId: string, _requestId?: string): Promise<void> {
    await this.call("workspace.unarchive", { id: workspaceId });
    const agents = this.archivedWorkspaceAgents.get(workspaceId) ?? [];
    this.archivedWorkspaceAgents.delete(workspaceId);
    await Promise.allSettled(agents.map((id) => this.call("agent.unarchive", { id })));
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

  // ---------------------------------------------------------------- git

  private async gitContext(cwd: string) {
    const workspaceId = await this.workspaceIdFor(cwd);
    const ws = await this.workspaceById(workspaceId);
    const project = ws ? await this.projectById(ws.project_id) : undefined;
    return { workspaceId, ws, project };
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
      const all = await this.call<Workspace[]>("workspace.list", {});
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
      const workspaces = await this.call<Workspace[]>("workspace.list", {});
      dirs = [...new Set(workspaces.filter((w) => !w.archived).map((w) => w.path))];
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
    return this.loadAgentSnapshot(agent);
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

  /**
   * Host settings for the new-workspace screen, the workspace header menu and the host settings
   * page, from `provider.list` (cached, as for the provider snapshot); see `toDaemonConfig`.
   */
  async getDaemonConfig(
    requestId?: string,
  ): Promise<{ requestId: string; config: MutableDaemonConfig }> {
    const supportsProfiles = this.hostInfo?.capabilities.includes("agent_profiles");
    const [providers, profiles] = await Promise.all([
      this.loadProviders(),
      supportsProfiles
        ? this.call<ProviderProfile[]>("provider.profiles.list", {})
        : Promise.resolve(undefined),
    ]);
    return {
      requestId: this.requestId(requestId),
      config: {
        ...toDaemonConfig(providers, {
          usage: this.hostHasUsage(),
          terminalAgentHooks: this.hostInfo?.capabilities.includes("terminal_agent_hooks") === true,
        }),
        ...(profiles ? { agentProfiles: profiles.map(toAgentProfile) } : {}),
      },
    };
  }

  async patchDaemonConfig(
    patch: MutableDaemonConfigPatch,
    requestId?: string,
  ): Promise<{ requestId: string; config: MutableDaemonConfig }> {
    const keys = Object.keys(patch);
    if (keys.some((key) => key !== "mcp" && key !== "agentProfiles")) {
      throw notSupported("Changing these host settings");
    }
    if (patch.agentProfiles) {
      if (!this.hostInfo?.capabilities.includes("agent_profiles")) {
        throw notSupported("Changing agent profiles");
      }
      await this.call("provider.profiles.replace", {
        profiles: patch.agentProfiles.map(toProviderProfile),
      });
    }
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
  // Workspace files moved to the app (packages/app/src/host-files, D10 stage 2); this keeps the
  // upload channel, which the subscription store's source has no way to send on.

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

  /** Rust-only, for the app's host-files writes over `file.write`'s 5 MiB cap. */
  rustFileUpload(params: Record<string, unknown>, bytes: Uint8Array) {
    return this.upload(params, bytes);
  }

  // ---------------------------------------------------------------- scripts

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

  // ---------------------------------------------------------------- dictation

  async startDictationStream(dictationId: string, format: string): Promise<void> {
    const started = this.callEntry<{ session: string; channel: number }>("dictation.start", {
      mime: format,
    });
    // Chunks are chained on this promise so uploads keep their order.
    started.catch(() => undefined);
    this.dictation.set(dictationId, { chain: started });
    await started;
  }

  sendDictationStreamChunk(dictationId: string, seq: number, audio: string, _format: string): void {
    const s = this.dictation.get(dictationId);
    if (!s) throw new DaemonRpcError("not_found", `No dictation stream ${dictationId}`);
    s.chain = s.chain.then((started) => {
      this.conn.upload(started.channel, decodeBase64(audio), false);
      // The app waits for an ack per chunk before it finishes the clip.
      this.dispatch({ type: "dictation_stream_ack", payload: { dictationId, ackSeq: seq } });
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
    const r = await this.callEntry<{ text: string }>("dictation.finish", {
      session: started.session,
    });
    return { dictationId, text: r.text };
  }

  cancelDictationStream(dictationId: string): void {
    const s = this.dictation.get(dictationId);
    if (!s) return;
    this.dictation.delete(dictationId);
    s.chain
      .then((started) => this.callEntry("dictation.cancel", { session: started.session }))
      .catch((error) => this.logger.warn({ err: error }, "dictation cancel failed"));
  }
}

function toAgentProfile(profile: ProviderProfile): AgentProfile {
  const { thought_level: thoughtLevel, ...options } = profile.options;
  return {
    // Older RS profiles were identified by (provider, name).
    id: profile.id ?? JSON.stringify([profile.provider, profile.name]),
    name: profile.name,
    provider: profile.provider,
    model: profile.model,
    modeId: profile.mode,
    thinkingOptionId: profile.thinking_option_id ?? thoughtLevel,
    options: profile.launch_options ?? options,
    systemPrompt: profile.system_prompt,
    notes: profile.notes,
    icon: profile.icon,
    color: profile.color,
  };
}

function toProviderProfile(profile: AgentProfile): ProviderProfile {
  const options = profile.options ?? profile.featureValues ?? {};
  return {
    id: profile.id,
    name: profile.name,
    provider: profile.provider,
    model: profile.model,
    mode: profile.modeId,
    thinking_option_id: profile.thinkingOptionId,
    options: stringOptions(options),
    launch_options: options,
    system_prompt: profile.systemPrompt,
    notes: profile.notes,
    icon: profile.icon,
    color: profile.color,
  };
}

function stringOptions(options: Record<string, unknown>): Record<string, string> {
  return Object.fromEntries(
    Object.entries(options).flatMap(([key, value]) =>
      typeof value === "string" || typeof value === "boolean" || typeof value === "number"
        ? [[key, String(value)]]
        : [],
    ),
  );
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
