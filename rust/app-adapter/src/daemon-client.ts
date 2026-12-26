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
import { CLIENT_CAPS } from "@getpaseo/protocol/client-capabilities";
import {
  encodeConnectionOffer,
  parseConnectionOfferFromUrl,
} from "@getpaseo/protocol/connection-offer";
import { getOpenAgentTabLabel, isOpenAgentTabLabel } from "@getpaseo/protocol/agent-labels";
import { scoreTextFields } from "@getpaseo/protocol/search/text-match";
import { buildVersionLabel } from "@getpaseo/protocol/version-label";
import { renderPromptAttachmentAsText } from "@getpaseo/protocol/prompt-attachment-text";
import type { HostDirectory } from "@getpaseo/protocol/hosts";
import type {
  AccessAccountAvatarGetResponse,
  AccessAccountAvatarSetResponse,
  AccessAccountEntry,
  AccessAccountRevokeResponse,
  AccessAccountsListResponse,
  AccessAccountUpsertExternalInput,
  AccessAccountUpsertExternalResponse,
  AccessAccountUpdateRequest,
  AccessAccountUpdateResponse,
  AccessAvatarSource,
  AccessCredentialRevokeResponse,
  AccessInvitationCreateResponse,
  AccessInvitationListResponse,
  AccessInvitationRequest,
  AccessInvitationRevokeResponse,
  AccessInvitationSummary,
  AccessMode,
  AccessPolicySetResponse,
  AccessSessionEvictResponse,
  AccessSessionSetScopeResponse,
  SessionScope,
  AccessStatusGetResponse,
} from "@getpaseo/protocol/access";
import type { LocalSpeechModel } from "@getpaseo/protocol/speech/rpc-schemas";
import type {
  DaemonClientsSnapshot,
  DaemonSessionSummary,
  DaemonSessionTransport,
  WSClientType,
} from "@getpaseo/protocol/daemon-clients";
import type {
  AgentBackgroundWorkItemPayload,
  AgentConfigApply,
  AgentProfile,
  AgentSkillSelection,
  AgentSkillsSaveResult,
  AgentSkillsStatus,
  AgentSnapshotPayload,
  ArchivedWorkspacePayload,
  CreationSnapshot,
  ForgeSearchRequest,
  GitHubSearchRequest,
  McpServerAccess,
  McpServerStatus,
  MutableDaemonConfig,
  MutableDaemonConfigPatch,
  PluginLogEntry,
  PluginListItem,
  ProviderInstallationCheckUpdatesResponseMessage,
  ProviderInstallationInspectResponseMessage,
  ProviderInstallationUpdate,
  ServerInfoStatusPayload,
  SessionOutboundMessage,
  SetVoiceModeResponseMessage,
  UsageReportEntry,
  WorkspaceDescriptorPayload,
  WorkspaceArchiveWarning,
  ProjectRemoveBlockedWorkspace,
  WorkspaceRecoveryState,
} from "@getpaseo/protocol/messages";
import type {
  ForgeReference,
  PermissionDecisionParams,
  PermissionGrant,
  PromptResult,
  WorkspaceRecoveryInspection,
} from "../../client-ts/src/generated/types";
import { Connection, type ConnectionOptions, type ConnectionState } from "./connection";
import {
  AgentProviderSwitchError,
  createHelloRejectedError,
  type DaemonAuthFailureReason,
  DaemonAuthenticationError,
  DaemonConnectionError,
  type DaemonHelloRejection,
  DaemonHelloRejectedError,
  DaemonRpcError,
  describeDaemonRpcError,
  DictationStreamError,
  getDaemonAuthFailureReason,
  getDaemonHelloRejection,
  normalizeHelloRejection,
  notSupported,
  toDictationStreamError,
} from "./errors";
import {
  optionControls,
  toAgentSnapshot,
  toAccountEntry,
  toDaemonConfig,
  agentModelId,
  splitEffort,
  toModelDefinitions,
  toModes,
  toHostDirectory,
  toPlacement,
  toPluginListItem,
  toProjectDescriptor,
  toUsageReportEntry,
  iso,
  toWorkspaceDescriptor,
} from "./map";
import { createOwned, failedOwned, type OwnedController, type OwnedSubscription } from "./owned";
import type { DaemonTransport, DaemonTransportFactory, WebSocketFactory } from "./transport-types";
import type {
  CreateAgentRequestOptions,
  CreateWorkspaceRequestOptions,
  FetchAgentHistoryOptions,
  FetchAgentOptions,
  FetchAgentResult,
  FetchAgentsEntry,
  OldDaemonClient,
  OldDaemonClientConfig,
} from "./old-client";
import { installAbsent } from "./absent";
import { createClientCommands } from "./client-commands";
import { dialsRelayDirectly, isRelayedFactory, refuseRelay } from "./relay-guard";
import { createFileMethods } from "./files";
import type { Methods, Topics } from "../../client-ts/src/generated/api";
import type { ClientSession as RsClientSession } from "../../client-ts/src/generated/types";
import { createScheduleApi } from "./schedules";
import type { CreateScheduleOptions, UpdateScheduleOptions } from "./old-client";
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
  BackgroundTask,
  CollectionDelta,
  GroqKeyStatus,
  NotifyConfig,
  NotifySubscribeUrl,
  ProjectTrust,
  SkillList,
  SkillSelection,
  CommandsList,
  DaemonStatus,
  ProviderAccount,
  ProviderAccountEdit,
  ProviderInfo,
  ProviderProfile,
  ProviderSession,
  HostInfo,
  HostInfoResult,
  PluginInfo,
  Project,
  Terminal,
  UsageReportWire,
  JjBookmark,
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
  describeDaemonRpcError,
  DictationStreamError,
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

/** `relay.status.get` / `relay.enabled.set`. */
export interface RelayStatus {
  enabled: boolean;
  endpoint: string;
  state: "connecting" | "connected" | "disconnected";
  error?: string;
}

/** `relay.offer.create`; `url` holds a login, so never log it. */
export interface RelayOffer {
  url: string;
  expiresAt: string | number;
}

const UNUSED_OFFER_TTL_MS = 60_000;

export interface PluginClientBundleStore {
  load(): Promise<PluginClientBundle[]>;
  replace(bundles: PluginClientBundle[]): Promise<void>;
}

/**
 * The old client's config, so the app's `satisfies DaemonClientConfig` checks
 * keep their literal types. The adapter reads url, clientType, appVersion,
 * password/authHeader, invite, acceptServerId, localCredential, the transport, logger, timeouts, reconnect and the subagent archive opt-in.
 * The rest (providerSnapshots, ...) is accepted
 * and ignored because the Rust protocol has no equivalent. A relay URL or `e2ee` is refused:
 * the app reaches a relay through its own encrypted transport factory.
 */
export interface DaemonClientConfig extends Omit<
  OldDaemonClientConfig,
  | "transportFactory"
  | "webSocketFactory"
  | "logger"
  | "trace"
  | "createPluginClientBundleStore"
  | "frameCodecs"
> {
  /** Frame codecs to offer; unset, a loopback or Unix-socket connection offers none. */
  frameCodecs?: string[];
  /** RS desktop resolves its running daemon's token again for each connection attempt. */
  localCredential?: ConnectionOptions["credential"];
  /** The Rust daemon's client token (`paseo token issue`). The app's password field carries it. */
  password?: string;
  /** `Bearer <token>` also works. */
  authHeader?: string;
  transportFactory?: DaemonTransportFactory;
  webSocketFactory?: WebSocketFactory;
  logger?: Logger;
  trace?: DaemonClientTrace;
  createPluginClientBundleStore?: (serverId: string) => PluginClientBundleStore;
  /** `workspace.create` request timeout; injectable for the adapter's timeout recovery test. */
  workspaceCreateTimeoutMs?: number;
  /** Provider subagent poll timing; see the "provider subagents" section of DaemonClient. */
  subagentPollMs?: Partial<SubagentPollMs>;
}

interface SubagentPollMs {
  /** While the parent or a subagent runs. */
  active: number;
  /** While idle, within `watch` of the app last listing or fetching. */
  idle: number;
  /** While idle, after that. */
  idleAfterWatch: number;
  watch: number;
}

type Outbound<T extends SessionOutboundMessage["type"]> = Extract<
  SessionOutboundMessage,
  { type: T }
>;

/** Rust-only: one host's calls and subscriptions, for the app's subscription store. */
export interface RustTopicSource {
  hasCapability(name: string): boolean;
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
  /** `listener()` on each welcome after this call: the connection is back. */
  onConnected(listener: () => void): () => void;
  /**
   * The name the daemon knows this client by (welcome `caller`, the token's name), which it
   * records as the author of the client's posts, checkpoints and prompts. Null before a welcome.
   */
  callerName(): string | null;
}

