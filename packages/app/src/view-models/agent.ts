// The agent as the app shows it, and its mapping from the Rust daemon's wire shapes (D10 stage 2).
// The TypeScript daemon's path still builds the same `Agent` from its snapshot payload
// (utils/agent-snapshots.ts).

import type { AgentAddress } from "@getpaseo/protocol/addresses";
import { PARENT_AGENT_ID_LABEL, parentAddressLabels } from "@getpaseo/protocol/agent-labels";
import type { AgentLifecycleStatus } from "@getpaseo/protocol/agent-lifecycle";
import type {
  AgentCapabilityFlags,
  AgentMetric,
  AgentMode,
  AgentOptionControl,
  AgentPermissionRequest,
  AgentPersistenceHandle,
  AgentProvider,
  AgentUsage,
  JsonValue,
  ProviderOptions,
} from "@getpaseo/protocol/agent-types";
import type {
  AgentBackgroundWorkSummary,
  ProjectPlacementPayload,
} from "@getpaseo/protocol/messages";
import { TURN_LIVENESS_IDLE, type TurnLiveness } from "@/timeline/turn-liveness";
import type {
  WireAgent,
  WireAgentOption,
  WireChoice,
  WireProject,
  WireWorkspace,
} from "@/subscriptions/wire";
import type { AgentAttention } from "./attention";
import { isAddedWorkspace, isVcsWorkspace, workspaceBookmark } from "./workspace-vcs";

export interface AgentRuntimeInfo {
  provider: AgentProvider;
  sessionId: string | null;
  model?: string | null;
  modeId?: string | null;
  thinkingOptionId?: string | null;
  extra?: Record<string, unknown>;
}

export interface Agent {
  serverId: string;
  id: string;
  provider: AgentProvider;
  status: AgentLifecycleStatus;
  backgroundWork?: AgentBackgroundWorkSummary;
  /** Everything the agent waits on once its turn ends. Absent from older daemons. */
  waitingOn?: number;
  turn: TurnLiveness;
  createdAt: Date;
  updatedAt: Date;
  lastUserMessageAt: Date | null;
  lastActivityAt: Date;
  capabilities: AgentCapabilityFlags;
  currentModeId: string | null;
  availableModes: AgentMode[];
  pendingPermissions: AgentPermissionRequest[];
  persistence: AgentPersistenceHandle | null;
  runtimeInfo?: AgentRuntimeInfo;
  usageScopeKey?: string;
  lastUsage?: AgentUsage;
  /** What the provider reports about the session, as label and value rows. */
  sessionMetrics?: AgentMetric[];
  lastError?: string | null;
  title: string | null;
  cwd: string;
  workspaceId?: string;
  model: string | null;
  options?: ProviderOptions;
  controls?: AgentOptionControl[];
  thinkingOptionId?: string | null;
  requiresAttention?: boolean;
  attentionReason?: "finished" | "error" | "permission" | null;
  attentionTimestamp?: Date | null;
  archivedAt?: Date | null;
  /** Background agents stay out of tabs, the subagent track and agent lists. Open them by id. */
  background?: boolean;
  /** Made by an agent: no tab opens for it on its own; it still shows in subagent tracks. */
  hidden?: boolean;
  /** Parsed once from the wire `parent`. `parentServerId` is set only for a parent on another server. */
  parentAgentId: string | null;
  parentServerId?: string | null;
  labels: Record<string, string>;
  metadata?: Record<string, JsonValue>;
  projectPlacement?: ProjectPlacementPayload | null;
}

/** Fields prepared by the directory feed for the shared view. */
export interface AgentExtras {
  heartbeatCount?: number;
  pendingPermissions: AgentPermissionRequest[];
  /** When the turn in progress began, else the last prompt; ms since the epoch. */
  lastUserMessageAt?: number;
  /** The provider's modes from `provider.list`, once loaded. */
  providerModes?: WireChoice[];
  /** Session select controls supplied with this agent's row. */
  options?: WireAgentOption[];
}

export interface AgentViewContext {
  serverId: string;
  workspace?: WireWorkspace;
  project?: WireProject;
  attention?: AgentAttention;
  extras: AgentExtras;
}

/** Categories with their own picker: mode, model and the thinking level (`thinkingOptionId`). */
const PICKER_CATEGORIES = new Set(["mode", "model", "thought_level"]);

/** codex-acp lists one model per reasoning effort: `gpt-5[high]`. */
const EFFORT_ID = /^(.+)\[([^\]]+)\]$/;

/** `gpt-5[high]` → `{model: "gpt-5", effort: "high"}`; other ids have no effort. */
export function splitEffort(id: string): { model: string; effort: string | null } {
  const m = EFFORT_ID.exec(id);
  return m ? { model: m[1], effort: m[2] } : { model: id, effort: null };
}

