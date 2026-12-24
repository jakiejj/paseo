// Translate Rust daemon shapes (wire.ts) into the payloads the app's old
// client returned. Fields the Rust daemon has no notion of get neutral values
// (empty lists, null) so app code that reads them keeps working.

import type {
  AgentMode,
  AgentModelDefinition,
  AgentPermissionRequest,
  AgentSelectOption,
  ProviderSnapshotEntry,
  ToolCallDetail,
} from "@getpaseo/protocol/agent-types";
import {
  getOpenAgentTabLabel,
  PARENT_AGENT_ID_LABEL,
  PARENT_SERVER_ID_LABEL,
} from "@getpaseo/protocol/agent-labels";
import type { HostDirectory } from "@getpaseo/protocol/hosts";
import { DEFAULT_TERMINAL_PROFILES } from "@getpaseo/protocol/terminal-profiles";
import type {
  AgentSnapshotPayload,
  MutableDaemonConfig,
  PluginListItem,
  ProjectPlacementPayload,
  UsageReportEntry,
  WorkspaceDescriptorPayload,
  WorkspaceProjectDescriptorPayload,
} from "@getpaseo/protocol/messages";
import type {
  Agent,
  AgentOption,
  Attention,
  Choice,
  HostInfo,
  PluginInfo,
  Project,
  ProviderAccount,
  ProviderInfo,
  SetupState,
  TimelineItem,
  UsageReportWire,
  Workspace,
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
export function optionControls(options: AgentOption[] | undefined) {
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
    ...(m.icon ? { icon: m.icon } : {}),
    ...(m.color_tier ? { colorTier: m.color_tier } : {}),
    ...(m.is_unattended ? { isUnattended: true } : {}),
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

/**
 * `provider.list` models as the app's model picker entries, thinking levels included. codex-acp's
 * `model[effort]` variants become one model whose thinking options are the efforts, so the app
 * shows a model picker and a thinking picker; `agentModelId` turns the pair back into the id.
 */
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

/**
 * The app's lifecycle labels. The daemon names a parent `<host>/<agent id>` (a bare id is this
 * host); the app keeps the host in its own label and matches the agent id against its agents.
 */
function agentLabels(agent: Agent): Record<string, string> {
  const labels: Record<string, string> = {};
  if (agent.parent) {
    const slash = agent.parent.indexOf("/");
    if (slash < 0) {
      labels[PARENT_AGENT_ID_LABEL] = agent.parent;
    } else {
      labels[PARENT_AGENT_ID_LABEL] = agent.parent.slice(slash + 1);
      labels[PARENT_SERVER_ID_LABEL] = agent.parent.slice(0, slash);
    }
  }
  for (const client of agent.open_tabs ?? []) labels[getOpenAgentTabLabel(client)] = "true";
  return labels;
}

export function toAgentSnapshot(agent: Agent, ctx: AgentContext = {}): AgentSnapshotPayload {
  const caps = new Set(agent.capabilities);
  const promptAt = agent.last_user_message_at ?? ctx.lastUserMessageAt;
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
    lastUserMessageAt: promptAt === undefined ? null : iso(promptAt),
    lastUsage: agent.last_usage,
    sessionMetrics: agent.session_metrics,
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
    labels: agentLabels(agent),
    requiresAttention: reason !== null,
    attentionReason: reason,
    attentionTimestamp: ctx.attention ? iso(ctx.attention.created_at) : null,
    archivedAt: agent.archived ? iso(agent.archived_at ?? agent.updated_at) : null,
    ...(!agent.archived ? { waitingOn: agent.background_tasks ?? 0 } : {}),
    // As TS: the live count, left out for archived agents.
    ...(agent.background_tasks && !agent.archived
      ? { backgroundWork: { count: agent.background_tasks } }
      : {}),
    ...(agent.background ? { background: true } : {}),
    ...(agent.hidden ? { hidden: true } : {}),
  } as AgentSnapshotPayload;
}

// ---------------------------------------------------------------- workspaces

/** A jj repo; without the project, a workspace with a bookmark. */
function inRepo(ws: Workspace, project: Project | undefined): boolean {
  if (project) return project.jj !== undefined;
  return !!ws.local_checkout || !!ws.jj || workspaceBookmark(ws) !== null;
}

/** Where the app showed a branch: the workspace's bookmark. */
function workspaceBookmark(ws: Workspace): string | null {
  return ws.bookmark ?? ws.local_checkout?.branch ?? null;
}

export function toPlacement(
  ws: Workspace,
  project: Project | undefined,
): ProjectPlacementPayload | null {
  if (!ws.project_id) return null;
  const isGit = inRepo(ws, project);
  const projectPath = project?.path ?? ws.path;
  const worktree = ws.kind !== "main";
  const checkout = isGit
    ? {
        cwd: ws.path,
        isGit: true as const,
        currentBranch: workspaceBookmark(ws),
        remoteUrl: null,
        worktreeRoot: ws.path,
        isPaseoOwnedWorktree: worktree && ws.created_by_daemon,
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
  if (ws.kind !== "main") return "worktree" as const;
  return isGit ? ("local_checkout" as const) : ("directory" as const);
}

export type WorkspaceBucket = WorkspaceDescriptorPayload["status"];

function workspaceProjectFields(ws: Workspace, project: Project | undefined, isGit: boolean) {
  const projectPath = project?.path ?? ws.path;
  const kind: "git" | "directory" = isGit ? "git" : "directory";
  return {
    projectId: ws.project_id || null,
    projectCustomName: project?.custom_name ?? null,
    projectDisplayName: ws.project_id ? (project?.name ?? baseName(projectPath)) : null,
    projectRootPath: ws.project_id ? projectPath : null,
    projectKind: ws.project_id ? kind : null,
  } as const;
}

export function toWorkspaceDescriptor(
  ws: Workspace,
  project: Project | undefined,
  status: WorkspaceBucket,
  activityAt: number | null,
  setup: SetupState | null = null,
): WorkspaceDescriptorPayload {
  const isGit = inRepo(ws, project);
  return {
    id: ws.id,
    ...workspaceProjectFields(ws, project, isGit),
    workspaceDirectory: ws.path,
    ...(ws.kind !== "main" ? { worktreeSlug: baseName(ws.path) } : {}),
    ...(ws.background ? { background: true } : {}),
    ...(ws.hidden ? { hidden: true } : {}),
    workspaceKind: workspaceKind(ws, isGit),
    name: ws.title || workspaceBookmark(ws) || baseName(ws.path),
    title: ws.title || null,
    archivingAt: null,
    status,
    // The creation response precedes the first agent. The directory takes over on subscription.
    statusEnteredAt: iso(activityAt ?? ws.created_at),
    lastUserMessageAt: null,
    waitingOn: 0,
    // Shows the setup tab; null hides it.
    setupStatus: setup ? setupStatus(setup) : null,
    activityAt: activityAt !== null ? iso(activityAt) : null,
    createdAt: iso(ws.created_at),
    scripts: [],
    gitRuntime: isGit ? { currentBranch: workspaceBookmark(ws) } : null,
    githubRuntime: null,
    project: toPlacement(ws, project) ?? undefined,
  } as WorkspaceDescriptorPayload;
}

/** The app's setup words: `succeeded` is `completed`. */
function setupStatus(state: SetupState): "running" | "completed" | "failed" {
  if (state === "succeeded") return "completed";
  if (state === "failed") return "failed";
  return "running";
}

/**
 * The app groups projects with one `projectKey` across hosts. The daemon's cross-host `key` when
 * it has one (a network remote), else the host-local project id.
 */
export function projectKey(project: Project): string {
  return project.key ?? project.id;
}

/** A project row. */
export function toProjectDescriptor(project: Project): WorkspaceProjectDescriptorPayload {
  return {
    projectId: project.id,
    projectKey: projectKey(project),
    projectCustomName: project.custom_name ?? null,
    projectDisplayName: project.name || baseName(project.path),
    projectRootPath: project.path,
    projectKind: project.jj !== undefined ? "git" : "directory",
  };
}

function baseName(path: string): string {
  const parts = path.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? path;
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
        // What the member reports about itself; the app shows versionLabel, or formats version and
        // revision with buildVersionLabel for members that predate the label.
        version: h.version ?? null,
        revision: h.revision ?? null,
        versionLabel: h.version_label ?? null,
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

// ---------------------------------------------------------------- config

/**
 * Base host config from provider.list and advertised capabilities. getDaemonConfig adds
 * settings with their own RPCs, including profiles, speech and idle cleanup.
 */
export function toDaemonConfig(
  providers: ProviderInfo[],
  host: { usage: boolean; terminalAgentHooks?: boolean } = { usage: false },
  accounts: ProviderAccount[] = [],
): MutableDaemonConfig {
  const settings = new Map(accounts.map((account) => [account.id, toProviderConfig(account)]));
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
    providers: Object.fromEntries(
      providers.map((p) => [p.id, { enabled: p.enabled ?? true, ...settings.get(p.id) }]),
    ),
    metadataGeneration: { providers: [] },
    autoArchiveAfterMerge: false,
    enableTerminalAgentHooks: host.terminalAgentHooks === true,
    appendSystemPrompt: "",
    pluginsEnabled: false,
  };
}

type InstanceSettings = NonNullable<ProviderSnapshotEntry["instanceSettings"]>;

/** What a provider that cannot be duplicated extends (TS's custom agent commands). */
const CUSTOM_COMMAND_BASE = "acp";

/** The provider an account extends, as the app names it. */
function accountBase(account: ProviderAccount): string | undefined {
  return account.extends ?? (account.can_duplicate ? undefined : CUSTOM_COMMAND_BASE);
}

/**
 * An account's config entry. The app offers Remove for a custom entry that has `extends` here, so
 * one the host cannot remove (it is in `config.toml`) goes without it. Of `env` the host sends
 * only the names.
 */
function toProviderConfig(account: ProviderAccount) {
  const base = account.removable ? account.extends : undefined;
  return {
    label: account.name,
    ...(base ? { extends: base } : {}),
    ...(account.description === undefined ? {} : { description: account.description }),
    ...(account.command ? { command: account.command } : {}),
    ...(account.env.length > 0
      ? { env: Object.fromEntries(account.env.map((name) => [name, ""])) }
      : {}),
    ...(account.settings
      ? { instanceSettings: account.settings.values as InstanceSettings["values"] }
      : {}),
  };
}

/** The snapshot entry fields that come from an account. */
export function toAccountEntry(account: ProviderAccount) {
  const base = accountBase(account);
  const { settings } = account;
  return {
    ...(base ? { extends: base } : {}),
    ...(account.removable ? { source: "custom" as const } : {}),
    ...(account.description === undefined ? {} : { description: account.description }),
    ...(account.sign_in_command ? { signInCommand: account.sign_in_command } : {}),
    ...(settings
      ? {
          instanceSettings: {
            fields: settings.fields.map(({ visible_when, ...field }) => ({
              ...field,
              ...(visible_when ? { visibleWhen: visible_when } : {}),
            })) as InstanceSettings["fields"],
            ...(settings.managed_dir_path ? { managedDirPath: settings.managed_dir_path } : {}),
            values: settings.values as InstanceSettings["values"],
            secretStatus: settings.secret_status,
          },
        }
      : {}),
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
  if (!plugin.enabled) status = "disabled";
  else if (plugin.status === "failed") status = "failed";
  return {
    id: plugin.id,
    name: plugin.name,
    path: "",
    builtin: plugin.builtin,
    enabled: plugin.enabled,
    status,
    nativeStatus: plugin.status,
    ...(plugin.error !== undefined ? { error: plugin.error } : {}),
  };
}