export type FetchAgentsPayload = Outbound<"fetch_agents_response">["payload"];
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
export type {
  ConditionalFileReadResult,
  FetchAgentOptions,
  FetchAgentResult,
  FetchAgentsEntry,
  FetchAgentsOptions,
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
 * `workspace.create` refs for the new-workspace form: `on` is the bookmark the workspace starts
 * from (default `trunk()`), `bookmark` what push and pull requests use. Checking out a local
 * bookmark keeps pushing to it; starting on a remote one (`x@origin`) the daemon tracks itself.
 */
function createRefs(
  source: { action?: string; refName?: string; branchName?: string; baseBranch?: string },
  isLocal: boolean,
): { on?: string; bookmark?: string } {
  const refs: { on?: string; bookmark?: string } = {};
  if (source.action === "checkout") {
    if (source.refName) refs.on = source.refName;
    if (source.refName && isLocal) refs.bookmark = source.refName;
    return refs;
  }
  const on = source.baseBranch ?? source.refName;
  if (on) refs.on = on;
  if (source.branchName) refs.bookmark = source.branchName;
  return refs;
}

/** Local bookmarks by name, then remote ones the local list lacks, as `name@remote`. */
function bookmarkRefs(
  bookmarks: JjBookmark[],
): { name: string; hasLocal: boolean; hasRemote: boolean }[] {
  const local = bookmarks.filter((b) => b.change_id !== undefined || b.conflict);
  const refs = local.map((b) => ({
    name: b.name,
    hasLocal: true,
    hasRemote: b.remotes.length > 0,
  }));
  for (const b of bookmarks) {
    for (const remote of b.remotes) {
      if (remote.tracked && local.includes(b)) continue;
      refs.push({ name: `${b.name}@${remote.remote}`, hasLocal: false, hasRemote: true });
    }
  }
  return refs;
}

function mcpServerFeatures(capabilities: readonly string[]): {
  mcpServer?: true;
  mcpServerOAuth?: boolean;
} {
  if (!capabilities.includes("mcp_server")) return {};
  return { mcpServer: true, mcpServerOAuth: capabilities.includes("mcp_server_oauth") };
}

/** A new terminal takes the id the app chose, so its tab opens before the host answers. */
function terminalFeatures(capabilities: readonly string[]): { terminalCreateWithId?: true } {
  return capabilities.includes("terminal_create_with_id") ? { terminalCreateWithId: true } : {};
}

/** `background_workspaces` covers background workspaces and background agents together. */
function backgroundFeatures(capabilities: readonly string[]): {
  backgroundWorkspaces?: true;
  backgroundAgents?: true;
} {
  return capabilities.includes("background_workspaces")
    ? { backgroundWorkspaces: true, backgroundAgents: true }
    : {};
}

/** `hidden_items`: `hidden` on agents and workspaces, and their `*.hidden.set` methods. */
function hiddenItemsFeature(capabilities: readonly string[]): { hiddenItems?: true } {
  return capabilities.includes("hidden_items") ? { hiddenItems: true } : {};
}

/** `features?.usageSources` gates usage reports; set while the host advertises `usage`. */
export function supportsUsageReports(features: ServerInfoStatusPayload["features"]): boolean {
  return features?.usageSources === true || features?.providerUsageList === true;
}

/** Only agent.config.apply checks the provider while applying a control edit. */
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

type SetVoiceModePayload = SetVoiceModeResponseMessage["payload"];

/** `voice.start`'s first event. */
interface VoiceStarted {
  session: string;
  channel: number;
  agentId: string;
}

/** One `voice.start` call: voice mode with one agent, on this socket's host. */
interface VoiceSession {
  agentId: string;
  started: Promise<VoiceStarted>;
  cancel: AbortController;
}

/** One `speech.readiness` state (the TS `SpeechReadinessState`). */
interface SpeechReadinessState {
  enabled: boolean;
  available: boolean;
  reasonCode: string;
  message: string;
}

/** `voice.start` lasts as long as voice mode; the connection's call timeout must not end it. */
const VOICE_CALL_TIMEOUT_MS = 2 ** 31 - 1;
const VOICE_UNSUPPORTED = "Voice mode is not supported by this host";

// Provider subagents; see the "provider subagents" section of DaemonClient.
/** The accounts directory as the old client hands it to listeners. */
interface AccessAccountsSnapshot {
  accounts: AccessAccountEntry[];
  invitations?: AccessInvitationSummary[];
}

type ProviderSubagentListPayload = Awaited<ReturnType<OldDaemonClient["listProviderSubagents"]>>;
type ProviderSubagentTimelinePayload = Awaited<
  ReturnType<OldDaemonClient["fetchProviderSubagentTimeline"]>
>;
type FetchProviderSubagentTimelineOptions = NonNullable<
  Parameters<OldDaemonClient["fetchProviderSubagentTimeline"]>[2]
>;
const SUBAGENT_POLL_MS: SubagentPollMs = {
  active: 2_500,
  idle: 15_000,
  idleAfterWatch: 60_000,
  watch: 30 * 60_000,
};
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
  /** When the app last listed or fetched; polling slows down `watch` later. */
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

type PromptAttachment = Parameters<typeof renderPromptAttachmentAsText>[0];

/**
 * `agent.prompt` carries text and images only, so attachments go as readable text, rendered as
 * the TS daemon renders them for its agents. Chat history leads and the rest follow the message,
 * the order of TS's `buildAgentPrompt` blocks.
 */
function promptWithAttachments(text: string, attachments: readonly unknown[] | undefined): string {
  if (!attachments?.length) return text;
  const isHistory = (a: PromptAttachment) => a.type === "text" && a.contextKind === "chat_history";
  const all = attachments as PromptAttachment[];
  return [
    ...all.filter(isHistory).map(renderPromptAttachmentAsText),
    text.trim(),
    ...all.filter((a) => !isHistory(a)).map(renderPromptAttachmentAsText),
  ]
    .filter((part) => part.length > 0)
    .join("\n\n");
}

export class ProjectAddError extends Error {
  readonly reason: string | null;
  readonly errorCode: "directory_not_found" | null;

  constructor(input: { reason: string | null; errorCode: "directory_not_found" | null }) {
    super(input.reason ?? "Project creation failed");
    this.name = "ProjectAddError";
    this.reason = input.reason;
    this.errorCode = input.errorCode;
  }
}

export class ProjectRemoveBlockedError extends Error {
  readonly projectId: string;
  readonly blocked: ProjectRemoveBlockedWorkspace[];
  readonly removedWorkspaceIds: string[];

  constructor(
    message: string,
    input: {
      projectId: string;
      blocked: ProjectRemoveBlockedWorkspace[];
      removedWorkspaceIds: string[];
    },
  ) {
    super(message);
    this.name = "ProjectRemoveBlockedError";
    this.projectId = input.projectId;
    this.blocked = input.blocked;
    this.removedWorkspaceIds = input.removedWorkspaceIds;
  }
}

interface ArchiveRow {
  workspace_id: string;
  warnings: WorkspaceArchiveWarning[];
}

function historyCursor(token: string | undefined) {
  if (!token) return null;
  const match = /^(\d+):(.+)$/.exec(token);
  if (!match || !Number.isSafeInteger(Number(match[1]))) {
    throw new DaemonRpcError("invalid_cursor", "Invalid agent history cursor");
  }
  return { time: Number(match[1]), id: match[2] };
}

interface HistoryKey {
  id: string;
  time: number;
}

function historyRows(agents: Agent[], options?: FetchAgentHistoryOptions) {
  const { sort, filter } = options ?? {};
  const byArchive = sort?.[0]?.key === "archived_at" || (!sort?.length && filter?.archivedOnly);
  const direction = byArchive && sort?.[0]?.direction === "asc" ? 1 : -1;
  function historyOrder(left: HistoryKey, right: HistoryKey) {
    return direction * (left.time - right.time) || left.id.localeCompare(right.id);
  }
  const rows = agents.map((agent) => {
    let time = agent.updated_at;
    if (byArchive) time = agent.archived ? (agent.archived_at ?? agent.updated_at) : 0;
    return { agent, id: agent.id, time };
  });
  return { rows, historyOrder };
}

function agentFeatures(capabilities: HostInfoResult["capabilities"]) {
  return {
    ...(capabilities.includes("agent_profiles")
      ? { agentProfiles: true, agentConfigApply: true }
      : {}),
    ...(capabilities.includes("mcp_injection_preference") ? { mcpInjectionPreference: true } : {}),
    // agent.create answers permission requests from `tool_policy`; see agentCreationParams.
    ...(capabilities.includes("tool_policy") ? { toolPolicyEvaluation: true } : {}),
    ...(capabilities.includes("idle_runtime_cleanup")
      ? {
          idleRuntimeCleanupSetting: true,
          forceIdleRuntimeCleanup: true,
          idleRuntimeCleanupHook: true,
        }
      : {}),
  };
}

function subagentTimelineRequest(
  parentAgentId: string,
  subagentId: string,
  options: FetchProviderSubagentTimelineOptions,
) {
  const direction = options.direction ?? "tail";
  // A cursor from another epoch is from another source: answer the tail and say so.
  const stale = options.cursor !== undefined && options.cursor.epoch !== SUBAGENT_EPOCH;
  const seq = stale ? undefined : options.cursor?.seq;
  const params: Record<string, unknown> = { id: parentAgentId, subagent: subagentId };
  if (typeof options.limit === "number") params.limit = options.limit;
  if (seq !== undefined && direction === "after") params.after = seq - 1;
  if (seq !== undefined && direction === "before") params.before = seq - 1;
  return { params, direction, stale };
}

function historyParams(
  filter: FetchAgentHistoryOptions["filter"],
): Methods["agent.list"]["params"] {
  const params: Methods["agent.list"]["params"] = {};
  if (filter?.workspaceId) params.workspace_id = filter.workspaceId;
  if (filter?.archivedOnly) params.archived = true;
  else if (filter?.includeArchived === false) params.archived = false;
  return params;
}

function historyMatches(entry: FetchAgentsEntry, query: string | undefined, oneWorkspace: boolean) {
  if (!query) return true;
  const fields = [entry.agent.title ?? ""];
  if (!oneWorkspace) {
    fields.push(
      entry.project?.workspaceName ?? "",
      entry.project?.checkout.currentBranch ?? "",
      entry.project?.projectName ?? "",
    );
  }
  return scoreTextFields(query, fields, { typoTolerant: true }) !== null;
}

/** A client token in the daemon's standard format: `psk_` and 24 random bytes as lowercase hex. */
export function newClientToken(): string {
  const bytes = new Uint8Array(24);
  globalThis.crypto.getRandomValues(bytes);
  return `psk_${Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("")}`;
}

// COMPAT(helloIdentify): added 2026-12-23, remove after 2027-06-23. Tokens of invites that a daemon
// from before `hello.identify` redeemed for a client whose `acceptServerId` then said no, by daemon
// URL and invite. The app asks the user and dials again with the same link; the invite is spent, so
// only this token still signs in.
const spentInviteTokens = new Map<string, string>();

function tokenFrom(config: DaemonClientConfig): string | undefined {
  if (config.password) return config.password;
  const header = config.authHeader;
  if (header?.toLowerCase().startsWith("bearer ")) return header.slice(7).trim();
  return undefined;
}

function normalizePath(p: string): string {
  return p.length > 1 ? p.replace(/[\\/]+$/, "") : p;
}

/**
 * A refused `voice.start` as the old client throws it: the reason, then the reason code in
 * parentheses (`daemon-client-core.ts` setVoiceMode).
 */
function voiceModeError(error: unknown): Error {
  if (error instanceof DaemonRpcError) {
    const data = error.data as { reasonCode?: unknown } | undefined;
    const code = typeof data?.reasonCode === "string" ? data.reasonCode.trim() : "";
    return new Error(code ? `${error.userMessage} (${code})` : error.userMessage);
  }
  return error instanceof Error ? error : new Error(String(error));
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

/** `provider.installation.update.subscribe.response`'s payload. */
interface ProviderUpdatesSnapshot {
  provider: AgentProvider;
  update: ProviderInstallationUpdate | null;
  error: string | null;
  requestId: string;
}

type CliUpdate = Methods["provider.installation.update.start"]["result"];

function toInstallationUpdate({
  id,
  started_at,
  state,
  output,
  truncated,
}: CliUpdate): ProviderInstallationUpdate {
  const startedAt = new Date(started_at).toISOString();
  return {
    operation:
      state.status === "running"
        ? { id, startedAt, status: state.status }
        : {
            id,
            startedAt,
            status: state.status,
            finishedAt: new Date(state.finished_at).toISOString(),
            message: state.message,
          },
    output,
    truncated,
  };
}

function providerFeatures(capabilities: HostInfoResult["capabilities"]) {
  return {
    ...(capabilities.includes("provider_switching") ? { providerSwitching: true } : {}),
    // provider.instances.*: several accounts of one provider, which the app adds and removes.
    ...(capabilities.includes("provider_instances")
      ? { providerInstances: true, providerRemoval: true }
      : {}),
    // Legacy hosts still use the synchronous native button. The shared installation
    // component owns updates when the host can stream the operation.
    ...(capabilities.includes("provider_cli_update") &&
    !capabilities.includes("provider_update_tracking")
      ? { providerCliUpdate: true }
      : {}),
    ...(capabilities.includes("provider_cli_inspect") ? { providerInstallation: true } : {}),
    ...(capabilities.includes("provider_subagent_archive")
      ? { providerSubagentArchive: true }
      : {}),
    ...(capabilities.includes("provider_subagents")
      ? {
          providerSubagents: true,
          projectedSubagentTimeline: true,
          providerSubagentNesting: true,
        }
      : {}),
  };
}

function offline(): DaemonConnectionError {
  return new DaemonConnectionError("Transport not connected");
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

interface DictationStartResult {
  session: string;
  channel: number;
  preview?: boolean;
}

interface StartDictationStreamOptions {
  timeoutMs?: number;
}

const DICTATION_START_TIMEOUT_MS = 30_000;
/**
 * The host transcribes the whole clip in this call and limits that work by the clip's length. The
 * app repeats a clip that timed out, so giving up early would only transcribe it again.
 */
const DICTATION_FINISH_TIMEOUT_MS = 30 * 60_000;

function unknownDictation(dictationId: string): DictationStreamError {
  return new DictationStreamError(`No dictation stream ${dictationId}`, { retryable: true });
}

interface DictationSession {
  chain: Promise<DictationStartResult>;
  previewTimer?: ReturnType<typeof setTimeout>;
  previewAbort: AbortController;
}

const DICTATION_PREVIEW_INTERVAL_MS = 4_000;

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
  private readonly schedules = createScheduleApi(
    <T>(method: string, params: unknown) => this.call<T>(method, params),
    normalizePath,
    () => this.hostInfo?.capabilities.includes("schedule_mode") ?? false,
  );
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
  /** Stops for everything this client holds open, so `close()` ends them on a shared connection. */
  private readonly live = new Set<() => void>();
  private readonly eventFeeds = new Set<OwnedController<unknown>>();
  /** Open observeAgentBackgroundWork feeds. */
  private readonly workFeeds = new Map<OwnedController<unknown>, string | undefined>();
  private readonly workSubscriptions = new Map<string, { close(): void }>();
  private readonly archiveUpdates: boolean;
  private readonly subagentPollMs: SubagentPollMs;
  private readonly workspaceCreateTimeoutMs: number;
  /** See RustTopicSource.onCalled. */
  private readonly callListeners = new Set<(method: string, params: unknown) => void>();
  private topicSource: RustTopicSource | null = null;
  private readonly dictation = new Map<string, DictationSession>();
  private voice: VoiceSession | null = null;
  // The UI includes option edits in its request key. One model probe is
  // sufficient while editing the same draft, including concurrent reads.
  private draftProbe: {
    key: string;
    expires: number;
    result: Promise<Methods["provider.controls.list"]["result"]>;
  } | null = null;
  private providerLoad: Promise<ProviderInfo[]> | null = null;
  private providerList: ProviderInfo[] | null = null;
  private providersFetchedAt: string | null = null;
  private accountLoad: Promise<ProviderAccount[]> | null = null;
  /** Why the last refresh of an account's models failed, by provider id. */
  private readonly probeErrors = new Map<string, string>();
  /**
   * The token this client chose to redeem `config.invite` with. Once connected, the app saves it
   * as the host's password in place of the invite (docs/rs-accounts.md, "Invitations").
   */
  readonly inviteToken: string | undefined;
  private readonly closedMessage: string | undefined;
  /** Connects through the app's encrypted relay transport. */
  private readonly relayed: boolean;

  constructor(config: DaemonClientConfig) {
    this.closedMessage = config.closedMessage;
    this.archiveUpdates = config.capabilities?.[CLIENT_CAPS.providerSubagentArchive] === true;
    this.subagentPollMs = { ...SUBAGENT_POLL_MS, ...config.subagentPollMs };
    this.workspaceCreateTimeoutMs = config.workspaceCreateTimeoutMs ?? 60_000;
    this.logger = config.logger ?? {
      debug: () => {},
      info: () => {},
      warn: (obj, msg) => console.warn(msg, obj),
      error: (obj, msg) => console.error(msg, obj),
    };
    this.relayed = isRelayedFactory(config.transportFactory);
    const route = (config.transportFactory as { [ROUTE]?: RouteMarker } | undefined)?.[ROUTE];
    if (route) {
      this.conn = route.origin.conn;
      this.host = route.host;
      this.ownsConnection = false;
      this.watchRoute(route.host);
    } else {
      // Redeeming an invitation: this client chooses its own token, unless the app gave one.
      const invite = config.invite?.trim() || undefined;
      const given = tokenFrom(config);
      const inviteKey = `${config.url} ${invite}`;
      const token =
        given ?? (invite ? (spentInviteTokens.get(inviteKey) ?? newClientToken()) : undefined);
      if (invite && !given) this.inviteToken = token;
      this.conn = new Connection({
        url: config.url,
        transportFactory: dialsRelayDirectly(config)
          ? refuseRelay
          : (config.transportFactory ??
            createWebSocketTransportFactory(config.webSocketFactory ?? defaultWebSocketFactory)),
        relayed: this.relayed,
        token,
        credential: config.localCredential,
        acceptServerId: config.acceptServerId,
        ...(invite
          ? {
              invite,
              onInviteConsumed: () => {
                spentInviteTokens.delete(inviteKey);
                config.onInviteConsumed?.();
              },
              onInviteSpentUnaccepted: () => {
                if (token && !given) spentInviteTokens.set(inviteKey, token);
              },
            }
          : {}),
        clientName: config.clientId,
        identity: {
          clientId: config.clientId,
          clientType: config.clientType,
          appVersion: config.appVersion,
          clientInfo: config.clientInfo,
        },
        connectTimeoutMs: config.connectTimeoutMs,
        reconnect: config.reconnect,
        liveness: config.livenessHeartbeat === false ? false : undefined,
        frameCodecs: config.frameCodecs,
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
    for (const id of this.dictation.keys()) this.cancelDictationStream(id);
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
    // The member's build as the origin last reported it. A routed client gets no welcome when
    // the member's daemon restarts (the origin's socket stays up), so a new build or a return
    // from unreachable is the signal to re-read its `host.info` and recompute the features.
    let build: string | null = null;
    const noteBuild = (h: HostInfo) => {
      if (h.id !== host) return;
      const next = `${h.version ?? ""}-${h.revision ?? ""}`;
      const changed = build !== null && next !== build;
      build = next;
      if (changed) this.reloadServerInfo();
    };
    const settle = () => {
      const next = reachable.get(host) ?? false;
      if (next === this.routeReachable) return;
      if (next && this.routeReachable === false) this.reloadServerInfo();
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
        snapshot: (value, info) => {
          // A resumed subscription with no snapshot preserves the daemon's previous state and
          // continues with deltas. Treating its undefined ack as an empty collection makes every
          // routed host look offline until the next host-directory change.
          if (info.resumed) return;
          reachable.clear();
          for (const h of (Array.isArray(value) ? value : []) as HostInfo[]) {
            reachable.set(h.id, h.reachable);
            noteBuild(h);
          }
          settle();
        },
        delta: (value) => {
          const d = value as CollectionDelta<HostInfo>;
          if (d.op === "upsert") {
            reachable.set(d.item.id, d.item.reachable);
            noteBuild(d.item);
          } else reachable.delete(d.id);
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

  /** The token for later connections. A routed client signs in with its origin's. */
  setPassword(password: string | undefined): void {
    if (this.ownsConnection) this.conn.setToken(password || undefined);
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

  get helloRejection(): DaemonHelloRejection | null {
    return this.conn.authFailure?.rejection ?? null;
  }

  /** The app's relay transport opens in protected mode or not at all. */
  get relaySecurityFloor(): "protected" | undefined {
    return this.relayed ? "protected" : undefined;
  }

  getFrameCodecs(): readonly never[] {
    return [];
  }

  get authFailureReason(): DaemonAuthFailureReason | null {
    return this.conn.authFailure?.reason ?? null;
  }

  get supportsDrain(): boolean {
    return false;
  }

  /** For the app's relay upload limit: RS sends small records, so the relay's message cap is moot. */
  get isRelayed(): boolean {
    return false;
  }

  /**
   * Plugin sign-in. The app gates it on `features.pluginAuthentication`, which RS never sets:
   * Rust plugins have no JS sign-in flow (PLUGINS-SPEC.md), so every call fails as unsupported.
   */
  get authentication(): OldDaemonClient["authentication"] {
    return UNSUPPORTED_AUTHENTICATION;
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

  /** RS has no device keys, so a sign-in never replaces a credential the app should revoke. */
  get signedInAnew(): boolean {
    return false;
  }

  /** The configured reason, for clients derived from this one. */
  getClosedMessage(): string | undefined {
    return this.closedMessage;
  }

  /** Throws once this client is closed, saying why. */
  assertOpen(): void {
    if (!this.disposed) return;
    throw new DaemonConnectionError(this.closedMessage ?? "Daemon client is disposed");
  }

  /**
   * What the connected host supports. Throws while there is none: nothing is known about it, so a
   * caller must not tell the user to update it (TS #14910).
   */
  hostFeatures(): ServerInfoStatusPayload["features"] {
    this.assertOpen();
    if (!this.serverInfo || this.getConnectionState().status !== "connected") throw offline();
    return this.serverInfo.features;
  }

  /** The host advertises background workspaces and agents (`features.backgroundWorkspaces`). */
  supportsBackgroundWorkspaces(): boolean {
    return this.getLastServerInfoMessage()?.features?.backgroundWorkspaces === true;
  }

  /** Routed: the member's daemon changed under the origin; re-read its `host.info`. */
  private reloadServerInfo(): void {
    const welcome = this.conn.welcome;
    if (this.disposed || !welcome || !this.serverInfoLoad) return;
    this.serverInfoLoad = this.serverInfoLoad.then(() => this.refreshServerInfo(welcome));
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
    this.draftProbe = null;
    const nativeFiles = info.capabilities.includes("native_file_targets");
    const dictation = info.capabilities.includes("dictation");
    const voice = await this.voiceCapability();
    this.serverInfo = {
      status: "server_info",
      protocolVersion: info.protocol,
      serverId: info.id,
      hostname: info.name,
      machineKind: info.machine_kind,
      version: info.version,
      versionLabel: info.version_label || buildVersionLabel(info.version, info.revision),
      capabilities: {
        voice: {
          dictation: {
            enabled: dictation,
            reason: dictation ? "" : "Dictation is off or cannot transcribe on this host",
          },
          voice,
        },
      },
      features: {
        ...mcpServerFeatures(info.capabilities),
        ...(info.capabilities.includes("github.search") ? { forgeSearch: true } : {}),
        ...(info.capabilities.includes("native_plugin_management")
          ? { nativePluginManagement: true }
          : {}),
        ...(info.capabilities.includes("projectless_workspaces")
          ? { projectlessWorkspaces: true }
          : {}),
        ...(info.capabilities.includes("workspace_multiplicity")
          ? { workspaceMultiplicity: true, checkoutWorktreeList: true }
          : {}),
        ...backgroundFeatures(info.capabilities),
        ...hiddenItemsFeature(info.capabilities),
        ...agentFeatures(info.capabilities),
        diffSubscription: true,
        // agent.tasks / agent.task.stop. Agents without `background_tasks` list nothing.
        // `canStop` is only true when the provider explicitly reports `can_stop`.
        agentBackgroundWork: true,
        agentBackgroundWorkStop: true,
        // "All changes" (trunk vs the working copy); see view-models/git-diff.ts jjDiffParams.
        checkoutDiffAll: true,
        terminalCollection: true,
        ...terminalFeatures(info.capabilities),
        // The pane reads `terminal.output` itself (terminal-stream-controller.rust.ts); it
        // refuses to attach without this flag.
        "terminal-restore-modes": true,
        // Project ids are stable and `project.open` registers a folder (addProject).
        projectAdd: true,
        stableProjectIdentity: true,
        // project.create; see createProjectDirectory.
        projectCreateDirectory: true,
        // Expanded entries only (no snapshotHash); see getProvidersSnapshot.
        providersSnapshot: true,
        // vt100's formatted replay carries the input modes (DECCKM, bracketed paste, mouse).
        "terminal-input-mode-replay": true,
        // terminal.resize takes intent claim/update and a client id; see sendTerminalInput.
        "terminal-size-ownership": true,
        // file.write / fs.file / fs.entry.*, the app still observes fs.file directly.
        workspaceFileEditing: nativeFiles,
        // The chat outline and find, served from the store's timeline
        // (packages/app/src/timeline/store-timeline-owner.rust.ts).
        agentTimelinePromptIndex: true,
        fileByteWrites: nativeFiles,
        fsEntryOps: nativeFiles,
        fsEntryDuplicate: nativeFiles,
        // project.remove / project.clone.github (a pasted URL or owner/repo; no repository search).
        projectRemove: true,
        workspaceMarkUnread: info.capabilities.includes("workspace_mark_unread"),
        projectSuggestions: info.capabilities.includes("project_suggestions"),
        projectGithubClone: info.capabilities.includes("project_clone_github"),
        // skill.list / skill.select / skill.uninstall.
        skillManagement: true,
        // Rust-only surfaces the app gates on: notify.* (ntfy instead of Expo push) and
        // project.trust* with `project_untrusted` attention; see getNotifyConfig, trustProject.
        ntfyNotifications: true,
        projectTrust: true,
        // permission.grant.*: let an agent answer permission requests for agents the user names;
        // see createPermissionGrant.
        permissionGrants: info.capabilities.includes("permission_grants"),
        // daemon.status formatted as text; see collectDiagnostics.
        daemonDiagnostics: true,
        // workspace.setups / workspace.setup / workspace.setup.run; the app holds the topics
        // (panels/use-workspace-setup-snapshot.rust.ts).
        workspaceSetupObservation: true,
        workspaceSetupRun: true,
        // daemon.clients: the Devices view's connected clients, observed live.
        connectedClients: true,
        // speech.settings.* through get/patchDaemonConfig `features`; see voiceCapability.
        ...(info.capabilities.includes("speech") ? { speechSettings: true } : {}),
        // Rust-only: the Voice page offers Groq for dictation and voice mode speaking and
        // listening, using the host's Groq key (`groq.key.*`).
        ...(info.capabilities.includes("speech.groq")
          ? { groqTextToSpeech: true, groqSpeechToText: true }
          : {}),
        // usage.list; see listUsageReports.
        ...(this.hostHasUsage() ? { usageSources: true } : {}),
        // usage.features.record; the app counts UI feature uses only when this is set (src/feature-usage).
        ...(info.capabilities.includes("usageFeatures") ? { usageFeatures: true } : {}),
        // The app's Created and Last prompt sorts (projects/workspace-structure.ts) read each
        // workspace's times, which the app derives from the Rust workspace and agent records.
        workspaceSortTimes: true,
        // workspace.unarchive brings back the archive's agents; see undoWorkspaceArchive.
        workspaceArchiveUndo: true,
        ...(info.capabilities.includes("workspace_archive_warnings")
          ? { workspaceArchiveWarnings: true }
          : {}),
        // workspace.archive.list feeds the sidebar's Archived dock; see listArchivedWorkspaces.
        ...(info.capabilities.includes("workspace_archive_list")
          ? { workspaceArchiveList: true }
          : {}),
        ...(info.capabilities.includes("archive_heads")
          ? { archiveHeads: true, archivedAgentsFilter: true }
          : {}),
        ...(info.capabilities.includes("workspace_recovery") ? { workspaceRecovery: true } : {}),
        unarchiveAgent: true,
        // relay.*: the Rust row in host settings, and TS's relay pairing gates for the invite form.
        ...(info.capabilities.includes("relay")
          ? { relay: true, daemonStatusRpc: true, relayConfig: true }
          : {}),
        ...(info.capabilities.includes("daemon_holder_restart")
          ? { agentHolderRestart: true }
          : {}),
        ...providerFeatures(info.capabilities),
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
  // The app lists each parent once when the pane mounts. Keep checking for late
  // launches until disconnect or parent removal. Slow down long-idle watches.

  private readonly subagentWatches = new Map<string, SubagentWatch>();

  async listProviderSubagents(
    parentAgentId: string,
    options: NonNullable<Parameters<OldDaemonClient["listProviderSubagents"]>[1]> = {},
  ): Promise<ProviderSubagentListPayload> {
    const watch = this.subagentWatch(parentAgentId);
    const { subagents } = await this.readSubagents(watch, options.includeArchived, options.timeout);
    // Opted-in watchers keep archived descriptors so polls can upsert the
    // stamp. Other clients see a removal, even after an inclusive list.
    const visible = subagents.filter((s) => s.archivedAt == null);
    watch.known = new Map(
      (this.archiveUpdates ? subagents : visible).map((s) => [s.id, JSON.stringify(s)]),
    );
    return {
      requestId: this.requestId(options.requestId),
      parentAgentId,
      subagents: options.includeArchived ? subagents : visible,
      error: null,
    };
  }

  async archiveProviderSubagents(
    parentAgentId: string,
    options: NonNullable<Parameters<OldDaemonClient["archiveProviderSubagents"]>[1]> = {},
  ): Promise<Awaited<ReturnType<OldDaemonClient["archiveProviderSubagents"]>>> {
    if (!this.serverInfo?.features?.providerSubagentArchive) {
      throw new Error("Update the host to archive provider subagents.");
    }
    const result = await this.call<Methods["agent.provider_subagents.archive"]["result"]>(
      "agent.provider_subagents.archive",
      {
        id: parentAgentId,
        subagent_ids: options.subagentIds,
        parent_subagent_id: options.parentSubagentId,
      },
      options.timeout,
    );
    return {
      requestId: this.requestId(options.requestId),
      parentAgentId,
      archived: result.archived.map((a) => ({
        subagentId: a.subagent_id,
        archivedAt: iso(a.archived_at),
      })),
      skippedIds: result.skipped_ids,
      error: null,
    };
  }

  async fetchProviderSubagentTimeline(
    parentAgentId: string,
    subagentId: string,
    options: FetchProviderSubagentTimelineOptions = {},
  ): Promise<ProviderSubagentTimelinePayload> {
    const watch = this.subagentWatch(parentAgentId);
    const { params, direction, stale } = subagentTimelineRequest(
      parentAgentId,
      subagentId,
      options,
    );
    const page = await this.call<WireSubagentTimeline>(
      "agent.subagent.timeline",
      params,
      options.timeout,
    );
    if (page.descriptor) await this.loadSubagentParent(watch);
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
      ...(page.descriptor
        ? {
            descriptor: toSubagentDescriptor(
              page.descriptor,
              parentAgentId,
              watch.provider ?? "unknown",
              watch.cwd,
            ),
          }
        : {}),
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

  private async loadSubagentParent(watch: SubagentWatch): Promise<void> {
    if (watch.provider) return;
    const agent = await this.agentById(watch.parentAgentId);
    if (agent) {
      watch.cwd = (await this.workspaceById(agent.workspace_id))?.path ?? null;
      watch.provider = agent.provider;
    }
  }

  private async readSubagents(
    watch: SubagentWatch,
    includeArchived = false,
    timeout?: number,
  ): Promise<{ subagents: ProviderSubagentListPayload["subagents"] }> {
    const id = watch.parentAgentId;
    const [list] = await Promise.all([
      this.call<WireSubagentList>(
        "agent.subagents",
        { id, ...(includeArchived || this.archiveUpdates ? { include_archived: true } : {}) },
        timeout,
      ),
      this.loadSubagentParent(watch),
    ]);
    watch.active = list.active;
    this.scheduleSubagentPoll(watch);
    const provider = watch.provider ?? "unknown";
    return {
      subagents: list.subagents.map((s) => toSubagentDescriptor(s, id, provider, watch.cwd)),
    };
  }

  private scheduleSubagentPoll(watch: SubagentWatch): void {
    if (this.disposed || watch.timer !== undefined) return;
    if (this.subagentWatches.get(watch.parentAgentId) !== watch) return;
    const ms = this.subagentPollMs;
    let delay = ms.active;
    if (!watch.active) {
      delay = Date.now() - watch.askedAt <= ms.watch ? ms.idle : ms.idleAfterWatch;
    }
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
    // A missing child timeline must not end the watch for the entire parent.
    const result = await this.readSubagents(watch).catch((err: unknown) => {
      if (!isCode(err, "not_found")) throw err;
      if (this.subagentWatches.get(watch.parentAgentId) === watch) watch.stop();
      return null;
    });
    if (!result || this.subagentWatches.get(watch.parentAgentId) !== watch) return;
    const { subagents } = result;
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

  private call<T>(
    method: string,
    params: unknown,
    timeoutMs?: number,
    signal?: AbortSignal,
  ): Promise<T> {
    const result = this.conn.call<T>(method, params, { host: this.host, timeoutMs, signal });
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

  // Schedules: the Rust daemon's schedule.* RPCs, answered in the TS payload shapes
  // (./schedules.ts).
  async scheduleList(requestId?: string) {
    return this.schedules.list(requestId);
  }

  async scheduleInspect(options: { id: string; requestId?: string }) {
    return this.schedules.inspect(options);
  }

  async scheduleLogs(options: { id: string; requestId?: string }) {
    return this.schedules.logs(options);
  }

  async scheduleCreate(options: CreateScheduleOptions) {
    return this.schedules.create(options);
  }

  async scheduleUpdate(options: UpdateScheduleOptions) {
    return this.schedules.update(options);
  }

  async schedulePause(options: { id: string; requestId?: string }) {
    return this.schedules.pause(options, true);
  }

  async scheduleResume(options: { id: string; requestId?: string }) {
    return this.schedules.resume(options);
  }

  async scheduleDelete(options: { id: string; requestId?: string }) {
    return this.schedules.delete(options);
  }

  async scheduleRunOnce(options: { id: string; requestId?: string }) {
    return this.schedules.runOnce(options);
  }

  async searchForge(options: Omit<ForgeSearchRequest, "type" | "requestId">, requestId?: string) {
    if (!this.hostInfo?.capabilities.includes("github.search"))
      throw notSupported("GitHub issue and pull request search");
    const refs = await this.call<ForgeReference[]>("forge.search", {
      workspace: await this.workspaceIdFor(options.cwd),
      query: options.query,
      limit: options.limit,
      kinds: options.kinds,
    });
    return {
      items: refs.map((ref) => ({
        forge: "github",
        kind: ref.kind,
        number: ref.number,
        title: ref.title,
        url: ref.url,
        state: ref.state,
        labels: ref.labels,
        body: ref.body ?? null,
        baseRefName: ref.base_ref_name ?? null,
        headRefName: ref.head_ref_name ?? null,
        updatedAt: ref.updated_at ?? undefined,
      })),
      authState: "authenticated",
      error: null,
      requestId: this.requestId(requestId),
    };
  }

  async searchGitHub(options: Omit<GitHubSearchRequest, "type" | "requestId">, requestId?: string) {
    const result = await this.searchForge(
      {
        ...options,
        kinds: options.kinds?.map((kind) => (kind === "github-pr" ? "change_request" : "issue")),
      },
      requestId,
    );
    return {
      ...result,
      featuresEnabled: true,
      githubFeaturesEnabled: true,
      items: result.items.map((item) =>
        Object.assign(item, {
          kind: item.kind === "change_request" ? "pr" : "issue",
        }),
      ),
    };
  }

  /** The active workspace for an old cwd-keyed request. */
  private async workspaceForCwd(cwd: string): Promise<Workspace | undefined> {
    const want = normalizePath(cwd);
    const listed = await this.call<Workspace[]>("workspace.list", {});
    return listed.find((ws) => normalizePath(ws.path) === want && !ws.archived);
  }

  private async workspaceIdFor(cwd: string): Promise<string> {
    const found = await this.workspaceForCwd(cwd);
    if (!found) throw new DaemonRpcError("not_found", `No workspace at ${cwd}`);
    return found.id;
  }

  /** Whether `name` is a local bookmark. Git accepts `@`, so `a@b` can be local or `a` on `b`. */
  private async isLocalBookmark(name: string | undefined, cwd: string | undefined) {
    if (!name?.includes("@")) return true;
    const workspace = cwd ? await this.workspaceForCwd(cwd) : undefined;
    if (!workspace) return false;
    const bookmarks = await this.call<JjBookmark[]>("jj.bookmarks", {
      workspace_id: workspace.id,
    });
    return bookmarkRefs(bookmarks).some((ref) => ref.hasLocal && ref.name === name);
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
   * An agent as the old snapshot. Pending permissions, session options, provider modes
   * and attention are the app's agent feed's (agent-feed.rust.ts), so they are empty.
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
      hasCapability: (name) => this.hostInfo?.capabilities.includes(name) === true,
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
      onConnected: (listener) => {
        if (this.host === undefined) {
          return this.conn.onState((state) => {
            if (state.status === "connected") listener();
          });
        }
        // Routed: the origin's socket stays up while the link to the member drops and comes
        // back, so the member coming back reachable is the reconnect. Without it, subscriptions
        // that failed during the outage waited out their backoff (up to 30 s) after the link
        // was back.
        let connected = this.getConnectionState().status === "connected";
        const onState = (state: ConnectionState) => {
          const now = state.status === "connected";
          if (now && !connected) listener();
          connected = now;
        };
        const off = this.conn.onState((state) => onState(this.routed(state)));
        this.routeListeners.add(onState);
        return () => {
          off();
          this.routeListeners.delete(onState);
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
    return {
      agent: toAgentSnapshot(agent, { workspace: ws }),
      project: ws ? toPlacement(ws, project) : null,
    };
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

  async fetchAgent(
    input: FetchAgentOptions | string,
    legacy?: { requestId?: string } | string,
  ): Promise<FetchAgentResult | null> {
    void legacy;
    const agentId = typeof input === "string" ? input : input.agentId;
    const agent = await this.agentById(agentId);
    if (!agent) return null;
    const ws = await this.workspaceById(agent.workspace_id);
    const project = ws?.project_id ? await this.projectById(ws.project_id) : undefined;
    return this.agentEntry(
      agent,
      new Map(ws ? [[ws.id, ws]] : []),
      new Map(project ? [[project.id, project]] : []),
    );
  }

  // COMPAT(toolPolicyEvaluation): added in v0.21.0, remove after 2027-06-08.
  private requireToolPolicyEvaluation(options: CreateAgentRequestOptions): void {
    const policy = options.config?.toolPolicy ?? options.toolPolicy;
    if (
      policy &&
      (policy.unmatched !== undefined ||
        policy.denyMessage !== undefined ||
        policy.preapproved.some((ref) => ref.kind === "tool")) &&
      !this.serverInfo?.features?.toolPolicyEvaluation
    ) {
      throw new Error("Update the host to use this tool policy.");
    }
  }

  async createAgent(options: CreateAgentRequestOptions): Promise<AgentSnapshotPayload> {
    this.requireToolPolicyEvaluation(options);
    const workspaceId =
      options.workspaceId ?? (await this.workspaceIdFor(options.cwd ?? options.config?.cwd ?? ""));
    const provider = options.provider ?? options.config?.provider;
    if (!provider) throw new DaemonRpcError("bad_request", "createAgent needs a provider");
    const params: Record<string, unknown> = { workspace_id: workspaceId, provider };
    const prompt = promptWithAttachments(options.initialPrompt ?? "", options.attachments);
    if (prompt) params.prompt = prompt;
    // A photo attached to a new chat's first message goes with that prompt.
    const images = (options.images ?? []).map((i) => ({ mime: i.mimeType, base64: i.data }));
    if (images.length > 0) params.images = images;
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
    const profileOptions = checkedSessionOptions({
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
    const toolPolicy = options.config?.toolPolicy ?? options.toolPolicy;
    if (toolPolicy) {
      // The daemon answers the requests it covers on every provider (`tool_policy` capability).
      params.tool_policy = {
        preapproved: toolPolicy.preapproved,
        ...(toolPolicy.unmatched ? { unmatched: toolPolicy.unmatched } : {}),
        ...(toolPolicy.denyMessage !== undefined ? { deny_message: toolPolicy.denyMessage } : {}),
      };
    }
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
    message: string,
    options: SendMessageOptions = {},
  ): Promise<AgentMessageReceipt> {
    const text = promptWithAttachments(message, options.attachments);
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
    const receipt = await this.call<PromptResult>("agent.prompt", {
      id: agentId,
      text,
      images,
      ...(op ? { op } : {}),
    });
    if (!receipt?.queued) return {};
    if (options.activeTurnBehavior !== "interrupt") return { deliveryStatus: "queued" };
    // Promote the accepted ID, including on an op retry. Cancelling first would
    // pause unrelated rows and could lose the replacement during a disconnect.
    try {
      await this.call("agent.queue.promote", {
        id: agentId,
        prompt: receipt.prompt,
        behavior: "interrupt",
      });
    } catch (error) {
      // A natural turn end can dispatch it between admission and promotion.
      if (!isCode(error, "not_found")) throw error;
    }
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
        options: {
          ...checkedSessionOptions(options.providerOptions ?? {}),
          ...modelParams.options,
        },
        prompt: promptWithAttachments(options.text, options.attachments),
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
    return { archivedAt: iso(agent?.archived_at ?? agent?.updated_at ?? Date.now()) };
  }

  async unarchiveAgent(agentId: string): Promise<void> {
    await this.call("agent.unarchive", { id: agentId });
  }

  async refreshAgent(agentId: string, requestId?: string) {
    const agent = await this.call<Agent>("agent.get", { id: agentId });
    if (agent.archived) await this.call("agent.unarchive", { id: agentId });
    else await this.call("agent.session.reload", { id: agentId });
    return {
      status: "agent_refreshed" as const,
      agentId,
      requestId: this.requestId(requestId),
      historyDiverged: false,
    };
  }

  /** Validate all labels before renaming or changing a tab. */
  async updateAgent(
    agentId: string,
    updates: { name?: string; labels?: Record<string, string> },
  ): Promise<void> {
    const labels = Object.entries(updates.labels ?? {});
    if (
      labels.some(
        ([label, value]) =>
          !isOpenAgentTabLabel(label) ||
          label === getOpenAgentTabLabel("") ||
          (value !== "true" && value !== "false"),
      )
    ) {
      throw notSupported("Changing agent labels");
    }
    if (updates.name !== undefined)
      await this.call("agent.rename", { id: agentId, title: updates.name });
    for (const [label, value] of labels) {
      await this.call("agent.tab.set", {
        id: agentId,
        client: label.slice(getOpenAgentTabLabel("").length),
        open: value === "true",
      });
    }
  }

  async deleteAgent(agentId: string): Promise<void> {
    await this.call("agent.delete", { id: agentId });
  }

  /** Archives each agent and removes each terminal; the result lists what succeeded. */
  async closeItems(
    input: { agentIds?: string[]; terminalIds?: string[] },
    requestId?: string,
  ): Promise<Outbound<"close_items_response">["payload"]> {
    const ids = input.agentIds ?? [];
    const results: PromiseSettledResult<{ archivedAt: string }>[] = [];
    // Match the TS daemon's five concurrent archives, retaining input order.
    const pending = ids.entries();
    const worker = async () => {
      for (const [index, id] of pending) {
        try {
          results[index] = { status: "fulfilled", value: await this.archiveAgent(id) };
        } catch (reason) {
          results[index] = { status: "rejected", reason };
        }
      }
    };
    const [, terminals] = await Promise.all([
      Promise.all(Array.from({ length: Math.min(5, ids.length) }, worker)),
      Promise.allSettled((input.terminalIds ?? []).map((id) => this.killTerminal(id))),
    ]);
    const failedAgents = results.flatMap((r, i) =>
      r.status === "rejected" ? [{ agentId: ids[i], error: errorMessage(r.reason) }] : [],
    );
    return {
      agents: results.flatMap((r, i) =>
        r.status === "fulfilled" ? [{ agentId: ids[i], archivedAt: r.value.archivedAt }] : [],
      ),
      ...(failedAgents.length ? { failedAgents } : {}),
      terminals: terminals.map((r, i) => ({
        terminalId: (input.terminalIds ?? [])[i],
        success: r.status === "fulfilled" && r.value.success,
      })),
      requestId: this.requestId(requestId),
    };
  }

  async fetchAgentHistory(
    options?: FetchAgentHistoryOptions,
  ): Promise<Outbound<"fetch_agent_history_response">["payload"]> {
    const { filter, page, search } = options ?? {};
    const cursor = historyCursor(page?.cursor);
    const limit = page?.limit ?? 200;
    const query = search?.trim();
    const params = historyParams(filter);
    const [agents, workspaceList, projectList] = await Promise.all([
      this.call<Agent[]>("agent.list", params),
      this.call<Workspace[]>("workspace.list", {}),
      this.call<Project[]>("project.list", {}),
    ]);
    const workspaces = new Map(workspaceList.map((w) => [w.id, w]));
    const projects = new Map(projectList.map((p) => [p.id, p]));
    const entries: FetchAgentsEntry[] = [];
    let nextCursor: string | null = null;
    const { rows, historyOrder } = historyRows(agents, options);
    let last: HistoryKey | undefined;
    for (const row of rows.sort(historyOrder)) {
      const { agent } = row;
      if (filter?.excludeSubagents && agent.parent) continue;
      if (cursor && historyOrder(row, cursor) <= 0) continue;
      const entry = this.agentEntry(agent, workspaces, projects);
      if (!historyMatches(entry, query, Boolean(params.workspace_id))) continue;
      if (last && entries.length === limit) {
        nextCursor = `${last.time}:${last.id}`;
        break;
      }
      entries.push(entry);
      last = row;
    }
    return {
      requestId: this.requestId(options?.requestId),
      entries,
      pageInfo: {
        nextCursor,
        prevCursor: page?.cursor ?? null,
        hasMore: nextCursor !== null,
      },
    };
  }

  async setAgentMode(agentId: string, modeId: string, guard?: ProviderGuard): Promise<null> {
    if (guard?.expectedProvider) return this.applyAgentConfig(agentId, { modeId }, guard);
    await this.call("agent.set_mode", { id: agentId, mode: modeId });
    return null;
  }

  /** A model listed as `model[effort]` variants keeps the agent's effort when it has one. */
  async setAgentModel(
    agentId: string,
    modelId: string | null,
    guard?: ProviderGuard,
  ): Promise<void> {
    if (guard?.expectedProvider) {
      await this.applyAgentConfig(agentId, { modelId }, guard);
      return;
    }
    if (modelId === null) throw notSupported("Resetting the model");
    const agent = await this.agentById(agentId);
    const models = agent ? await this.providerModels(agent.provider) : [];
    const effort = agent?.model ? splitEffort(agent.model).effort : null;
    await this.call("agent.set_model", {
      id: agentId,
      model: agentModelId(models, modelId, effort),
    });
  }

  private async providerModels(provider: string): Promise<ProviderInfo["models"]> {
    return (await this.loadProviders()).find((p) => p.id === provider)?.models ?? [];
  }

  /** Each key is an `agent.set_option`. ACP options have no reset, so `null` is unsupported. */
  async setAgentOptions(
    agentId: string,
    patch: Record<string, unknown>,
    guard?: ProviderGuard,
  ): Promise<null> {
    if (guard?.expectedProvider) return this.applyAgentConfig(agentId, { options: patch }, guard);
    for (const [key, value] of Object.entries(checkedSessionOptions(patch))) {
      await this.call("agent.set_option", { id: agentId, key, value });
    }
    return null;
  }

  /** The thinking level is the session option in the `thought_level` category. */
  async setAgentThinkingOption(
    agentId: string,
    thinkingOptionId: string | null,
    guard?: ProviderGuard,
  ): Promise<null> {
    if (guard?.expectedProvider) return this.applyAgentConfig(agentId, { thinkingOptionId }, guard);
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
    const settings = checkedSessionOptions(rawOptions);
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
    if (!this.hostInfo?.capabilities.includes("agent_directory_live"))
      throw new Error("Update the host to answer permissions.");
    const answers = formAnswers(response);
    const params: PermissionDecisionParams = {
      id: agentId,
      request_id: requestId,
      behavior: response.behavior,
      selected_action_id: response.selectedActionId,
      answers: answers
        ? Object.fromEntries(
            Object.entries(answers).filter(
              (entry): entry is [string, string] => typeof entry[1] === "string",
            ),
          )
        : undefined,
    };
    await this.call("agent.permission.decide", params, timeoutMs);
  }

  /** The owner removes the request and publishes the new row before acknowledging it. */
  async respondToPermissionAndWait(
    agentId: string,
    requestId: string,
    response: AgentPermissionResponse,
    timeout = 15000,
  ): Promise<{ agentId: string; requestId: string; resolution: AgentPermissionResponse }> {
    await this.respondToPermission(agentId, requestId, response, timeout);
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
    return tasks.map((task) => this.toBackgroundWorkItem(task));
  }

  private toBackgroundWorkItem(task: BackgroundTask): AgentBackgroundWorkItemPayload {
    const item: AgentBackgroundWorkItemPayload = {
      id: task.id,
      kind: task.kind,
      description: task.description ?? null,
      startedAt: new Date(task.started_at).toISOString(),
      canStop: task.can_stop === true,
      stopToken: task.id,
    };
    if (task.command) item.command = task.command;
    return item;
  }

  async listAgentBackgroundWork(
    agentId: string,
    _options?: { requestId?: string; timeout?: number },
  ): Promise<AgentBackgroundWorkItemPayload[]> {
    const items = await this.backgroundWork(agentId);
    if (items) this.watchBackgroundWork(agentId);
    return items ?? [];
  }

  async stopAgentBackgroundWork(
    agentId: string,
    item: AgentBackgroundWorkItemPayload,
    _options?: { requestId?: string; timeout?: number },
  ): Promise<void> {
    if (!item.canStop || !item.stopToken) throw new Error("Background work cannot be stopped.");
    await this.call("agent.task.stop", { id: agentId, task_id: item.stopToken }, 30_000);
  }

  // RS lists each registered connection. There is no separate internal-client filter.
  async listConnectedClients(_options?: {
    includeInternal?: boolean;
  }): Promise<DaemonClientsSnapshot> {
    const result = await this.call<Methods["daemon.clients.list"]["result"]>(
      "daemon.clients.list",
      {},
    );
    return this.connectedClientsSnapshot(result.sessions);
  }

  private connectedClientsSnapshot(sessions: RsClientSession[]): DaemonClientsSnapshot {
    const mine = this.conn.welcome?.session_id;
    return { sessions: sessions.map((s) => toDaemonSessionSummary(s, mine)) };
  }

  /**
   * The connected clients, live: the daemon's `daemon.clients` topic, mapped to the session shape
   * the Devices view reads. The entry for this connection is `isCurrentSession`, matched on the
   * session id the welcome named.
   */
  observeConnectedClients(): OwnedSubscription<DaemonClientsSnapshot> {
    let handle: { close(): void } | undefined;
    const ctl = this.own<DaemonClientsSnapshot>(() => handle?.close());
    const toSnapshot = (value: unknown): DaemonClientsSnapshot => {
      const list = Array.isArray(value) ? value : (value as { sessions?: unknown }).sessions;
      const sessions = (Array.isArray(list) ? list : []) as RsClientSession[];
      return this.connectedClientsSnapshot(sessions);
    };
    handle = this.conn.subscribe(
      "daemon.clients",
      {},
      {
        snapshot: (value) => ctl.snapshot(toSnapshot(value)),
        delta: (value) =>
          ctl.update({
            type: "daemon.clients.changed",
            payload: { subscriptionId: "daemon.clients", ...toSnapshot(value) },
          }),
        closed: (error) => ctl.fail(error),
      },
    );
    return ctl.subscription;
  }

  // ---------------------------------------------------------------- external MCP server

  async listTunnelProviders(
    requestId?: string,
  ): ReturnType<OldDaemonClient["listTunnelProviders"]> {
    // RS serves local and custom URLs but has no tunnel providers.
    return { requestId: this.requestId(requestId), providers: [] };
  }

  private requireMcpServer(oauth = false): void {
    const features = this.serverInfo?.features;
    if (!features?.mcpServer || (oauth && !features.mcpServerOAuth)) {
      throw this.unsupported(oauth ? "MCP server sign-in" : "MCP server");
    }
  }

  private mcpSignInEnabled = false;
  private readonly mcpRefresh = {
    status: new Set<() => void>(),
    access: new Set<() => void>(),
  };

  private rememberMcpStatus(status: McpServerStatus): McpServerStatus {
    const enabled = status.enabled && status.auth.oauth === true;
    if (this.mcpSignInEnabled !== enabled) {
      this.mcpSignInEnabled = enabled;
      for (const refresh of this.mcpRefresh.access) refresh();
    }
    return status;
  }

  async getMcpServerStatus(): Promise<McpServerStatus> {
    this.requireMcpServer();
    const { status } = await this.call<{ status: McpServerStatus }>("mcp_server.get_status", {});
    return this.rememberMcpStatus(status);
  }

  async configureMcpServer(
    patch: Parameters<OldDaemonClient["configureMcpServer"]>[0],
  ): Promise<McpServerStatus> {
    this.requireMcpServer();
    const { status } = await this.call<{ status: McpServerStatus }>("mcp_server.configure", patch);
    for (const refresh of this.mcpRefresh.status) refresh();
    return this.rememberMcpStatus(status);
  }

  async listMcpServerAccess(): Promise<McpServerAccess> {
    this.requireMcpServer();
    return this.call("mcp_server.access.list", {});
  }

  async createMcpServerToken(
    input: Parameters<OldDaemonClient["createMcpServerToken"]>[0],
  ): ReturnType<OldDaemonClient["createMcpServerToken"]> {
    this.requireMcpServer();
    const result = await this.call<Awaited<ReturnType<OldDaemonClient["createMcpServerToken"]>>>(
      "mcp_server.tokens.create",
      input,
    );
    for (const refresh of this.mcpRefresh.access) refresh();
    return result;
  }

  async revokeMcpServerCredential(credentialId: string): Promise<boolean> {
    this.requireMcpServer();
    const { revoked } = await this.call<{ revoked: boolean }>("mcp_server.credentials.revoke", {
      credentialId,
    });
    for (const refresh of this.mcpRefresh.access) refresh();
    return revoked;
  }

  async decideMcpServerApproval(
    input: Parameters<OldDaemonClient["decideMcpServerApproval"]>[0],
  ): Promise<void> {
    this.requireMcpServer(true);
    await this.call("mcp_server.approvals.decide", input);
    for (const refresh of this.mcpRefresh.access) refresh();
  }

  async createMcpServerApprovalCode(
    permissions: Parameters<OldDaemonClient["createMcpServerApprovalCode"]>[0],
  ): ReturnType<OldDaemonClient["createMcpServerApprovalCode"]> {
    this.requireMcpServer(true);
    return this.call("mcp_server.approval_codes.create", { permissions });
  }

  observeMcpServerStatus(): OwnedSubscription<{ status: McpServerStatus }> {
    return this.observeMcpServer("status", async () => ({
      status: await this.getMcpServerStatus(),
    }));
  }

  observeMcpServerAccess(): OwnedSubscription<McpServerAccess> {
    return this.observeMcpServer("access", () => this.listMcpServerAccess());
  }

  // The global approval prompt observes every host. Only poll frequently while
  // sign-in is enabled, and refresh immediately after local settings changes.
  private observeMcpServer<T>(
    kind: "status" | "access",
    read: () => Promise<T>,
  ): OwnedSubscription<T> {
    if (!this.serverInfo?.features?.mcpServer) return failedOwned(notSupported("MCP server"));
    let timer: ReturnType<typeof setTimeout> | undefined;
    let previous: string | undefined;
    let generation = 0;
    const ctl = this.own<T>(() => {
      clearTimeout(timer);
      this.mcpRefresh[kind].delete(refresh);
    });
    const refresh = async () => {
      clearTimeout(timer);
      const current = ++generation;
      try {
        const value = await read();
        if (ctl.released || current !== generation) return;
        const serialized = JSON.stringify(value);
        if (serialized !== previous) ctl.snapshot(value);
        previous = serialized;
      } catch (error) {
        if (ctl.released || current !== generation) return;
        previous = undefined;
        ctl.fail(error);
      }
      if (!ctl.released && current === generation) {
        timer = setTimeout(refresh, kind === "access" && this.mcpSignInEnabled ? 3000 : 60000);
      }
    };
    this.mcpRefresh[kind].add(refresh);
    void refresh();
    return ctl.subscription;
  }

  // ---------------------------------------------------------------- access
  // access.*: the same names minus `.request` and the same payloads, so these only rename the
  // method and echo the request id (docs/rs-accounts.md, wire mapping). The app reaches them only
  // behind `server_info.features.daemonAccounts`, which RS does not advertise yet.

  private async access<T extends { requestId: string }>(
    method: string,
    params: object,
    requestId: string | undefined,
  ): Promise<T> {
    const result = await this.call<Omit<T, "requestId">>(method, params);
    return { ...result, requestId: requestId ?? "" } as T;
  }

  getAccessStatus(requestId?: string): Promise<AccessStatusGetResponse["payload"]> {
    return this.access("access.status.get", {}, requestId);
  }

  /** RS always requires a token: the daemon refuses `open` and keeps the policy otherwise. */
  setAccessPolicy(
    input: { mode?: AccessMode; relayRequiresAuth?: boolean },
    requestId?: string,
  ): Promise<AccessPolicySetResponse["payload"]> {
    return this.access(
      "access.policy.set",
      {
        ...(input.mode !== undefined ? { mode: input.mode } : {}),
        ...(input.relayRequiresAuth !== undefined
          ? { relayRequiresAuth: input.relayRequiresAuth }
          : {}),
      },
      requestId,
    );
  }

  async listAccessAccounts(_requestId?: string): Promise<AccessAccountsSnapshot> {
    const result = await this.call<AccessAccountsSnapshot>("access.accounts.list", {});
    return {
      accounts: result.accounts,
      ...(result.invitations !== undefined ? { invitations: result.invitations } : {}),
    };
  }

  /**
   * The accounts directory, live: the daemon's `access.accounts` topic. The snapshot is the
   * `access.accounts.list` answer and each change an `access.accounts.changed` update, as the old
   * client's observation delivers them.
   */
  observeAccessAccounts(
    listener?: (snapshot: AccessAccountsSnapshot) => void,
  ): OwnedSubscription<AccessAccountsListResponse["payload"]> {
    let handle: { close(): void } | undefined;
    const ctl = this.own<AccessAccountsListResponse["payload"]>(() => handle?.close());
    const directory = (value: unknown): AccessAccountsSnapshot => {
      const v = value as AccessAccountsSnapshot;
      return {
        accounts: v.accounts ?? [],
        ...(v.invitations !== undefined ? { invitations: v.invitations } : {}),
      };
    };
    if (listener) {
      ctl.subscription.subscribe({
        snapshot: (snap) => listener(directory(snap)),
        update: (message) => {
          if (message.type === "access.accounts.changed") listener(directory(message.payload));
        },
      });
    }
    handle = this.conn.subscribe(
      "access.accounts",
      {},
      {
        snapshot: (value) => ctl.snapshot({ requestId: "", ...directory(value) }),
        delta: (value) =>
          ctl.update({
            type: "access.accounts.changed",
            payload: { subscriptionId: "access.accounts", ...directory(value) },
          }),
        closed: (error) => ctl.fail(error),
      },
    );
    return ctl.subscription;
  }

  updateAccessAccount(
    patch: Omit<AccessAccountUpdateRequest, "type" | "requestId">,
    requestId?: string,
  ): Promise<AccessAccountUpdateResponse["payload"]> {
    return this.access("access.account.update", patch, requestId);
  }

  revokeAccessAccount(
    accountId: string,
    requestId?: string,
  ): Promise<AccessAccountRevokeResponse["payload"]> {
    return this.access("access.account.revoke", { accountId }, requestId);
  }

  revokeAccessCredential(
    credentialId: string,
    requestId?: string,
  ): Promise<AccessCredentialRevokeResponse["payload"]> {
    return this.access("access.credential.revoke", { credentialId }, requestId);
  }

  setAccessAccountAvatar(
    input: { accountId?: string; source: AccessAvatarSource },
    requestId?: string,
  ): Promise<AccessAccountAvatarSetResponse["payload"]> {
    return this.access(
      "access.account.avatar.set",
      {
        ...(input.accountId !== undefined ? { accountId: input.accountId } : {}),
        source: input.source,
      },
      requestId,
    );
  }

  getAccessAccountAvatar(
    accountId: string,
    requestId?: string,
  ): Promise<AccessAccountAvatarGetResponse["payload"]> {
    return this.access("access.account.avatar.get", { accountId }, requestId);
  }

  setAccessSessionScope(
    sessionId: string,
    scope: SessionScope | null,
    requestId?: string,
  ): Promise<AccessSessionSetScopeResponse["payload"]> {
    return this.access("access.session.set_scope", { sessionId, scope }, requestId);
  }

  evictAccessSessions(
    target: { sessionId: string } | { accountId: string },
    requestId?: string,
  ): Promise<AccessSessionEvictResponse["payload"]> {
    return this.access(
      "access.session.evict",
      "sessionId" in target ? { sessionId: target.sessionId } : { accountId: target.accountId },
      requestId,
    );
  }

  createAccessInvitation(
    input: AccessInvitationRequest,
    requestId?: string,
  ): Promise<AccessInvitationCreateResponse["payload"]> {
    return this.access(
      "access.invitation.create",
      {
        targetKind: input.targetKind,
        ...(input.targetAccountId !== undefined ? { targetAccountId: input.targetAccountId } : {}),
        ...(input.targetLabel !== undefined ? { targetLabel: input.targetLabel } : {}),
        ...(input.targetPermissions !== undefined
          ? { targetPermissions: input.targetPermissions }
          : {}),
        ...(input.expiresInMs !== undefined ? { expiresInMs: input.expiresInMs } : {}),
      },
      requestId,
    );
  }

  listAccessInvitations(requestId?: string): Promise<AccessInvitationListResponse["payload"]> {
    return this.access("access.invitation.list", {}, requestId);
  }

  revokeAccessInvitation(
    invitationId: string,
    requestId?: string,
  ): Promise<AccessInvitationRevokeResponse["payload"]> {
    return this.access("access.invitation.revoke", { invitationId }, requestId);
  }

  upsertExternalAccessAccount(
    input: AccessAccountUpsertExternalInput,
    requestId?: string,
  ): Promise<AccessAccountUpsertExternalResponse["payload"]> {
    return this.access(
      "access.account.upsert_external",
      { ...input, permissions: [...input.permissions] },
      requestId,
    );
  }

  // ---------------------------------------------------------------- provider installation

  private tracksProviderUpdates(provider: AgentProvider): boolean {
    return (
      (provider === "codex" || provider === "claude") &&
      this.hostInfo?.capabilities.includes("provider_update_tracking") === true
    );
  }

  async inspectProviderInstallation(
    provider: AgentProvider,
    options?: { refresh?: boolean; requestId?: string },
  ): Promise<ProviderInstallationInspectResponseMessage["payload"]> {
    const requestId = this.requestId(options?.requestId);
    try {
      const { inspection, verified, can_update } = await this.call<
        Methods["provider.installation.inspect.request"]["result"]
      >("provider.installation.inspect.request", {
        provider,
        ...(options?.refresh ? { refresh: true } : {}),
      });
      const tracked = this.tracksProviderUpdates(provider);
      const docs =
        provider === "codex"
          ? {
              installUrl: "https://developers.openai.com/codex/cli",
              updateUrl: "https://developers.openai.com/codex/cli",
            }
          : {
              installUrl: "https://code.claude.com/docs/en/setup#install-claude-code",
              updateUrl: "https://code.claude.com/docs/en/setup#update-claude-code",
            };
      const installation = inspection
        ? {
            inspection,
            ...(verified ? { verified } : {}),
            ...(tracked ? docs : {}),
            ...(tracked && can_update ? { canUpdate: true } : {}),
          }
        : null;
      return { provider, installation, error: null, requestId };
    } catch (error) {
      return { provider, installation: null, error: errorMessage(error), requestId };
    }
  }

  async checkProviderUpdates(
    provider: AgentProvider,
    options?: { refresh?: boolean; requestId?: string },
  ): Promise<ProviderInstallationCheckUpdatesResponseMessage["payload"]> {
    const requestId = this.requestId(options?.requestId);
    try {
      const updateCheck = this.tracksProviderUpdates(provider)
        ? await this.call<Methods["provider.installation.check_updates.request"]["result"]>(
            "provider.installation.check_updates.request",
            { provider, ...(options?.refresh ? { refresh: true } : {}) },
            60_000,
          )
        : null;
      return { provider, updateCheck, error: null, requestId };
    } catch (error) {
      return { provider, updateCheck: null, error: errorMessage(error), requestId };
    }
  }

  async updateProvider(
    provider: AgentProvider,
    options?: { requestId?: string },
  ): Promise<ProviderUpdatesSnapshot> {
    const requestId = this.requestId(options?.requestId);
    if (!this.tracksProviderUpdates(provider)) throw this.unsupported("Tracking provider updates");
    try {
      const update = await this.call<CliUpdate>("provider.installation.update.start", { provider });
      return { provider, update: toInstallationUpdate(update), error: null, requestId };
    } catch (error) {
      return { provider, update: null, error: errorMessage(error), requestId };
    }
  }

  observeProviderUpdates(
    provider: AgentProvider,
    options?: { signal?: AbortSignal },
  ): OwnedSubscription<ProviderUpdatesSnapshot> {
    let handle: { close(): void } | undefined;
    const ctl = this.own<ProviderUpdatesSnapshot>(() => handle?.close(), options?.signal);
    const requestId = this.requestId();
    // Each watch delivery includes the full retained output, including after reconnect.
    const replace = (value: unknown) => {
      const { update } = value as Topics["provider.installation.update"]["snapshot"];
      ctl.snapshot({
        provider,
        update: update && toInstallationUpdate(update),
        error: null,
        requestId,
      });
    };
    if (!this.tracksProviderUpdates(provider)) replace({ update: null });
    else if (!ctl.released)
      handle = this.conn.subscribe(
        "provider.installation.update",
        { provider },
        { snapshot: replace, delta: replace, closed: (error) => ctl.fail(error) },
        { host: this.host, resume: false },
      );
    return ctl.subscription;
  }

  /** Each observed agent is subscribed directly to its `agent.tasks` topic. */
  observeAgentBackgroundWork(options?: {
    signal?: AbortSignal;
    agentId?: string;
  }): OwnedSubscription<{ requestId: string }> {
    const ctl = this.own<{ requestId: string }>(() => {
      this.workFeeds.delete(ctl as OwnedController<unknown>);
      for (const [subscribedAgent, sub] of this.workSubscriptions) {
        const stillObserved = [...this.workFeeds.values()].some(
          (id) => id === undefined || id === subscribedAgent,
        );
        if (!stillObserved) {
          sub.close();
          this.workSubscriptions.delete(subscribedAgent);
        }
      }
    }, options?.signal);
    this.workFeeds.set(ctl as OwnedController<unknown>, options?.agentId);
    if (options?.agentId) this.watchBackgroundWork(options.agentId);
    ctl.snapshot({ requestId: this.requestId() });
    return ctl.subscription;
  }

  private watchBackgroundWork(agentId: string): void {
    if (
      ![...this.workFeeds.values()].some((id) => id === undefined || id === agentId) ||
      this.workSubscriptions.has(agentId)
    )
      return;
    const handle = this.conn.subscribe(
      "agent.tasks",
      { id: agentId },
      {
        snapshot: (value) => this.publishBackgroundWork(agentId, value),
        delta: (value) => this.publishBackgroundWork(agentId, value),
        closed: (error) => {
          this.workSubscriptions.delete(agentId);
          if (isCode(error, "not_found")) this.publishBackgroundWork(agentId, []);
          else {
            for (const [feed, target] of this.workFeeds) {
              if (target === undefined || target === agentId) feed.fail(error);
            }
          }
        },
      },
    );
    this.workSubscriptions.set(agentId, handle);
  }

  private publishBackgroundWork(agentId: string, value: unknown): void {
    if (!Array.isArray(value)) return;
    const items = value.map((task) => this.toBackgroundWorkItem(task as BackgroundTask));
    const message = { type: "agent.background_work.update", payload: { agentId, items } };
    for (const [feed, target] of this.workFeeds) {
      if (target === undefined || target === agentId) feed.update(message);
    }
  }

  // ---------------------------------------------------------------- workspaces

  /** `project.open` registers the folder (and its Main workspace, which arrives on `workspaces`). */
  async addProject(cwd: string, requestId?: string) {
    const rid = this.requestId(requestId);
    try {
      const opened = await this.call<{ project: Project; workspace?: Workspace }>("project.open", {
        path: cwd,
      });
      return {
        requestId: rid,
        project: toProjectDescriptor(opened.project),
        workspaceId: opened.workspace?.id ?? null,
        error: null,
      };
    } catch (error) {
      if (!(error instanceof DaemonRpcError)) throw error;
      throw new ProjectAddError({
        reason: error.message,
        errorCode: error.code === "not_found" ? "directory_not_found" : null,
      });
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

  private async readProjectIcon(target: { projectId: string } | { cwd: string }) {
    if (!this.hostInfo?.capabilities.includes("project_icon")) return null;
    const id =
      "projectId" in target
        ? target.projectId
        : (await this.workspaceForCwd(target.cwd))?.project_id;
    if (!id) return null;
    const { icon } = await this.call<Methods["project.icon"]["result"]>("project.icon", {
      id,
    } satisfies Methods["project.icon"]["params"]);
    return icon ? { data: icon.data, mimeType: icon.mime_type } : null;
  }

  async getProjectIcon(
    projectId: string,
    requestId?: string,
  ): Promise<Outbound<"project.icon.get.response">["payload"]> {
    return {
      projectId,
      requestId: this.requestId(requestId),
      icon: await this.readProjectIcon({ projectId }),
      error: null,
    };
  }

  async requestProjectIcon(
    cwd: string,
    requestId?: string,
  ): Promise<Outbound<"project_icon_response">["payload"]> {
    return {
      cwd,
      requestId: this.requestId(requestId),
      icon: await this.readProjectIcon({ cwd }),
      error: null,
    };
  }

  /** `project.remove`; the files stay. The removed workspaces are the project's, listed first. */
  private archiveParams(id: string, force?: boolean) {
    return this.getLastServerInfoMessage()?.features?.workspaceArchiveWarnings
      ? { id, force: force === true }
      : { id };
  }

  async removeProject(
    projectId: string,
    options?: string | { requestId?: string; force?: boolean },
  ) {
    const listed = await this.call<Workspace[]>("workspace.list", {});
    const removedWorkspaceIds = listed
      .filter((ws) => ws.project_id === projectId)
      .map((ws) => ws.id);
    try {
      await this.call(
        "project.remove",
        this.archiveParams(projectId, typeof options === "object" && options.force),
      );
    } catch (error) {
      if (!(error instanceof DaemonRpcError)) throw error;
      const blocked = (error.data as { blocked?: ArchiveRow[] } | undefined)?.blocked;
      if (!blocked?.length) throw error;
      throw new ProjectRemoveBlockedError(error.message, {
        projectId,
        removedWorkspaceIds: [],
        blocked: blocked.map(({ workspace_id, warnings }) => ({
          workspaceId: workspace_id,
          warnings,
        })),
      });
    }
    return { removedWorkspaceIds };
  }

  async listCheckoutWorktrees(cwd: string) {
    if (!this.getLastServerInfoMessage()?.features?.checkoutWorktreeList) return [];
    const entries = await this.call<{ path: string; created_at: number | null }[]>(
      "project.checkouts",
      { path: cwd },
    );
    return entries.map(({ path, created_at }) => ({
      path,
      branchName: null,
      head: null,
      createdAt: created_at === null ? "" : new Date(created_at).toISOString(),
      containsCwd: normalizePath(path) === normalizePath(cwd),
    }));
  }

  private async openWorkspaceSource(input: CreateWorkspaceRequestOptions) {
    let workspace: Workspace;
    let project: Project | undefined;
    if (input.source.kind === "managed_directory") {
      if (!this.getLastServerInfoMessage()?.features?.projectlessWorkspaces) {
        throw new DaemonRpcError(
          "unsupported",
          "Managed directories are not supported by this host",
        );
      }
      workspace = await this.createWorkspaceRequest({
        isolation: "managed",
        title: input.title,
        op: input.idempotencyKey,
      });
    } else if (
      input.source.kind === "directory" &&
      this.getLastServerInfoMessage()?.features?.workspaceMultiplicity
    ) {
      workspace = await this.createWorkspaceRequest(
        {
          project_id: input.source.projectId,
          path: input.source.path,
          title: input.title,
          op: input.idempotencyKey,
        },
        "workspace.create_local",
      );
      if (workspace.project_id) project = await this.projectById(workspace.project_id);
    } else if (input.source.kind === "directory") {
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
        if (!source.cwd) throw new DaemonRpcError("bad_request", "A jj workspace needs a project");
        const opened = await this.call<{ project: Project }>("project.open", { path: source.cwd });
        projectId = opened.project.id;
        project = opened.project;
      }
      const isLocal = await this.isLocalBookmark(source.refName, source.cwd);
      const params: Record<string, unknown> = {
        project_id: projectId,
        ...createRefs(source, isLocal),
      };
      if (input.title) params.title = input.title;
      // The daemon reads the idempotency key from the params, not the envelope.
      if (input.idempotencyKey) params.op = input.idempotencyKey;
      workspace = await this.createWorkspaceRequest(params);
      project ??= await this.projectById(projectId);
    }
    return { workspace, project };
  }

  async createWorkspace(
    input: CreateWorkspaceRequestOptions,
    requestId?: string,
  ): Promise<WorkspaceCreatePayload> {
    if (input.agent) this.requireToolPolicyEvaluation(input.agent);
    const rid = this.requestId(requestId ?? input.requestId);
    const { workspace, project } = await this.openWorkspaceSource(input);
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

  private async createWorkspaceRequest(
    params: Record<string, unknown>,
    method = "workspace.create",
  ): Promise<Workspace> {
    // The daemon keeps a create running after a caller timeout. Replaying the same `op` waits for
    // that create's naming lock and returns its stored workspace instead of creating a duplicate.
    const hasStableOp = typeof params.op === "string" && params.op.trim().length > 0;
    for (let attempt = 0; ; attempt += 1) {
      try {
        return await this.call<Workspace>(method, params, this.workspaceCreateTimeoutMs);
      } catch (error) {
        if (
          !hasStableOp ||
          attempt >= 2 ||
          !(error instanceof DaemonConnectionError) ||
          error.code !== "DAEMON_REQUEST_TIMEOUT"
        ) {
          throw error;
        }
      }
    }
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

  async inspectWorkspaceArchive(
    workspaceIds: readonly string[],
    requestId?: string,
  ): Promise<Outbound<"workspace.archive.inspect.response">["payload"]> {
    if (!this.getLastServerInfoMessage()?.features?.workspaceArchiveWarnings)
      throw new Error("Update the host to inspect workspace archive warnings");
    const { results } = await this.call<{ results: (ArchiveRow & { error: string | null })[] }>(
      "workspace.archive.inspect",
      { workspace_ids: workspaceIds },
    );
    return {
      requestId: this.requestId(requestId),
      results: results.map(({ workspace_id, warnings, error }) => ({
        workspaceId: workspace_id,
        warnings,
        error,
      })),
      error: null,
    };
  }

  async archiveWorkspace(
    workspaceId: string,
    requestId?: string,
    options?: { force?: boolean },
  ): Promise<Outbound<"archive_workspace_response">["payload"]> {
    const base = { requestId: this.requestId(requestId), workspaceId };
    try {
      const archived = await this.call<Workspace>(
        "workspace.archive",
        this.archiveParams(workspaceId, options?.force),
      );
      return { ...base, archivedAt: iso(archived.archived_at ?? Date.now()), error: null };
    } catch (error) {
      if (!(error instanceof DaemonRpcError)) throw error;
      const warnings = (error.data as { warnings?: WorkspaceArchiveWarning[] } | undefined)
        ?.warnings;
      if (!warnings?.length) throw error;
      return { ...base, archivedAt: null, error: error.message, warnings };
    }
  }

  /** The Archived dock; latest archive first. Gated on `features.workspaceArchiveList`. */
  async listArchivedWorkspaces(
    options: Parameters<OldDaemonClient["listArchivedWorkspaces"]>[0],
    _requestId?: string,
  ): Promise<{ workspaces: ArchivedWorkspacePayload[]; hasMore: boolean }> {
    // The app requests older pages only for archiveHeads hosts. Replaying
    // page one for a cursor would loop while has_more stays true.
    if (options.before && !this.serverInfo?.features?.archiveHeads)
      throw notSupported("Archive paging");
    const params: Methods["workspace.archive.list"]["params"] = {
      ...(options.before
        ? {
            before: {
              archived_at: Date.parse(options.before.archivedAt),
              workspace_id: options.before.workspaceId,
            },
          }
        : {}),
      limit: options.limit,
      ...(options.query !== undefined ? { query: options.query } : {}),
      ...(options.workspaceId !== undefined ? { workspace_id: options.workspaceId } : {}),
      ...(options.includeBackground !== undefined
        ? { include_background: options.includeBackground }
        : {}),
    };
    const result = await this.call<Methods["workspace.archive.list"]["result"]>(
      "workspace.archive.list",
      params,
      undefined,
      options.signal,
    );
    return {
      workspaces: result.workspaces.map((row) => ({
        workspaceId: row.workspace_id,
        projectId: row.project_id || null,
        projectName: row.project_id ? row.project_name : null,
        name: row.name,
        branch: row.bookmark,
        archivedAt: new Date(row.archived_at).toISOString(),
        agents: row.agents.map((agent) => ({
          id: agent.id,
          title: agent.title,
          provider: agent.provider,
        })),
      })),
      hasMore: result.has_more,
    };
  }

  async inspectWorkspaceRecovery(
    workspaceId: string,
    _requestId?: string,
  ): Promise<WorkspaceRecoveryState> {
    const inspection = await this.call<WorkspaceRecoveryInspection>("workspace.recovery.inspect", {
      id: workspaceId,
    });
    if (inspection.kind === "unavailable") {
      return { ...inspection, workspaceId };
    }
    return {
      kind: "recoverable",
      workspaceId,
      workspaceName: inspection.workspace_name,
      action: "unarchive",
      branch: null,
    };
  }

  async restoreWorkspace(workspaceId: string, _requestId?: string): Promise<void> {
    await this.call("workspace.unarchive", { id: workspaceId });
  }

  /**
   * The archive toast's Undo. `workspace.unarchive` recreates a daemon-made jj workspace whose
   * folder was removed and brings back the agents the archive took down.
   */
  async undoWorkspaceArchive(workspaceId: string, _requestId?: string): Promise<void> {
    await this.call("workspace.unarchive", { id: workspaceId });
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

  async renameProject(projectId: string, customName: string | null, _requestId?: string) {
    this.requireCapability("project_rename");
    const project = await this.call<Project>("project.rename", {
      id: projectId,
      custom_name: customName,
    } satisfies Methods["project.rename"]["params"]);
    return { customName: project.custom_name ?? null };
  }

  async markWorkspaceUnread(workspaceId: string, _requestId?: string): Promise<void> {
    this.requireCapability("workspace_mark_unread");
    await this.call("workspace.mark_unread", {
      workspace_id: workspaceId,
    } satisfies Methods["workspace.mark_unread"]["params"]);
  }

  async listProjectSuggestions(options?: {
    providers?: string[];
    since?: string;
    limit?: number;
    requestId?: string;
  }): Promise<Outbound<"project.suggestions.response">["payload"]> {
    this.requireCapability("project_suggestions");
    const since = options?.since ? Date.parse(options.since) : undefined;
    if (since !== undefined && !Number.isFinite(since)) throw new Error("Invalid since timestamp");
    const result = await this.call<Methods["project.suggestions"]["result"]>(
      "project.suggestions",
      {
        providers: options?.providers,
        since,
        limit: options?.limit,
      } satisfies Methods["project.suggestions"]["params"],
      120_000,
    );
    return {
      requestId: this.requestId(options?.requestId),
      providerErrors: result.provider_errors,
      suggestions: result.suggestions.map((row) => ({
        rootPath: row.root_path,
        displayName: row.display_name,
        sessionCount: row.session_count,
        providerIds: row.provider_ids,
        lastActivityAt: new Date(row.last_activity_at).toISOString(),
      })),
    };
  }

  private requireCapability(
    capability:
      | "attention_mark_read"
      | "project_config_edit"
      | "project_rename"
      | "workspace_mark_unread"
      | "project_suggestions",
  ) {
    if (!this.hostInfo?.capabilities.includes(capability)) {
      throw new Error(
        {
          attention_mark_read: "Update the host to mark items as read.",
          project_config_edit: "Update the host to edit project settings.",
          project_rename: "Update the host to rename projects.",
          workspace_mark_unread: "Update the host to mark workspaces unread.",
          project_suggestions: "Update the host to suggest projects.",
        }[capability],
      );
    }
  }

  async clearAgentAttention(agentId: string | string[]): Promise<void> {
    this.requireCapability("attention_mark_read");
    await this.call("attention.mark_read", {
      agent_ids: Array.isArray(agentId) ? agentId : [agentId],
    } satisfies Methods["attention.mark_read"]["params"]);
  }

  async clearWorkspaceAttention(workspaceId: string | string[]): Promise<void> {
    this.requireCapability("attention_mark_read");
    await this.call("attention.mark_read", {
      workspace_ids: Array.isArray(workspaceId) ? workspaceId : [workspaceId],
    } satisfies Methods["attention.mark_read"]["params"]);
  }

  // ---------------------------------------------------------------- hosts

  private selfIdentity(): { id: string; name: string } {
    return {
      id: this.hostInfo?.id ?? this.conn.welcome?.host ?? "self",
      name: this.hostInfo?.name ?? this.conn.welcome?.host ?? "self",
    };
  }

  async getClusterIdentity(): Promise<{ id: string; name: string }> {
    const { id, name } = await this.call<Methods["cluster.get"]["result"]>("cluster.get", {});
    return { id, name };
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

  // ---------------------------------------------------------------- jj

  /**
   * The new-workspace ref picker: the repo's bookmarks from `jj.bookmarks`, local ones by name
   * and remote ones as `name@remote`, which is how `workspace.create {on}` takes them. The
   * workspace views read `jj.*` themselves (packages/app/src/rust-v2); the old checkout calls
   * (commit, push, pull, merge, stash, branch switch, base branch, commits list) are not mapped.
   */
  async getBranchSuggestions(
    options: Parameters<OldDaemonClient["getBranchSuggestions"]>[0],
    requestId?: string,
  ) {
    const rid = this.requestId(requestId);
    try {
      // The base-branch picker needs full Git refs. A jj bookmark may
      // exist without a corresponding refs/heads or refs/remotes entry.
      if (options.refMode === "exact") throw notSupported("Exact Git refs");
      const workspaceId = await this.workspaceIdFor(options.cwd);
      const bookmarks = await this.call<JjBookmark[]>("jj.bookmarks", {
        workspace_id: workspaceId,
      });
      const query = options.query?.toLowerCase() ?? "";
      const refs = bookmarkRefs(bookmarks)
        .filter((ref) => ref.name.toLowerCase().includes(query))
        .slice(0, options.limit ?? 50);
      return {
        branches: refs.map((ref) => ref.name),
        // jj reports no dates for bookmarks; the app keeps the daemon's order.
        branchDetails: refs.map((ref) => Object.assign(ref, { committerDate: 0 })),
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
    const installed = list.skills.filter((s) => s.state === "installed" || s.state === "outdated");
    // Retired copies stay in `ops` for removal but never count as an installation (TS #12475).
    const current = installed.some((s) => !s.retired);
    // A `conflict` skill is a same-named folder the daemon leaves alone; agents still have that
    // skill, and there is nothing to install. Counting it as absent made onboarding's Continue,
    // which waits for reconcile to read as installed, do nothing on hosts with such folders.
    const heldBack = list.skills.some((s) => s.selected && s.state === "conflict");
    return {
      state: skillsState(list.selection === null || (!current && !heldBack), ops.length),
      ops,
      available: list.skills.filter((s) => !s.retired).map((s) => s.name),
      installed: installed.map((s) => s.name),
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
    const [providers, accounts, profiles, speech, idleCleanup, injection] = await Promise.all([
      this.loadProviders(),
      this.loadProviderAccounts(),
      supportsProfiles
        ? this.call<ProviderProfile[]>("provider.profiles.list", {})
        : Promise.resolve(undefined),
      this.hostHasSpeech()
        ? this.call<Pick<MutableDaemonConfig, "features" | "envOverrides">>(
            "speech.settings.get",
            {},
          )
        : Promise.resolve(undefined),
      this.hostHasIdleCleanup()
        ? this.call<Methods["agent.idle_cleanup.get"]["result"]>("agent.idle_cleanup.get", {})
        : Promise.resolve(undefined),
      this.hostInfo?.capabilities.includes("mcp_injection_preference")
        ? this.call<Methods["daemon.mcp_injection.get"]["result"]>("daemon.mcp_injection.get", {})
        : Promise.resolve(undefined),
    ]);
    return {
      requestId: this.requestId(requestId),
      config: {
        ...toDaemonConfig(
          providers,
          {
            usage: this.hostHasUsage(),
            terminalAgentHooks:
              this.hostInfo?.capabilities.includes("terminal_agent_hooks") === true,
          },
          accounts,
        ),
        ...(injection ? { mcp: { injectIntoAgents: injection.enabled } } : {}),
        ...(idleCleanup
          ? {
              idleRuntimeCleanup: idleCleanup.enabled,
              forceIdleRuntimeCleanup: idleCleanup.force,
              idleRuntimeCleanupHook: idleCleanup.hook,
            }
          : {}),
        ...(profiles ? { agentProfiles: profiles.map(toAgentProfile) } : {}),
        ...(speech ? { features: speech.features, envOverrides: speech.envOverrides } : {}),
      },
    };
  }

  async patchDaemonConfig(
    patch: MutableDaemonConfigPatch,
    requestId?: string,
  ): Promise<{ requestId: string; config: MutableDaemonConfig }> {
    this.validateDaemonConfigPatch(patch);
    const profiles = patch.agentProfiles?.map(toProviderProfile);
    await this.patchProviders(patch);
    if (patch.features) {
      await this.call("speech.settings.patch", { patch: patch.features });
      // Voice readiness follows the settings; the app reads it from server_info.
      const welcome = this.conn.welcome;
      if (welcome) await this.refreshServerInfo(welcome);
    }
    if (
      patch.idleRuntimeCleanup !== undefined ||
      patch.forceIdleRuntimeCleanup !== undefined ||
      patch.idleRuntimeCleanupHook !== undefined
    ) {
      await this.call("agent.idle_cleanup.patch", {
        enabled: patch.idleRuntimeCleanup,
        force: patch.forceIdleRuntimeCleanup,
        hook: patch.idleRuntimeCleanupHook,
      } satisfies Methods["agent.idle_cleanup.patch"]["params"]);
    }
    if (patch.mcp?.injectIntoAgents !== undefined) {
      await this.call("daemon.mcp_injection.set", {
        enabled: patch.mcp.injectIntoAgents,
      } satisfies Methods["daemon.mcp_injection.set"]["params"]);
    }
    if (patch.relay?.enabled !== undefined) await this.setRelayEnabled(patch.relay.enabled);
    if (profiles) await this.call("provider.profiles.replace", { profiles });
    return this.getDaemonConfig(requestId);
  }

  private async patchProviders(patch: MutableDaemonConfigPatch): Promise<void> {
    const enabled: Record<string, boolean> = {};
    const edits: Record<string, ProviderAccountEdit> = {};
    for (const [id, config] of Object.entries(patch.providers ?? {})) {
      const { enabled: on, extends: base, label, description, instanceSettings, ...rest } = config;
      const edit: ProviderAccountEdit = {
        ...(base === undefined ? {} : { extends: base }),
        ...(label === undefined ? {} : { name: label }),
        ...(description === undefined ? {} : { description }),
        ...(instanceSettings === undefined ? {} : { instance_settings: instanceSettings }),
      };
      const edited = Object.keys(edit).length > 0;
      const other = Object.values(rest).some((value) => value !== undefined);
      if (other || (edited ? !this.hostHasProviderAccounts() : typeof on !== "boolean")) {
        throw this.unsupported("Changing these provider settings");
      }
      if (typeof on === "boolean") enabled[id] = on;
      if (edited) edits[id] = edit;
    }
    const remove = patch.removeProviders ?? [];
    if (Object.keys(edits).length > 0 || remove.length > 0) {
      for (const id of remove) this.probeErrors.delete(id);
      await this.call("provider.instances.patch", {
        providers: edits,
        remove,
      } satisfies Methods["provider.instances.patch"]["params"]);
      await this.reloadProviders();
    }
    if (Object.keys(enabled).length > 0) {
      await this.trackProviderLoad(
        this.call<ProviderInfo[]>("provider.settings.set_enabled", { providers: enabled }),
      );
    }
  }

  /** `provider.instances.secrets.set`. The host never sends a secret back. */
  async setProviderInstanceSecrets(
    provider: AgentProvider,
    secrets: Record<string, string | null>,
    options?: { requestId?: string },
  ): ReturnType<OldDaemonClient["setProviderInstanceSecrets"]> {
    const result = { provider, requestId: this.requestId(options?.requestId) };
    if (!this.hostHasProviderAccounts()) throw this.unsupported("Provider account secrets");
    try {
      const { secret_status } = await this.call<
        Methods["provider.instances.secrets.set"]["result"]
      >("provider.instances.secrets.set", { provider, secrets });
      this.probeErrors.delete(provider);
      await this.reloadProviders();
      return { ...result, secretStatus: secret_status, error: null };
    } catch (error) {
      return { ...result, secretStatus: null, error: errorMessage(error) };
    }
  }

  private validateDaemonConfigPatch(patch: MutableDaemonConfigPatch): void {
    const keys = Object.keys(patch);
    // MCP injection is editable only when the host advertises its persisted
    // preference; older hosts retain the enabled default.
    const canSetInjection =
      this.hostInfo?.capabilities.includes("mcp_injection_preference") === true;
    const editable = new Set([
      ...(canSetInjection ? ["mcp"] : []),
      ...(this.hostInfo?.capabilities.includes("agent_profiles") ? ["agentProfiles"] : []),
      ...(this.hostHasProviderSettings() ? ["providers"] : []),
      ...(this.hostHasProviderAccounts() ? ["removeProviders"] : []),
      ...(this.hostHasSpeech() ? ["features"] : []),
      ...(this.hostHasRelay() ? ["relay"] : []),
      ...(this.hostHasIdleCleanup()
        ? ["idleRuntimeCleanup", "forceIdleRuntimeCleanup", "idleRuntimeCleanupHook"]
        : []),
    ]);
    if (keys.some((key) => !editable.has(key))) {
      throw notSupported("Changing these host settings");
    }
    if (patch.mcp && Object.keys(patch.mcp).some((key) => key !== "injectIntoAgents")) {
      throw notSupported("Changing these MCP settings");
    }
    if (patch.relay && Object.keys(patch.relay).some((key) => key !== "enabled")) {
      throw notSupported("Changing these relay settings");
    }
  }

  /**
   * `usage.features.record`: UI feature counts from the app (docs/feature-usage.md). The first
   * call of a connection carries the app registry, so the host can report ids with no uses.
   */
  async recordUsageFeatures(payload: {
    counts: { id: string; n: number }[];
    registry?: readonly string[];
  }): Promise<void> {
    await this.conn.call("usage.features.record", payload, { host: this.host });
  }

  /** The refusal of a capability gate; see `hostFeatures`. */
  private unsupported(what: string): Error {
    return this.getConnectionState().status === "connected" ? notSupported(what) : offline();
  }

  private hostHasIdleCleanup(): boolean {
    return this.hostInfo?.capabilities.includes("idle_runtime_cleanup") === true;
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

  /** Native RS plugin lifecycle controls. The daemon remains the source of plugin state. */
  async enablePlugin(pluginId: string): Promise<PluginListItem> {
    await this.call("plugin.enable", { id: pluginId });
    return this.getPluginAfterManagement(pluginId);
  }

  async disablePlugin(pluginId: string): Promise<PluginListItem> {
    await this.call("plugin.disable", { id: pluginId });
    return this.getPluginAfterManagement(pluginId);
  }

  async reloadPlugin(pluginId: string): Promise<PluginListItem> {
    // A reload queues behind other plugin work and has no deadline, as in TS. A call timeout of 0
    // would end it after 1 ms.
    await this.call("plugin.reload", { id: pluginId }, 24 * 3600_000);
    return this.getPluginAfterManagement(pluginId);
  }

  async getPluginLogs(pluginId: string): Promise<PluginLogEntry[]> {
    const { lines } = await this.call<{ lines: string[] }>("plugin.logs", { id: pluginId });
    const timestamp = new Date().toISOString();
    return lines.map((message, sequence) => ({ sequence, timestamp, stream: "stderr", message }));
  }

  private async getPluginAfterManagement(pluginId: string): Promise<PluginListItem> {
    const plugin = (await this.listPlugins()).find((candidate) => candidate.id === pluginId);
    if (!plugin) throw new Error(`Plugin ${pluginId} was not found after management`);
    return plugin;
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

  // Permission grants (`permission.grant.*`). A grant lives on the granted agent's host, so call
  // these on the client for that host. Agent ids are bare ids on this host or `<host>/<agent id>`
  // refs; grants name agents by ref.

  /** Let `agentId` answer permission requests for `targets` until it is archived. */
  async createPermissionGrant(agentId: string, targets: string[]): Promise<PermissionGrant> {
    return this.call<PermissionGrant>("permission.grant.create", {
      agent: agentId,
      targets,
    } satisfies Methods["permission.grant.create"]["params"]);
  }

  /** This host's live grants, or only `agentId`'s. */
  async listPermissionGrants(agentId?: string): Promise<PermissionGrant[]> {
    const params: Methods["permission.grant.list"]["params"] = agentId ? { agent: agentId } : {};
    return this.call<PermissionGrant[]>("permission.grant.list", params);
  }

  async revokePermissionGrant(id: string): Promise<PermissionGrant> {
    return this.call<PermissionGrant>("permission.grant.revoke", {
      id,
    } satisfies Methods["permission.grant.revoke"]["params"]);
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
      ["Version", st.version_label || buildVersionLabel(st.version, st.revision)],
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

  private hostHasRelay(): boolean {
    return this.hostInfo?.capabilities.includes("relay") === true;
  }

  /** Whether this host is reachable through a relay, and how that is going (`relay.status.get`). */
  getRelayStatus(): Promise<RelayStatus> {
    return this.call<RelayStatus>("relay.status.get", {});
  }

  /** Turns the relay on or off, live (`relay.enabled.set`). */
  setRelayEnabled(enabled: boolean): Promise<RelayStatus> {
    return this.call<RelayStatus>("relay.enabled.set", { enabled });
  }

  /** A pairing link with a single-use invitation for this account (`relay.offer.create`). */
  createRelayOffer(options: { expiresInMs?: number } = {}): Promise<RelayOffer> {
    return this.call<RelayOffer>("relay.offer.create", options);
  }

  /**
   * TS's relay pairing link: where the host is, without a login. The app's invite form puts the
   * invitation it created in it. RS offers always carry one, so it is dropped here and lapses.
   */
  async getDaemonPairingOffer(options?: {
    requestId?: string;
  }): Promise<{ requestId: string; relayEnabled: boolean; url: string }> {
    const requestId = this.requestId(options?.requestId);
    if (!this.hostHasRelay()) throw this.unsupported("Relay pairing");
    if (!(await this.getRelayStatus()).enabled) return { requestId, relayEnabled: false, url: "" };
    const { url } = await this.createRelayOffer({ expiresInMs: UNUSED_OFFER_TTL_MS });
    const offer = parseConnectionOfferFromUrl(url);
    if (!offer) throw new Error("The host sent an unreadable relay offer");
    const { invite: _unused, ...route } = offer;
    const base = url.slice(0, url.indexOf("#"));
    return { requestId, relayEnabled: true, url: `${base}#offer=${encodeConnectionOffer(route)}` };
  }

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
      .filter(
        (s) => (s.state === "installed" || s.state === "outdated") && (s.retired || !keep(s.name)),
      )
      .map((s) => s.name);
    const confirmed = new Set(confirmedRemovals ?? []);
    if (removals.some((name) => !confirmed.has(name))) {
      return { ...AdapterDaemonClient.skillsStatus(list), confirmationRequired: { removals } };
    }
    const retired = list.skills
      .filter((s) => s.retired && confirmed.has(s.name))
      .map((s) => s.name);
    const saved = await this.call<SkillList>(
      "skill.select",
      retired.length ? { ...selection, confirmed_removals: retired } : selection,
    );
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

  private hostHasProviderSettings(): boolean {
    return this.hostInfo?.capabilities.includes("provider_settings") === true;
  }

  /** Several accounts of one provider: `provider.instances.*`. */
  private hostHasProviderAccounts(): boolean {
    return this.hostInfo?.capabilities.includes("provider_instances") === true;
  }

  /** Every provider's account settings, read again whenever the provider list is. */
  private loadProviderAccounts(): Promise<ProviderAccount[]> {
    if (!this.hostHasProviderAccounts()) return Promise.resolve([]);
    if (!this.accountLoad) {
      const load = this.call<Methods["provider.instances.list"]["result"]>(
        "provider.instances.list",
        {},
      ).then((result) => result.providers);
      load.catch(() => {
        if (this.accountLoad === load) this.accountLoad = null;
      });
      this.accountLoad = load;
    }
    return this.accountLoad;
  }

  private reloadProviders(): Promise<ProviderInfo[]> {
    return this.trackProviderLoad(this.call<ProviderInfo[]>("provider.list", { probe: false }));
  }

  private loadProviders(): Promise<ProviderInfo[]> {
    return (
      this.providerLoad ?? this.trackProviderLoad(this.call<ProviderInfo[]>("provider.list", {}))
    );
  }

  private trackProviderLoad(request: Promise<ProviderInfo[]>): Promise<ProviderInfo[]> {
    this.draftProbe = null;
    this.accountLoad = null;
    const previous = this.providerList;
    const load = request.then((list) => {
      if (this.providerLoad === load) {
        this.providerList = list;
        this.providersFetchedAt = new Date().toISOString();
      }
      return list;
    });
    load.catch(() => {
      if (this.providerLoad === load) {
        this.providerLoad = previous ? Promise.resolve(previous) : null;
      }
    });
    this.providerLoad = load;
    return load;
  }

  private snapshotEntry(p: ProviderInfo, account?: ProviderAccount) {
    const error = p.config_error ?? this.probeErrors.get(p.id);
    const status = p.available ? ("ready" as const) : ("unavailable" as const);
    return {
      provider: p.id,
      label: p.name,
      ...(error ? { status: "error" as const, error } : { status }),
      ...(account ? toAccountEntry(account) : {}),
      enabled: p.enabled ?? true,
      models: toModelDefinitions(p.id, p.models),
      modes: toModes(p.modes),
      ...(p.default_mode ? { defaultModeId: p.default_mode } : {}),
      fetchedAt: this.providersFetchedAt ?? undefined,
    };
  }

  /** Always the expanded form: no `snapshotHash`/`compactSnapshot`, so the app keeps no body cache. */
  async getProvidersSnapshot(
    options: { cwd?: string; ifNoneMatch?: string; requestId?: string } = {},
  ): Promise<Awaited<ReturnType<OldDaemonClient["getProvidersSnapshot"]>>> {
    const list = await this.loadProviders();
    const accounts = new Map((await this.loadProviderAccounts()).map((a) => [a.id, a]));
    return {
      ...(options.cwd ? { cwd: options.cwd } : {}),
      entries: list.map((p) => this.snapshotEntry(p, accounts.get(p.id))),
      generatedAt: this.providersFetchedAt ?? new Date().toISOString(),
      requestId: this.requestId(options.requestId),
    };
  }

  async refreshProvidersSnapshot(
    options: { cwd?: string; providers?: string[]; requestId?: string } = {},
  ) {
    if (!this.hostHasProviderSettings()) throw this.unsupported("Refreshing provider models");
    for (const id of options.providers ?? [...this.probeErrors.keys()]) this.probeErrors.delete(id);
    const [only, ...others] = options.providers ?? [];
    const account =
      only !== undefined && others.length === 0 && (await this.isProviderAccount(only));
    const refreshed = this.call<ProviderInfo[]>(
      "provider.catalog.refresh",
      { providers: options.providers },
      90_000,
    );
    if (account) {
      // An account that is not signed in yet has no models to read. That is its state, not a
      // failed request: the app opens it for the user to set up.
      await refreshed.then(
        (list) => this.trackProviderLoad(Promise.resolve(list)),
        (error: unknown) => {
          this.probeErrors.set(only, errorMessage(error));
          return this.reloadProviders();
        },
      );
    } else {
      await this.trackProviderLoad(refreshed);
    }
    return { requestId: this.requestId(options.requestId), acknowledged: true };
  }

  private async isProviderAccount(id: string): Promise<boolean> {
    const accounts = await this.loadProviderAccounts().catch(() => []);
    return accounts.some((account) => account.id === id && account.extends !== undefined);
  }

  async listProviderControls(
    draft: Parameters<OldDaemonClient["listProviderControls"]>[0],
    options?: { requestId?: string },
  ): ReturnType<OldDaemonClient["listProviderControls"]> {
    const { provider } = draft;
    const result = {
      provider,
      requestId: this.requestId(options?.requestId),
      fetchedAt: new Date().toISOString(),
    };
    try {
      if (!this.hostInfo?.capabilities.includes("provider_controls")) {
        throw notSupported("Draft provider controls");
      }
      const selection = await this.agentModelParams(provider, draft.model, draft.thinkingOptionId);
      const params = {
        provider,
        model: selection.model,
        mode: draft.modeId,
        thought_level: selection.options?.thought_level,
      } satisfies Methods["provider.controls.list"]["params"];
      const key = JSON.stringify(params);
      if (
        !this.draftProbe ||
        this.draftProbe.key !== key ||
        this.draftProbe.expires <= Date.now()
      ) {
        const request = this.call<Methods["provider.controls.list"]["result"]>(
          "provider.controls.list",
          params,
          90_000,
        );
        this.draftProbe = { key, expires: Date.now() + 300_000, result: request };
        request.catch(() => {
          if (this.draftProbe?.result === request) this.draftProbe = null;
        });
      }
      const { controls, options: defaults } = optionControls(await this.draftProbe.result);
      return {
        ...result,
        controls,
        options: { ...defaults, ...draft.featureValues, ...draft.providerOptions },
        error: null,
      };
    } catch (error) {
      return { ...result, error: errorMessage(error) };
    }
  }

  async getProviderDiagnostic(provider: AgentProvider, options?: { requestId?: string }) {
    // The sheet's Run again action must bypass the catalog cache.
    const list = await this.call<ProviderInfo[]>("provider.list", { probe: true });
    const entry = list.find((p) => p.id === provider);
    const diagnostic = entry
      ? [
          entry.name,
          `  Diagnostic: ${entry.diagnostic?.trim() || "No diagnostic available"}`,
          `  Models: ${entry.available ? entry.models.length : "—"}`,
          `  Status: ${entry.available ? "Ready" : "Unavailable"}`,
        ].join("\n")
      : `${provider}\n  Error: Provider ${provider} is not configured`;
    return { provider, requestId: this.requestId(options?.requestId), diagnostic };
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
      providers: list.map((p) => ({
        provider: p.id,
        available: p.available && p.enabled !== false,
        error: null,
      })),
      error: null,
      fetchedAt: this.providersFetchedAt ?? new Date().toISOString(),
      requestId: this.requestId(options.requestId),
    };
  }

  // ---------------------------------------------------------------- files
  private readonly fileMethods = createFileMethods(
    this,
    () => this.hostInfo?.capabilities.includes("native_file_targets") === true,
  );
  readonly listDirectory = this.fileMethods.listDirectory;
  readonly readFile = this.fileMethods.readFile;
  readonly readFileConditional = this.fileMethods.readFileConditional;
  readonly writeFile = this.fileMethods.writeFile;
  readonly requestDownloadToken = this.fileMethods.requestDownloadToken;
  readonly createFileEntry = this.fileMethods.createFileEntry;
  readonly renameFileEntry = this.fileMethods.renameFileEntry;
  readonly duplicateFileEntry = this.fileMethods.duplicateFileEntry;
  readonly deleteFileEntry = this.fileMethods.deleteFileEntry;
  readonly getDirectorySuggestions = this.fileMethods.getDirectorySuggestions;

  private readonly clientCommands = createClientCommands(
    () => ({
      call: (method, params, options) =>
        this.call<Methods[typeof method]["result"]>(method, params, options?.timeoutMs),
    }),
    (given) => this.requestId(given),
    (capability) => this.hostInfo?.capabilities.includes(capability) === true,
  );
  readonly createTerminal = this.clientCommands.createTerminal;
  readonly sendTerminalInput = this.clientCommands.sendTerminalInput;
  readonly killTerminal = this.clientCommands.killTerminal;
  readonly renameTerminal = this.clientCommands.renameTerminal;
  readonly cloneGithubProject = this.clientCommands.cloneGithubProject;

  async readProjectConfig(
    repoRoot: string,
    requestId?: string,
  ): ReturnType<OldDaemonClient["readProjectConfig"]> {
    this.requireCapability("project_config_edit");
    return this.call("project.config.read", {
      repoRoot,
      requestId: this.requestId(requestId),
    } satisfies Methods["project.config.read"]["params"]);
  }

  async writeProjectConfig(
    input: Parameters<OldDaemonClient["writeProjectConfig"]>[0],
  ): ReturnType<OldDaemonClient["writeProjectConfig"]> {
    this.requireCapability("project_config_edit");
    return this.call("project.config.write", {
      ...input,
      requestId: this.requestId(input.requestId),
    } satisfies Methods["project.config.write"]["params"]);
  }

  /**
   * `file.upload`: bytes on the returned channel, `END` last, then `file.upload.finish`.
   * Without `workspace_id` or `cwd` the file is staged for attachments.
   */
  private async upload(params: Record<string, unknown>, bytes: Uint8Array) {
    const started = await this.call<Methods["file.upload"]["result"]>("file.upload", {
      ...params,
      size: bytes.length,
    });
    for (let at = 0; at < bytes.length; at += UPLOAD_CHUNK) {
      this.conn.upload(started.channel, bytes.subarray(at, at + UPLOAD_CHUNK), false);
    }
    this.conn.upload(started.channel, new Uint8Array(0), true);
    const done = await this.call<Methods["file.upload.finish"]["result"]>("file.upload.finish", {
      upload: started.upload,
    });
    return { upload: started.upload, ...done };
  }

  async uploadFile(
    input: Parameters<OldDaemonClient["uploadFile"]>[0],
  ): ReturnType<OldDaemonClient["uploadFile"]> {
    const requestId = this.requestId(input.requestId);
    try {
      const { fileName, mimeType } = input;
      const bytes = input.bytes instanceof Uint8Array ? input.bytes : new Uint8Array(input.bytes);
      const { upload, path, size } = await this.upload({ path: fileName }, bytes);
      if (typeof upload !== "string" || typeof path !== "string" || !Number.isFinite(size)) {
        throw new Error("Invalid file upload response");
      }
      return {
        requestId,
        file: { type: "uploaded_file", id: upload, fileName, mimeType, size, path },
        error: null,
      };
    } catch (error) {
      return { requestId, file: null, error: errorMessage(error) };
    }
  }

  /** Rust-only, for workspace writes over `file.write`'s 5 MiB cap. */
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

  // ---------------------------------------------------------------- voice

  private hostHasSpeech(): boolean {
    return this.hostInfo?.capabilities.includes("speech") === true;
  }

  /**
   * `capabilities.voice.voice` for server_info. Voice mode runs on the host this socket reaches
   * (its audio streams on an upload channel of this socket), so readiness is that host's; agent
   * calls and the agent's `speak` cross to the agent's host (`voice.start {host}`).
   */
  private async voiceCapability(): Promise<{ enabled: boolean; reason: string }> {
    if (!this.conn.welcome?.capabilities.includes("speech")) {
      return { enabled: false, reason: VOICE_UNSUPPORTED };
    }
    try {
      const r = await this.callEntry<{ realtimeVoice: SpeechReadinessState }>(
        "speech.readiness",
        {},
      );
      const v = r.realtimeVoice;
      return { enabled: v.enabled, reason: v.available ? "" : v.message };
    } catch (error) {
      this.logger.warn({ err: error }, "speech.readiness failed");
      return { enabled: false, reason: VOICE_UNSUPPORTED };
    }
  }

  /**
   * `set_voice_mode`. Voice mode is one `voice.start` call on the entry host, whose events are
   * the old session messages (`voice_input_state`, `transcription_result`, `audio_output`,
   * `activity_log`); its first event, `started`, answers this. Disabling, or enabling another
   * agent, ends the current call.
   */
  async setVoiceMode(enabled: boolean, agentId?: string): Promise<SetVoiceModePayload> {
    const requestId = this.requestId();
    await this.stopVoice();
    if (!enabled) {
      return { requestId, enabled: false, agentId: null, accepted: true, error: null };
    }
    if (!agentId) throw new Error("set_voice_mode: agentId is required");
    const session = this.startVoice(agentId);
    try {
      await session.started;
    } catch (error) {
      if (this.voice === session) this.voice = null;
      throw voiceModeError(error);
    }
    return { requestId, enabled: true, agentId, accepted: true, error: null };
  }

  private startVoice(agentId: string): VoiceSession {
    const cancel = new AbortController();
    let resolve!: (s: VoiceStarted) => void;
    let reject!: (e: unknown) => void;
    const started = new Promise<VoiceStarted>((res, rej) => {
      resolve = res;
      reject = rej;
    });
    started.catch(() => undefined);
    const session: VoiceSession = { agentId, started, cancel };
    this.voice = session;
    this.conn
      .call(
        "voice.start",
        { agent: agentId, ...(this.host ? { host: this.host } : {}) },
        {
          timeoutMs: VOICE_CALL_TIMEOUT_MS,
          signal: cancel.signal,
          onEvent: (event, data) => {
            if (event === "started") {
              resolve(data as VoiceStarted);
              return;
            }
            if (this.voice === session) this.dispatch({ type: event, payload: data });
          },
        },
      )
      .then(
        () => reject(new Error("Voice mode ended")),
        (error: unknown) => {
          reject(error);
          if (!cancel.signal.aborted) this.logger.warn({ err: error }, "voice.start ended");
        },
      )
      .finally(() => {
        if (this.voice === session) this.voice = null;
      });
    return session;
  }

  private async stopVoice(): Promise<void> {
    const session = this.voice;
    if (!session) return;
    this.voice = null;
    try {
      const { session: id } = await session.started;
      await this.conn.call("voice.stop", { session: id }, { timeoutMs: 5_000 });
    } catch {
      // Not started, or the socket is gone (which ends the session anyway).
    }
    session.cancel.abort();
  }

  /** Microphone PCM for voice mode, on the session's upload channel. */
  async sendVoiceAudioChunk(audio: string, _format: string, _isLast = false): Promise<void> {
    const session = this.voice;
    if (!session) return;
    // Chunks wait on the same resolved promise, so they upload in the order they came.
    await session.started.then(
      (s) => this.conn.upload(s.channel, decodeBase64(audio), false),
      () => undefined,
    );
  }

  /** The app played an `audio_output` chunk; the agent's `speak` moves on. */
  async audioPlayed(id: string): Promise<void> {
    const session = this.voice;
    if (!session) return;
    try {
      const s = await session.started;
      await this.conn.call("voice.played", { session: s.session, id }, {});
    } catch (error) {
      this.logger.warn({ err: error }, "voice.played failed");
    }
  }

  /** Stop voice playback and the voice agent's running turn. */
  async abortRequest(): Promise<void> {
    const session = this.voice;
    if (!session) return;
    const s = await session.started;
    await this.conn.call("voice.abort", { session: s.session }, {});
  }

  async listLocalSpeechModels(_requestId?: string): Promise<LocalSpeechModel[]> {
    if (!this.hostHasSpeech()) throw this.unsupported("Local speech models");
    const r = await this.call<{ models: LocalSpeechModel[] }>("speech.local_models.list", {});
    return r.models;
  }

  async downloadLocalSpeechModel(modelId: string, _requestId?: string): Promise<void> {
    if (!this.hostHasSpeech()) throw this.unsupported("Local speech models");
    await this.call("speech.local_models.download", { modelId });
  }

  async deleteLocalSpeechModel(modelId: string, _requestId?: string): Promise<void> {
    if (!this.hostHasSpeech()) throw this.unsupported("Local speech models");
    await this.call("speech.local_models.delete", { modelId });
  }

  // ---------------------------------------------------------------- dictation

  async startDictationStream(
    dictationId: string,
    format: string,
    options?: StartDictationStreamOptions,
  ): Promise<void> {
    const started = this.conn.call<DictationStartResult>(
      "dictation.start",
      { mime: format, preview: true },
      { timeoutMs: options?.timeoutMs ?? DICTATION_START_TIMEOUT_MS },
    );
    // Chunks are chained on this promise so uploads keep their order.
    started.catch(() => undefined);
    const stream: DictationSession = { chain: started, previewAbort: new AbortController() };
    this.dictation.set(dictationId, stream);
    try {
      const result = await started;
      if (result.preview) this.scheduleDictationPreview(dictationId, stream, result.session, 2_500);
    } catch (error) {
      if (this.dictation.get(dictationId) === stream) this.dictation.delete(dictationId);
      throw toDictationStreamError(error);
    }
  }

  private scheduleDictationPreview(
    dictationId: string,
    stream: DictationSession,
    session: string,
    delay: number,
  ): void {
    if (this.dictation.get(dictationId) !== stream) return;
    stream.previewTimer = setTimeout(async () => {
      // The sender opens a new upload and replays its audio after reconnecting.
      if (this.conn.getState().status !== "connected") return;
      try {
        const { text } = await this.conn.call<{ text: string | null }>(
          "dictation.preview",
          { session },
          { signal: stream.previewAbort.signal, timeoutMs: 8_000 },
        );
        if (text && this.dictation.get(dictationId) === stream) {
          this.dispatch({
            type: "dictation_stream_partial",
            payload: { dictationId, text, previewOnly: true },
          });
        }
      } catch (error) {
        if (isCode(error, "not_found")) return;
        // Preview failures do not block the final transcription.
      }
      this.scheduleDictationPreview(dictationId, stream, session, DICTATION_PREVIEW_INTERVAL_MS);
    }, delay);
  }

  private takeDictationStream(dictationId: string): DictationSession | undefined {
    const stream = this.dictation.get(dictationId);
    if (!stream) return;
    this.dictation.delete(dictationId);
    clearTimeout(stream.previewTimer);
    stream.previewAbort.abort();
    return stream;
  }

  /** Rejects when the chunk could not be sent, so the app starts the clip over. */
  async sendDictationStreamChunk(
    dictationId: string,
    seq: number,
    audio: string,
    _format: string,
  ): Promise<void> {
    const s = this.dictation.get(dictationId);
    if (!s) throw unknownDictation(dictationId);
    const sent = s.chain.then((started) => {
      this.conn.upload(started.channel, decodeBase64(audio), false);
      // The app waits for an ack per chunk before it finishes the clip.
      this.dispatch({ type: "dictation_stream_ack", payload: { dictationId, ackSeq: seq } });
      return started;
    });
    s.chain = sent;
    try {
      await sent;
    } catch (error) {
      throw toDictationStreamError(error);
    }
  }

  async finishDictationStream(
    dictationId: string,
    _finalSeq: number,
  ): Promise<{ dictationId: string; text: string }> {
    const s = this.takeDictationStream(dictationId);
    if (!s) throw unknownDictation(dictationId);
    try {
      const started = await s.chain;
      this.conn.upload(started.channel, new Uint8Array(0), true);
      const r = await this.conn.call<{ text: string }>(
        "dictation.finish",
        { session: started.session },
        { timeoutMs: DICTATION_FINISH_TIMEOUT_MS },
      );
      return { dictationId, text: r.text };
    } catch (error) {
      throw toDictationStreamError(error);
    }
  }

  cancelDictationStream(dictationId: string): void {
    const s = this.takeDictationStream(dictationId);
    if (!s) return;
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
  const options = { ...profile.featureValues, ...profile.options };
  return {
    id: profile.id,
    name: profile.name,
    provider: profile.provider,
    model: profile.model,
    mode: profile.modeId,
    thinking_option_id: profile.thinkingOptionId,
    options: checkedSessionOptions(options),
    launch_options: options,
    system_prompt: profile.systemPrompt,
    notes: profile.notes,
    icon: profile.icon,
    color: profile.color,
  };
}

function checkedSessionOptions(rawOptions: Record<string, unknown>): Record<string, string> {
  if (Object.values(rawOptions).some((value) => value === null)) {
    throw notSupported("Resetting an agent option");
  }
  const settings = stringOptions(rawOptions);
  if (Object.keys(settings).length !== Object.keys(rawOptions).length) {
    throw notSupported("Setting a non-scalar agent option");
  }
  return settings;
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

const UNSUPPORTED_AUTHENTICATION: OldDaemonClient["authentication"] = {
  listSources: () => Promise.reject(notSupported("authentication.listSources")),
  start: () => Promise.reject(notSupported("authentication.start")),
  input: () => Promise.reject(notSupported("authentication.input")),
  cancel: () => Promise.reject(notSupported("authentication.cancel")),
  disconnect: () => Promise.reject(notSupported("authentication.disconnect")),
  revoke: () => Promise.reject(notSupported("authentication.revoke")),
  observeSources: () => failedOwned(notSupported("authentication.observeSources")),
  observeAttempt: () => failedOwned(notSupported("authentication.observeAttempt")),
};

installAbsent(AdapterDaemonClient.prototype);
installUnsupported(AdapterDaemonClient.prototype);

/**
 * The app's view of the client: the adapter's own members, plus every other
 * old-client member with its old signature. Those are installed at runtime by
 * ./unsupported and fail with "not supported by this host".
 */
export type ImplementedClientMethod = keyof AdapterDaemonClient;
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

const CLIENT_TYPES: readonly WSClientType[] = ["mobile", "browser", "cli", "mcp", "hub"];

/** The client type the daemon recorded, in the protocol's set. Anything else reads as "cli". */
function clientTypeOf(value: string | undefined): WSClientType {
  return CLIENT_TYPES.find((t) => t === value) ?? "cli";
}

/** The transport the daemon recorded. RS names only local and direct connections. */
function transportOf(value: string): DaemonSessionTransport {
  return value === "local" ? "local" : "direct";
}

/** One RS connection in the session shape the app's Devices view reads. */
function toDaemonSessionSummary(
  s: RsClientSession,
  mySession: string | undefined,
): DaemonSessionSummary {
  return {
    sessionId: s.sessionId,
    ...(s.deviceKey ? { deviceKey: s.deviceKey } : {}),
    principalId: s.principalId,
    ...(s.accountId ? { accountId: s.accountId } : {}),
    ...(s.credentialId ? { credentialId: s.credentialId } : {}),
    isCurrentSession: mySession !== undefined && s.sessionId === mySession,
    name: s.name ?? null,
    platform: s.platform ?? null,
    clientType: clientTypeOf(s.clientType),
    appKind: s.appKind ?? null,
    osName: s.osName ?? null,
    osVersion: s.osVersion ?? null,
    deviceModel: s.deviceModel ?? null,
    browserName: s.browserName ?? null,
    appVersion: s.appVersion ?? null,
    transport: transportOf(s.transport),
    remoteIp: s.remoteIp ?? null,
    ipSource: s.ipSource === "direct" ? "direct" : null,
    permissions: [],
    connectedAt: iso(s.connectedAtMs),
    socketCount: 1,
  };
}