/** A blocked agent is mid-turn waiting on a permission: running, with pending permissions. */
export function agentStatus(status: WireAgent["status"]): AgentLifecycleStatus {
  switch (status) {
    case "starting":
      return "initializing";
    case "blocked":
      return "running";
    default:
      return status;
  }
}

function isTurnOpen(status: WireAgent["status"]): boolean {
  return status === "running" || status === "blocked";
}

/**
 * ACP sessions report the provider's default model as the id `default`. No provider lists it, so
 * the app would show the raw id; null shows the app's "Default".
 */
function agentModel(model: string | undefined): string | null {
  if (model == null || model === "default") return null;
  return splitEffort(model).model;
}

/** The effort of a `model[effort]` id, else the session's `thought_level` option. */
function agentThinking(agent: WireAgent, options: WireAgentOption[] | undefined): string | null {
  const effort = agent.model ? splitEffort(agent.model).effort : null;
  return effort ?? options?.find((o) => o.category === "thought_level")?.current ?? null;
}

/**
 * Session select options as the composer's select controls; the values are `current`. Mode, model
 * and thinking have their own pickers.
 */
function optionControls(
  options: WireAgentOption[] | undefined,
): Pick<Agent, "controls" | "options"> {
  if (!options) return {};
  const shown = options.filter((o) => !PICKER_CATEGORIES.has(o.category ?? ""));
  return {
    controls: shown.map((o) => ({
      type: "select" as const,
      key: o.id,
      label: o.name,
      choices: o.choices.map((c) => ({ value: c.id, label: c.name })),
    })),
    options: Object.fromEntries(
      shown.flatMap((o) => (o.current == null ? [] : [[o.id, o.current]])),
    ),
  };
}

function availableModes(current: string | undefined, modes: WireChoice[] = []): AgentMode[] {
  const list: AgentMode[] = modes.map((m) => ({
    id: m.id,
    label: m.name,
    ...(m.description ? { description: m.description } : {}),
    ...(m.icon ? { icon: m.icon } : {}),
    ...(m.color_tier ? { colorTier: m.color_tier } : {}),
  }));
  if (current && !list.some((m) => m.id === current)) list.push({ id: current, label: current });
  return list;
}

function baseName(p: string): string {
  const parts = p.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? p;
}

type Checkout = ProjectPlacementPayload["checkout"];

function workspaceCheckout(
  workspace: WireWorkspace,
  isGit: boolean,
  projectPath: string,
): Checkout {
  const cwd = workspace.path;
  const currentBranch = workspaceBookmark(workspace);
  if (!isGit) {
    return {
      cwd,
      isGit: false,
      currentBranch: null,
      remoteUrl: null,
      worktreeRoot: null,
      isPaseoOwnedWorktree: false,
      mainRepoRoot: null,
    };
  }
  if (isAddedWorkspace(workspace)) {
    return {
      cwd,
      isGit: true,
      currentBranch,
      remoteUrl: null,
      worktreeRoot: cwd,
      isPaseoOwnedWorktree: true,
      mainRepoRoot: projectPath,
    };
  }
  return {
    cwd,
    isGit: true,
    currentBranch,
    remoteUrl: null,
    worktreeRoot: cwd,
    isPaseoOwnedWorktree: false,
    mainRepoRoot: null,
  };
}

/** Where the agent sits in the sidebar: its workspace, under its project. */
export function workspacePlacement(
  workspace: WireWorkspace,
  project: WireProject | undefined,
): ProjectPlacementPayload | null {
  if (!workspace.project_id) return null;
  const isGit = isVcsWorkspace(workspace, project);
  const projectPath = project?.path ?? workspace.path;
  return {
    projectKey: workspace.project_id,
    projectName: project?.name ?? baseName(projectPath),
    workspaceName: workspace.title,
    checkout: workspaceCheckout(workspace, isGit, projectPath),
  };
}

/** An agent whose workspace the host has not sent: keyed by the workspace id, with no checkout. */
function unknownPlacement(workspaceId: string): ProjectPlacementPayload {
  return {
    projectKey: workspaceId,
    projectName: workspaceId,
    checkout: {
      cwd: "",
      isGit: false,
      currentBranch: null,
      remoteUrl: null,
      worktreeRoot: null,
      isPaseoOwnedWorktree: false,
      mainRepoRoot: null,
    },
  };
}

/**
 * The wire `parent` is `host/agentId`, and on RS the app's serverId is the host id, so the host
 * part is the parent's serverId. A bare id is a parent on the child's own server.
 */
