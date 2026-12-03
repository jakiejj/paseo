// Translate Rust daemon shapes (wire.ts) into the payloads the app's old
// client returned. Fields the Rust daemon has no notion of get neutral values
// (empty lists, null) so app code that reads them keeps working.

import type {
  AgentMode,
  AgentModelDefinition,
  AgentPermissionRequest,
  AgentSelectOption,
  AgentTimelineItem,
  ToolCallDetail,
} from "@getpaseo/protocol/agent-types";
import type { HostDirectory } from "@getpaseo/protocol/hosts";
import { DEFAULT_TERMINAL_PROFILES } from "@getpaseo/protocol/terminal-profiles";
import type { TerminalActivity } from "@getpaseo/protocol/terminal-activity";
import type {
  AgentSnapshotPayload,
  CheckoutStatusResponse,
  MutableDaemonConfig,
  PluginListItem,
  ProjectPlacementPayload,
  UsageReportEntry,
  WorkspaceDescriptorPayload,
  WorkspaceProjectDescriptorPayload,
  WorkspaceSetupSnapshot,
} from "@getpaseo/protocol/messages";
import type {
  Agent,
  AgentOption,
  Attention,
  Choice,
  GitDiffFile,
  GitStatus,
  HostInfo,
  PermissionOption,
  PluginInfo,
  Project,
  ProviderInfo,
  SetupState,
  Terminal,
  TimelineItem,
  UsageReportWire,
  Workspace,
  WorkspaceSetup,
} from "./wire";

export function iso(ms: number | undefined | null): string {
  return new Date(typeof ms === "number" ? ms : 0).toISOString();
}

export type AttentionReason = "finished" | "error" | "permission";

export function attentionReason(kind: Attention["kind"]): AttentionReason | null {
  switch (kind) {
    case "agent_finished":
      return "finished";
    case "agent_error":
      return "error";
    case "permission_pending":
      return "permission";
    default:
      return null;
  }
}

// ---------------------------------------------------------------- agents

export interface AgentContext {
  workspace?: Workspace;
  attention?: Attention;
  pendingPermissions?: AgentPermissionRequest[];
  lastUserMessageAt?: number;
  /** The provider's modes from `provider.list`, once loaded. */
  providerModes?: Choice[];
  /** The session's select options from `agent.options.list`, once loaded. */
  options?: AgentOption[];
}

/** Categories with their own picker: mode, model and the thinking level (`thinkingOptionId`). */
const PICKER_CATEGORIES = new Set(["mode", "model", "thought_level"]);

/**
 * Session select options as the composer's select controls; the values are `current`. Mode,
 * model and thinking have their own pickers (`agent.set_mode`, `agent.set_model`, the thinking
 * options of `provider.list`'s models).
 */
function optionControls(options: AgentOption[] | undefined) {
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
      shown.flatMap((o) => (o.current === undefined ? [] : [[o.id, o.current]])),
    ),
  };
}

export function toAgentStatus(status: Agent["status"]): AgentSnapshotPayload["status"] {
  switch (status) {
    case "starting":
      return "initializing";
    // A blocked agent is mid-turn waiting on a permission; the old protocol
    // expressed that as running plus pendingPermissions.
    case "blocked":
      return "running";
    default:
      return status;
  }
}

function availableModes(current: string | undefined, modes: Choice[] = []) {
  const list = toModes(modes);
  if (current && !list.some((m) => m.id === current)) list.push({ id: current, label: current });
  return list;
}

export function toModes(modes: Choice[]): AgentMode[] {
  return modes.map((m) => ({
    id: m.id,
    label: m.name,
    ...(m.description ? { description: m.description } : {}),
  }));
}

/** codex-acp lists one model per reasoning effort: `gpt-5[high]`. */
const EFFORT_ID = /^(.+)\[([^\]]+)\]$/;

/** `gpt-5[high]` → `{model: "gpt-5", effort: "high"}`; other ids have no effort. */
export function splitEffort(id: string): { model: string; effort: string | null } {
  const m = EFFORT_ID.exec(id);
  return m ? { model: m[1], effort: m[2] } : { model: id, effort: null };
}

function toSelectOption(c: Choice): AgentSelectOption {
  return {
    id: c.id,
    label: c.name,
    ...(c.description ? { description: c.description } : {}),
    ...(c.is_default ? { isDefault: true } : {}),
  };
}

/**
 * `provider.list` models as the app's model picker entries, thinking levels included. codex-acp's
 * `model[effort]` variants become one model whose thinking options are the efforts, so the app
 * shows a model picker and a thinking picker; `agentModelId` turns the pair back into the id.
 */
function permissionKind(question: boolean, plan: boolean): "question" | "plan" | "tool" {
  if (question) return "question";
  return plan ? "plan" : "tool";
}