function parseParentRef(parent: string | undefined, childServerId: string): AgentAddress | null {
  if (!parent) return null;
  const slash = parent.lastIndexOf("/");
  const agentId = parent.slice(slash + 1).trim();
  if (!agentId) return null;
  const serverId = slash > 0 ? parent.slice(0, slash).trim() : "";
  return { serverId: serverId || childServerId, agentId };
}

function parentLabels(parent: AgentAddress | null, childServerId: string): Record<string, string> {
  if (!parent) return {};
  if (parent.serverId === childServerId) return { [PARENT_AGENT_ID_LABEL]: parent.agentId };
  return parentAddressLabels(parent);
}

function agentTurn(agent: WireAgent, lastUserMessageAt: Date | null): TurnLiveness {
  return isTurnOpen(agent.status)
    ? {
        phase: "open",
        turnId: null,
        startedAt:
          agent.last_turn_at === undefined ? lastUserMessageAt : new Date(agent.last_turn_at),
        cancellationRequestId: null,
      }
    : TURN_LIVENESS_IDLE;
}

function sessionMetrics(agent: WireAgent): Agent["sessionMetrics"] {
  return agent.session_metrics?.map(({ label, value, tone }) => ({
    label,
    value,
    ...(tone === "default" || tone === "ok" || tone === "warning" || tone === "danger"
      ? { tone }
      : {}),
  }));
}

export function agentWaitingOn(agent: WireAgent): number {
  return (agent.background_tasks ?? 0) + (agent.awaited_agents ?? 0);
}

export function toAgent(agent: WireAgent, ctx: AgentViewContext): Agent {
  const caps = new Set(agent.capabilities);
  const parent = parseParentRef(agent.parent, ctx.serverId);
  const { extras, attention } = ctx;
  const heartbeatCount = extras.heartbeatCount ?? 0;
  const runningCount = agent.background_tasks ?? 0;
  const updatedAt = new Date(agent.updated_at);
  const lastUserMessageAt =
    extras.lastUserMessageAt === undefined ? null : new Date(extras.lastUserMessageAt);
  return {
    serverId: ctx.serverId,
    id: agent.id,
    provider: agent.provider,
    status: agentStatus(agent.status),
    turn: agentTurn(agent, lastUserMessageAt),
    createdAt: new Date(agent.created_at),
    updatedAt,
    lastUserMessageAt,
    lastActivityAt: new Date(agent.last_turn_at ?? agent.created_at),
    lastUsage: agent.last_usage,
    sessionMetrics: sessionMetrics(agent),
    // The daemon names what a session can do once it starts (`set_mode`, `set_model`,
    // `set_option`). It hands every session Paseo's MCP endpoint, so MCP is always on. Rewind is
    // unsupported in v1.
    capabilities: {
      supportsStreaming: true,
      supportsSessionPersistence: agent.session_id !== undefined,
      supportsDynamicModes: caps.has("set_mode"),
      supportsMcpServers: true,
      supportsReasoningStream: true,
      supportsToolInvocations: true,
      supportsRewindConversation: false,
      supportsRewindFiles: false,
      supportsRewindBoth: false,
    },
    currentModeId: agent.mode ?? null,
    availableModes: availableModes(agent.mode, extras.providerModes),
    pendingPermissions: extras.pendingPermissions,
    persistence: agent.session_id
      ? { provider: agent.provider, sessionId: agent.session_id }
      : null,
    lastError: null,
    title: agent.title || null,
    cwd: ctx.workspace?.path ?? "",
    workspaceId: agent.workspace_id,
    model: agentModel(agent.model),
    ...optionControls(extras.options),
    thinkingOptionId: agentThinking(agent, extras.options),
    requiresAttention: attention !== undefined,
    attentionReason: attention?.reason ?? null,
    attentionTimestamp: attention?.at ?? null,
    archivedAt: agent.archived ? updatedAt : null,
    ...(!agent.archived ? { waitingOn: agentWaitingOn(agent) } : {}),
    // As TS: the live count, left out for archived agents. It drives the waiting state and
    // the background work pill before agent.tasks answers.
    ...(!agent.archived && (runningCount || heartbeatCount)
      ? {
          backgroundWork: {
            count: runningCount + heartbeatCount,
            ...(heartbeatCount ? { runningCount, heartbeatCount } : {}),
          },
        }
      : {}),
    background: agent.background === true,
    hidden: agent.hidden === true,
    parentAgentId: parent?.agentId ?? null,
    parentServerId: parent && parent.serverId !== ctx.serverId ? parent.serverId : null,
    // An absent parent-server label means the child's own server.
    labels: parentLabels(parent, ctx.serverId),
    projectPlacement: ctx.workspace
      ? workspacePlacement(ctx.workspace, ctx.project)
      : unknownPlacement(agent.workspace_id),
  };
}