/** A model without effort variants, as the app's model picker entry. */
function plainModel(provider: string, c: Choice): AgentModelDefinition {
  const thinking = c.thinking_options ?? [];
  return {
    provider,
    id: c.id,
    label: c.name,
    ...(c.description ? { description: c.description } : {}),
    ...(c.is_default ? { isDefault: true } : {}),
    ...(thinking.length ? { thinkingOptions: thinking.map(toSelectOption) } : {}),
    ...(c.default_thinking_option_id
      ? { defaultThinkingOptionId: c.default_thinking_option_id }
      : {}),
  };
}

/** The entry that groups a provider's `model[effort]` variants, named from the first one. */
function effortGroup(
  provider: string,
  model: string,
  effort: string,
  c: Choice,
  levelDescription: string | undefined,
): AgentModelDefinition {
  const suffix = levelDescription ? `. ${levelDescription}` : null;
  const description =
    suffix && c.description?.endsWith(suffix)
      ? c.description.slice(0, -suffix.length)
      : c.description;
  return {
    provider,
    id: model,
    label: c.name.replace(new RegExp(`\\s*\\(${escapeRegExp(effort)}\\)$`, "i"), ""),
    ...(description ? { description } : {}),
    thinkingOptions: [],
  };
}

export function toModelDefinitions(provider: string, models: Choice[]): AgentModelDefinition[] {
  const out: AgentModelDefinition[] = [];
  const grouped = new Map<string, AgentModelDefinition>();
  for (const c of models) {
    const { model, effort } = splitEffort(c.id);
    if (effort === null) {
      out.push(plainModel(provider, c));
      continue;
    }
    // The variant's own name and description carry the effort: "6.2 Sol (low)", "<model>. <effort>".
    const level = c.thinking_options?.find((t) => t.id === effort);
    let entry = grouped.get(model);
    if (!entry) {
      entry = effortGroup(provider, model, effort, c, level?.description);
      grouped.set(model, entry);
      out.push(entry);
    }
    entry.thinkingOptions!.push({
      id: effort,
      label: level?.name ?? effort,
      ...(level?.description ? { description: level.description } : {}),
    });
    if (c.is_default) {
      entry.isDefault = true;
      entry.defaultThinkingOptionId = effort;
    }
  }
  for (const entry of grouped.values()) {
    entry.defaultThinkingOptionId ??= entry.thinkingOptions![0]?.id;
    for (const t of entry.thinkingOptions!) {
      if (t.id === entry.defaultThinkingOptionId) t.isDefault = true;
    }
  }
  return out;
}

/**
 * The provider model id for the app's model and thinking pair: `model[effort]` when the provider
 * lists such variants (the requested effort, else the model's default), else the model as is.
 */
export function agentModelId(
  models: Choice[],
  model: string,
  effort: string | null | undefined,
): string {
  const variants = models
    .map((c) => splitEffort(c.id))
    .filter((v) => v.model === model && v.effort);
  if (variants.length === 0) return model;
  const grouped = toModelDefinitions("", models).find((m) => m.id === model);
  const pick =
    variants.find((v) => v.effort === effort)?.effort ??
    grouped?.defaultThinkingOptionId ??
    variants[0].effort;
  return `${model}[${pick}]`;
}

function escapeRegExp(s: string): string {
  return s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

/**
 * ACP sessions report the provider's default model as the id `default`. No provider lists it,
 * so the app would show the raw id; null shows the app's "Default".
 */
function agentModel(model: string | undefined): string | null {
  if (model === undefined || model === "default") return null;
  return splitEffort(model).model;
}

/** The effort of a `model[effort]` id, else the session's `thought_level` option. */
function agentThinking(agent: Agent, options: AgentOption[] | undefined): string | null {
  const effort = agent.model ? splitEffort(agent.model).effort : null;
  return effort ?? options?.find((o) => o.category === "thought_level")?.current ?? null;
}

export function toAgentSnapshot(agent: Agent, ctx: AgentContext = {}): AgentSnapshotPayload {
  const caps = new Set(agent.capabilities);
  const reason = ctx.attention ? attentionReason(ctx.attention.kind) : null;
  return {
    id: agent.id,
    provider: agent.provider,
    cwd: ctx.workspace?.path ?? "",
    workspaceId: agent.workspace_id,
    model: agentModel(agent.model),
    thinkingOptionId: agentThinking(agent, ctx.options),
    ...optionControls(ctx.options),
    createdAt: iso(agent.created_at),
    updatedAt: iso(agent.updated_at),
    lastUserMessageAt: ctx.lastUserMessageAt ? iso(ctx.lastUserMessageAt) : null,
    status: toAgentStatus(agent.status),
    // The daemon names what a session can do once it starts (`set_mode`, `set_model`,
    // `set_option`; see `Agent.capabilities`). It hands every session Paseo's MCP endpoint
    // plus the project's servers, so MCP is always on. Rewind is off: the daemon's
    // `agent.rewind` is unsupported in v1 and the adapter has no `rewindAgent`.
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
    availableModes: availableModes(agent.mode, ctx.providerModes),
    pendingPermissions: ctx.pendingPermissions ?? [],
    persistence: agent.session_id
      ? { provider: agent.provider, sessionId: agent.session_id }
      : null,
    title: agent.title || null,
    labels: agent.parent ? { "paseo.parent-agent-id": agent.parent } : {},
    requiresAttention: reason !== null,
    attentionReason: reason,
    attentionTimestamp: ctx.attention ? iso(ctx.attention.created_at) : null,
    archivedAt: agent.archived ? iso(agent.updated_at) : null,
  } as AgentSnapshotPayload;
}

// ---------------------------------------------------------------- workspaces

export function toPlacement(ws: Workspace, project: Project | undefined): ProjectPlacementPayload {
  const isGit = project?.git ?? Boolean(ws.branch);
  const projectPath = project?.path ?? ws.path;
  const worktree = ws.kind === "worktree";
  const checkout = isGit
    ? {
        cwd: ws.path,
        isGit: true as const,
        currentBranch: ws.branch ?? null,
        remoteUrl: null,
        worktreeRoot: ws.path,
        isPaseoOwnedWorktree: worktree,
        mainRepoRoot: worktree ? projectPath : null,
      }
    : {
        cwd: ws.path,
        isGit: false as const,
        currentBranch: null,
        remoteUrl: null,
        worktreeRoot: null,
        isPaseoOwnedWorktree: false as const,
        mainRepoRoot: null,
      };
  return {
    projectKey: ws.project_id,
    projectName: project?.name ?? baseName(projectPath),
    workspaceName: ws.title,
    checkout,
  } as ProjectPlacementPayload;
}

function workspaceKind(ws: Workspace, isGit: boolean) {
  if (ws.kind === "worktree") return "worktree" as const;
  return isGit ? ("local_checkout" as const) : ("directory" as const);
}

export type WorkspaceBucket = WorkspaceDescriptorPayload["status"];

/**
 * The sidebar status of a workspace, from its agents, terminals and attention items. Terminals
 * count like agents (docs/terminal-activity.md): a running command is running, a prompt is
 * needs input, and `terminal_waiting` is finished. `project_untrusted` is about the project, not
 * the work in the workspace, so it does not light the row.
 */
export function workspaceBucket(
  agents: Agent[],
  attention: Attention[],
  terminals: Terminal[],
): WorkspaceBucket {
  if (
    agents.some((a) => a.status === "blocked") ||
    terminals.some((t) => t.activity === "needs_input")
  )
    return "needs_input";
  if (agents.some((a) => a.status === "error")) return "failed";
  if (
    agents.some((a) => a.status === "running" || a.status === "starting") ||
    terminals.some((t) => t.activity === "running")
  )
    return "running";
  if (attention.some((a) => a.kind !== "project_untrusted")) return "attention";
  return "done";
}

export function toWorkspaceDescriptor(
  ws: Workspace,
  project: Project | undefined,
  status: WorkspaceBucket,
  activityAt: number | null,
  setup: SetupState | null = null,
): WorkspaceDescriptorPayload {
  const projectPath = project?.path ?? ws.path;
  const isGit = project?.git ?? Boolean(ws.branch);
  return {
    id: ws.id,
    projectId: ws.project_id,
    projectDisplayName: project?.name ?? baseName(projectPath),
    projectRootPath: projectPath,
    workspaceDirectory: ws.path,
    ...(ws.kind === "worktree" ? { worktreeSlug: baseName(ws.path) } : {}),
    projectKind: isGit ? "git" : "directory",
    workspaceKind: workspaceKind(ws, isGit),
    name: ws.title || ws.branch || baseName(ws.path),
    title: ws.title || null,
    archivingAt: null,
    status,
    statusEnteredAt: null,
    // Shows the setup tab; null hides it.
    setupStatus: setup ? setupStatus(setup) : null,
    activityAt: activityAt !== null ? iso(activityAt) : null,
    createdAt: iso(ws.created_at),
    scripts: [],
    gitRuntime: isGit ? { currentBranch: ws.branch ?? null } : null,
    githubRuntime: null,
    project: toPlacement(ws, project),
  } as WorkspaceDescriptorPayload;
}

/** The app's setup words: `succeeded` is `completed`. */
function setupStatus(state: SetupState): "running" | "completed" | "failed" {
  if (state === "succeeded") return "completed";
  if (state === "failed") return "failed";
  return "running";
}

/**
 * The setup panel's snapshot. Commands that have not started yet are left out: the old daemon
 * listed a command once it ran. `index` is 1-based.
 */
export function toSetupSnapshot(
  setup: WorkspaceSetup,
  ws: Workspace | undefined,
): WorkspaceSetupSnapshot {
  const cwd = ws?.path ?? "";
  const started = setup.commands
    .map((c, i) => ({ c, index: i + 1 }))
    .filter(({ c }) => c.status !== "pending");
  return {
    status: setupStatus(setup.status),
    detail: {
      type: "worktree_setup",
      worktreePath: cwd,
      branchName: ws?.branch ?? "",
      log: started.map(({ c }) => c.log).join(""),
      commands: started.map(({ c, index }) => ({
        index,
        command: c.command,
        cwd,
        log: c.log,
        status: setupStatus(c.status),
        exitCode: c.exit_code ?? null,
        durationMs: c.duration_ms,
      })),
      ...(setup.commands.some((c) => c.truncated) ? { truncated: true } : {}),
    },
    error: setup.error ?? null,
  };
}

/** A project row; the Rust project id is stable, so it is also the key. */
export function toProjectDescriptor(project: Project): WorkspaceProjectDescriptorPayload {
  return {
    projectId: project.id,
    projectKey: project.id,
    projectDisplayName: project.name || baseName(project.path),
    projectRootPath: project.path,
    projectKind: project.git ? "git" : "directory",
  };
}

function baseName(path: string): string {
  const parts = path.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? path;
}

// ---------------------------------------------------------------- terminals

export interface TerminalInfo {
  id: string;
  name: string;
  cwd: string;
  workspaceId?: string;
  title?: string;
  createdAt?: string | null;
  isScript?: boolean;
  activity?: TerminalActivity | null;
}

/**
 * Shell integration's `activity` drives the indicator: `running` is working and `needs_input`
 * asks for input. At a prompt, `terminal_waiting` attention (raised while nobody watched) shows its
 * reason: `finished` when the command-done mark arrived, `needs_input` when it went quiet after input. The old model has no exit code, so
 * `last_exit_code` is not shown.
 */
function terminalActivity(
  t: Terminal,
  waiting: Attention | undefined,
  changedAt: number,
): TerminalActivity | null {
  if (t.activity === "needs_input") {
    return { state: "attention", attentionReason: "needs_input", changedAt };
  }
  if (t.activity === "running") return { state: "working", changedAt };
  if (waiting) {
    return { state: "attention", attentionReason: waiting.reason ?? "finished", changedAt };
  }
  if (t.activity === "idle") return { state: "idle", changedAt };
  return null;
}

export function toTerminalInfo(t: Terminal, cwd: string, waiting?: Attention): TerminalInfo {
  const changedAt = waiting?.created_at ?? t.created_at;
  const activity = terminalActivity(t, waiting, changedAt);
  return {
    activity,
    id: t.id,
    name: t.script ?? t.title,
    title: t.title,
    cwd,
    workspaceId: t.workspace_id,
    createdAt: iso(t.created_at),
    isScript: t.script !== undefined,
  };
}

// ---------------------------------------------------------------- hosts

export function toHostDirectory(
  selfId: string,
  selfName: string,
  hosts: HostInfo[],
): HostDirectory {
  return {
    self: { serverId: selfId, label: selfName },
    hosts: hosts
      .filter((h) => h.id !== selfId)
      .map((h) => ({
        registrationId: h.id,
        serverId: h.id,
        label: h.name,
        source: { id: "cluster", key: h.id },
        metadata: {},
        enabled: true,
        status: h.reachable ? ("online" as const) : ("offline" as const),
        targetDescription: h.address ?? `cluster member ${h.name}`,
        lastOnlineAt: null,
        nextRetryAt: null,
        error: null,
      })),
  } as HostDirectory;
}

// ---------------------------------------------------------------- timeline

/** ACP option kinds: allow_once, allow_always, reject_once, reject_always. */
function isAllowKind(kind: string): boolean {
  return kind.startsWith("allow");
}

/** `tool` is the timeline's tool call the permission is for, when it has one. */
export function toPermissionRequest(
  item: TimelineItem,
  provider: string,
  tool?: TimelineItem,
): AgentPermissionRequest {
  const d = item.data as {
    request_id: string;
    title?: string;
    options?: PermissionOption[];
  };
  // The permission item carries the ACP tool call (`kind`, `input`, `content`, `detail`); older
  // daemons only name it, so the earlier tool item stands in.
  const source = item.data.kind !== undefined || item.data.detail ? item : tool;
  const detail = source ? toToolDetail(source) : undefined;
  let input = source?.data.input as Record<string, unknown> | undefined;
  if (input !== undefined && (typeof input !== "object" || input === null)) input = undefined;
  // The card shows a plan from `input.plan`, and a plan request as a plan card.
  const plan = detail?.type === "plan" ? detail.text : undefined;
  if (plan !== undefined) input = { ...input, plan };
  // A question (an ACP form elicitation, such as AskUserQuestion) is the app's question form.
  const questions = item.data.question === true ? questionFormInput(detail) : undefined;
  if (questions) input = { questions };
  return {
    id: d.request_id,
    provider,
    name: d.title ?? "permission",
    kind: permissionKind(questions !== undefined, plan !== undefined),
    title: d.title,
    ...(detail ? { detail } : {}),
    ...(input ? { input } : {}),
    actions: (d.options ?? []).map((o) => ({
      id: o.id,
      label: o.name,
      behavior: isAllowKind(o.kind) ? ("allow" as const) : ("deny" as const),
    })),
  };
}

/**
 * The question form's `input.questions` from the item's `detail.questions`. The form needs a
 * `header` on each question and keys its answers by it, so headers are made unique (`Path (2)`).
 * `field` is the daemon's name for the question, which its answers are keyed by.
 */
function questionFormInput(detail: ToolCallDetail | undefined): Table[] | undefined {
  const raw = (detail as { questions?: unknown } | undefined)?.questions;
  if (!Array.isArray(raw) || raw.length === 0) return undefined;
  const headers = new Set<string>();
  return raw.map((q: Table) => {
    const base = str(q.header) ?? String(q.question ?? "");
    let header = base;
    for (let n = 2; headers.has(header); n++) header = `${base} (${n})`;
    headers.add(header);
    const out: Table = {
      question: q.question,
      header,
      options: Array.isArray(q.options) ? q.options : [],
      multiSelect: q.multiSelect === true,
      allowOther: q.allowOther !== false,
    };
    const field = str(q.field);
    if (field) out.field = field;
    return out;
  });
}

/**
 * The daemon's `answers` for a question form's answers: the form keys them by header, the daemon
 * by the question's `field` (older daemons: by question text). Unknown keys pass through (the
 * daemon also matches question texts and headers).
 */
export function questionAnswers(
  request: AgentPermissionRequest | undefined,
  answers: Record<string, unknown>,
): Record<string, string> {
  const questions = (request?.input as { questions?: unknown } | undefined)?.questions;
  const list = Array.isArray(questions) ? (questions as Table[]) : [];
  const out: Record<string, string> = {};
  for (const [key, value] of Object.entries(answers)) {
    if (typeof value !== "string") continue;
    const q = list.find((x) => x.header === key) ?? list.find((x) => x.question === key);
    out[str(q?.field) ?? str(q?.question) ?? key] = value;
  }
  return out;
}

/** Pick the ACP option for an old-style allow/deny answer. */
export function pickPermissionOption(
  options: PermissionOption[],
  response: { behavior: "allow" | "deny"; selectedActionId?: string },
): string | null {
  if (response.selectedActionId && options.some((o) => o.id === response.selectedActionId)) {
    return response.selectedActionId;
  }
  const want =
    response.behavior === "allow"
      ? ["allow_once", "allow_always"]
      : ["reject_once", "reject_always"];
  for (const kind of want) {
    const hit = options.find((o) => o.kind === kind);
    if (hit) return hit.id;
  }
  const loose = options.find((o) => isAllowKind(o.kind) === (response.behavior === "allow"));
  return loose?.id ?? null;
}

function toolStatus(s: unknown): "running" | "completed" | "failed" | "canceled" {
  switch (s) {
    case "completed":
      return "completed";
    case "failed":
      return "failed";
    case "canceled":
    case "cancelled":
      return "canceled";
    default:
      return "running";
  }
}

/** ACP tool call content: text blocks, file diffs, embedded terminals. */
type ToolContent =
  | { type: "content"; content?: { type?: string; text?: string } }
  | { type: "diff"; path: string; oldText?: string | null; newText: string }
  | { type: string };

function str(v: unknown): string | undefined {
  return typeof v === "string" && v.length > 0 ? v : undefined;
}

function num(v: unknown): number | undefined {
  return typeof v === "number" ? v : undefined;
}

interface AcpToolCall {
  title?: string;
  kind?: string;
  input?: unknown;
  output?: unknown;
  content?: ToolContent[];
  locations?: { path: string; line?: number }[];
}

type DiffContent = Extract<ToolContent, { type: "diff" }>;

/** The text blocks of a tool call's content, else a string raw output. */
function toolText(d: AcpToolCall): string | undefined {
  const blocks = (d.content ?? []).flatMap((c) => {
    const text =
      c.type === "content" ? (c as { content?: { text?: unknown } }).content?.text : null;
    return typeof text === "string" ? [text] : [];
  });
  return blocks.join("\n") || str(d.output);
}

function editDetail(diff: DiffContent | undefined, path: string | undefined, input: Table) {
  if (diff && (diff.oldText === null || diff.oldText === undefined)) {
    return { type: "write" as const, filePath: diff.path, content: diff.newText };
  }
  if (diff) {
    return {
      type: "edit" as const,
      filePath: diff.path,
      oldString: diff.oldText ?? "",
      newString: diff.newText,
    };
  }
  if (!path) return null;
  return {
    type: "edit" as const,
    filePath: path,
    oldString: str(input.old_string),
    newString: str(input.new_string) ?? str(input.content),
  };
}

type Table = Record<string, unknown>;

/**
 * The daemon's `detail` (the app's ToolCallDetail with snake_case keys) when it sends one;
 * else the ACP tool call (`kind`, `rawInput`, `content`, `locations`) as the old typed detail.
 */
export function toToolDetail(item: TimelineItem): ToolCallDetail {
  const raw = item.data.detail;
  if (raw && typeof raw === "object" && typeof (raw as Table).type === "string") {
    return fromDaemonDetail(raw as Table);
  }
  const d = item.data as AcpToolCall;
  return typedDetail(d) ?? { type: "unknown", input: d.input ?? null, output: d.output ?? null };
}

function camelKeys(t: Table): Table {
  const out: Table = {};
  for (const [k, v] of Object.entries(t)) {
    out[k.replace(/_([a-z])/g, (_, c: string) => c.toUpperCase())] = v;
  }
  return out;
}

/** Top-level keys and each question's keys to camelCase; values (`input`, `output`) stay. */
function fromDaemonDetail(raw: Table): ToolCallDetail {
  const out = camelKeys(raw);
  if (Array.isArray(raw.questions)) {
    out.questions = raw.questions.map((q) =>
      q && typeof q === "object" ? camelKeys(q as Table) : q,
    );
  }
  return out as ToolCallDetail;
}

function toolPath(d: AcpToolCall, diff: DiffContent | undefined, input: Table) {
  return diff?.path ?? d.locations?.[0]?.path ?? str(input.file_path) ?? str(input.path);
}

function typedDetail(d: AcpToolCall): ToolCallDetail | null {
  const input = (d.input && typeof d.input === "object" ? d.input : {}) as Table;
  const diff = d.content?.find((c): c is DiffContent => c.type === "diff");
  const path = toolPath(d, diff, input);
  const title = d.title ?? "";
  switch (d.kind) {
    case "edit":
    case "delete":
    case "move":
      return editDetail(diff, path, input);
    case "read":
      return path
        ? {
            type: "read",
            filePath: path,
            content: toolText(d),
            offset: num(input.offset),
            limit: num(input.limit),
          }
        : null;
    case "execute":
      return { type: "shell", command: str(input.command) ?? title, output: toolText(d) };
    case "search":
      return {
        type: "search",
        query: str(input.pattern) ?? str(input.query) ?? title,
        content: toolText(d),
      };
    case "fetch":
      return {
        type: "fetch",
        url: str(input.url) ?? title,
        prompt: str(input.prompt),
        result: toolText(d),
      };
    default:
      return null;
  }
}

export function toToolCallItem(item: TimelineItem): AgentTimelineItem {
  const d = item.data as {
    tool_call_id?: string;
    title?: string;
    kind?: string;
    status?: string;
    tool_name?: string;
    error?: string;
  };
  const status = toolStatus(d.status);
  return {
    type: "tool_call",
    callId: d.tool_call_id ?? item.id,
    name: d.tool_name || d.title || d.kind || "tool",
    status,
    error: status === "failed" ? { message: d.error ?? "Tool call failed" } : null,
    detail: toToolDetail(item),
  } as AgentTimelineItem;
}

export function toTodoItem(item: TimelineItem): AgentTimelineItem {
  const entries = (item.data.entries as { content: string; status: string }[] | undefined) ?? [];
  return {
    type: "todo",
    items: entries.map((e) => ({
      text: e.content,
      completed: e.status === "completed",
      status: e.status === "completed" || e.status === "in_progress" ? e.status : "pending",
    })),
  };
}

export type TurnEndEvent = "turn_completed" | "turn_canceled" | "turn_failed";

export function turnEndEvent(reason: unknown): TurnEndEvent {
  const r = String(reason ?? "");
  if (r.includes("cancel")) return "turn_canceled";
  if (r.includes("error") || r.includes("fail") || r.includes("refus")) return "turn_failed";
  return "turn_completed";
}

// ---------------------------------------------------------------- git

export interface DiffHunk {
  oldStart: number;
  oldCount: number;
  newStart: number;
  newCount: number;
  lines: { type: "add" | "remove" | "context" | "header"; content: string }[];
}

/** Parse the hunks of one file's unified diff. */
export function parseHunks(patch: string): DiffHunk[] {
  const hunks: DiffHunk[] = [];
  let cur: DiffHunk | null = null;
  for (const line of patch.split("\n")) {
    const m = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/.exec(line);
    if (m) {
      cur = {
        oldStart: Number(m[1]),
        oldCount: m[2] === undefined ? 1 : Number(m[2]),
        newStart: Number(m[3]),
        newCount: m[4] === undefined ? 1 : Number(m[4]),
        lines: [{ type: "header", content: line }],
      };
      hunks.push(cur);
      continue;
    }
    if (!cur) continue;
    if (line.startsWith("+")) cur.lines.push({ type: "add", content: line.slice(1) });
    else if (line.startsWith("-")) cur.lines.push({ type: "remove", content: line.slice(1) });
    else if (line.startsWith(" ")) cur.lines.push({ type: "context", content: line.slice(1) });
  }
  return hunks;
}

/** What the app asks to compare; mirrors the old client's observeDiff input. */
export interface DiffCompare {
  base: { kind: string; rev?: string };
  head: { kind: string; rev?: string };
  mergeBase?: boolean;
}

/**
 * `git.diff` params for one comparison. A diff that ends at the working tree
 * lists untracked files too.
 * - uncommitted (HEAD vs worktree): no base.
 * - base (merge-base..HEAD): `base...HEAD`, committed changes only.
 * - all (base vs worktree): `base`, from the merge-base when asked.
 */
export function diffParams(compare: DiffCompare): {
  base?: string;
  staged?: true;
  merge_base?: true;
} {
  if (compare.head.kind === "index") return { staged: true };
  const rev = compare.base.kind === "rev" ? compare.base.rev : undefined;
  if (compare.head.kind === "rev") {
    const head = compare.head.rev || "HEAD";
    if (!rev) return { base: head };
    return { base: compare.mergeBase ? `${rev}...${head}` : `${rev}..${head}` };
  }
  if (!rev || rev === "HEAD") return {};
  return compare.mergeBase ? { base: rev, merge_base: true } : { base: rev };
}

export function toParsedDiffFile(f: GitDiffFile) {
  return {
    path: f.path,
    ...(f.old_path ? { oldPath: f.old_path } : {}),
    isNew: f.status === "added" || f.status === "untracked",
    isDeleted: f.status === "deleted",
    additions: f.additions,
    deletions: f.deletions,
    hunks: f.binary ? [] : parseHunks(f.patch),
    status: f.binary ? ("binary" as const) : ("ok" as const),
  };
}

type CheckoutStatusPayload = CheckoutStatusResponse["payload"];

// The old payload ties "Paseo-owned worktree" to having a main checkout and a base branch.
function worktreeOwnership(
  status: GitStatus,
  ws: Workspace | undefined,
  project: Project | undefined,
) {
  const upstreamBranch = status.upstream?.replace(/^[^/]+\//, "") ?? null;
  if (ws?.kind === "worktree" && project) {
    return {
      isPaseoOwnedWorktree: true as const,
      mainRepoRoot: project.path,
      baseRef: ws.base ?? status.base?.ref ?? upstreamBranch ?? "main",
    };
  }
  return {
    isPaseoOwnedWorktree: false as const,
    mainRepoRoot: project?.path ?? null,
    baseRef: status.base?.ref ?? upstreamBranch,
  };
}

function upstreamState(gone: boolean, tracked: boolean): "gone" | "tracked" | "none" {
  if (gone) return "gone";
  return tracked ? "tracked" : "none";
}

function aheadBehind(
  status: GitStatus,
  tracked: boolean,
): { ahead: number; behind: number } | null {
  if (status.base) return { ahead: status.base.ahead, behind: status.base.behind };
  return tracked ? { ahead: status.ahead, behind: status.behind } : null;
}

export function toCheckoutStatus(
  cwd: string,
  status: GitStatus | null,
  ws: Workspace | undefined,
  project: Project | undefined,
  requestId: string,
): CheckoutStatusPayload {
  if (!status) {
    return {
      cwd,
      error: null,
      requestId,
      isGit: false,
      isPaseoOwnedWorktree: false,
      repoRoot: null,
      currentBranch: null,
      isDirty: null,
      baseRef: null,
      aheadBehind: null,
      aheadOfOrigin: null,
      behindOfOrigin: null,
      hasRemote: false,
      remoteUrl: null,
    };
  }
  const gone = status.upstream_gone === true;
  const tracked = status.upstream !== undefined && !gone;
  const owned = worktreeOwnership(status, ws, project);
  return {
    cwd,
    error: null,
    requestId,
    isGit: true,
    ...owned,
    repoRoot: ws?.path ?? cwd,
    currentBranch: status.branch ?? null,
    isDirty: status.files.length > 0,
    // The branch "All changes" compares against: the upstream, else a worktree's base branch.
    comparisonBaseRef: status.upstream ?? (owned.isPaseoOwnedWorktree ? owned.baseRef : null),
    upstreamRef: tracked ? `refs/remotes/${status.upstream}` : null,
    upstreamState: upstreamState(gone, tracked),
    // The old payload counts aheadBehind against the base branch and *OfOrigin against the
    // upstream. Without a base, the upstream counts stand in, as before `base` existed.
    aheadBehind: aheadBehind(status, tracked),
    aheadOfOrigin: tracked ? status.ahead : null,
    behindOfOrigin: tracked ? status.behind : null,
    hasRemote: status.upstream !== undefined,
    remoteUrl: null,
  };
}

/**
 * The old `getDaemonConfig` shape for a Rust host. `providers` is every `provider.list` entry
 * (the Rust daemon has no per-provider switch, so each is enabled); the rest describe what the
 * Rust daemon does: MCP tools always go to agents; there is no relay, browser tools, plugins,
 * usage (unless the host advertises the `usage` capability), terminal agent hooks (unless it
 * advertises `terminal_agent_hooks`, set by `[terminals] agent_hooks` in its `config.toml`, which
 * the app cannot change) or auto-archive; and workspace names come from Groq
 * (`workspace.autoname`), not from agent providers, so `metadataGeneration` lists none. Keys the
 * Rust daemon keeps in `config.toml` without reporting them (`resume_on_startup`,
 * `idle_stop_secs`) are left out, so the app shows its defaults.
 */
export function toDaemonConfig(
  providers: ProviderInfo[],
  host: { usage: boolean; terminalAgentHooks?: boolean } = { usage: false },
): MutableDaemonConfig {
  // Without `terminalProfiles` the app offers every built-in profile, installed or not. Offer
  // the ones whose provider this host reports available (ids match: claude, codex, opencode, pi).
  const available = new Set(providers.filter((p) => p.available).map((p) => p.id));
  return {
    terminalProfiles: DEFAULT_TERMINAL_PROFILES.filter((p) => available.has(p.id)).map((p) => ({
      id: p.id,
      name: p.name,
      command: p.command,
      args: p.args ? [...p.args] : undefined,
      icon: p.icon,
    })),
    relay: { enabled: false },
    mcp: { enabled: true, injectIntoAgents: true },
    usage: { enabled: host.usage },
    browserTools: { enabled: false },
    providers: Object.fromEntries(providers.map((p) => [p.id, { enabled: true }])),
    metadataGeneration: { providers: [] },
    autoArchiveAfterMerge: false,
    enableTerminalAgentHooks: host.terminalAgentHooks === true,
    appendSystemPrompt: "",
    pluginsEnabled: false,
  };
}

/** Rename every object key from snake_case to camelCase, nested ones too; values stay. */
function deepCamelKeys(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(deepCamelKeys);
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(
    Object.entries(value).map(([key, inner]) => [
      key.replace(/_([a-z0-9])/g, (_m, c: string) => c.toUpperCase()),
      deepCamelKeys(inner),
    ]),
  );
}

/**
 * A `usage.list` / `usage.report` entry as the old `UsageReportEntry`. The wire entry has the
 * same fields in snake_case (PLUGINS-SPEC.md), and no field holds keys of its own, so renaming
 * every key maps it one to one.
 */
export function toUsageReportEntry(entry: UsageReportWire): UsageReportEntry {
  return deepCamelKeys(entry) as UsageReportEntry;
}

/**
 * A `plugin.list` entry as the old Settings → Plugins row. Rust plugins have no install path,
 * source or media, so `path` is empty; `stopped` (or disabled) reads as `disabled`.
 */
export function toPluginListItem(plugin: PluginInfo): PluginListItem {
  let status: PluginListItem["status"] = "running";
  if (!plugin.enabled || plugin.status === "stopped") status = "disabled";
  else if (plugin.status === "failed") status = "failed";
  return {
    id: plugin.id,
    name: plugin.name,
    path: "",
    enabled: plugin.enabled,
    status,
    ...(plugin.error !== undefined ? { error: plugin.error } : {}),
  };
}
