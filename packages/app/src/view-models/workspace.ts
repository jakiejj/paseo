// Workspaces and projects as the app shows them, mapped from the Rust daemon's wire shapes (D10
// stage 2). The TypeScript daemon's path still builds the same descriptors from its payloads
// (stores/session-store.ts normalize*Descriptor).

import {
  getWorkspaceStateBucketPriority,
  workspaceAgentContribution,
} from "@getpaseo/protocol/agent-state-bucket";
import { attentionByAgent } from "./attention";
import type { ProjectDescriptor, WorkspaceDescriptor } from "@/stores/session-store";
import type {
  WireAgent,
  WireAttention,
  WireHeartbeatCount,
  WireProject,
  WireSetupSummary,
  WireTerminal,
  WireWorkspace,
} from "@/subscriptions/wire";
import { agentStatus, agentWaitingOn, workspacePlacement } from "./agent";
import { isAddedWorkspace, isVcsProject, isVcsWorkspace, workspaceBookmark } from "./workspace-vcs";

export type WorkspaceStatus = WorkspaceDescriptor["status"];
type SetupStatus = NonNullable<WorkspaceDescriptor["setupStatus"]>;

/** The tab to open is independent of the aggregate workspace status. */
export type WorkspaceTab =
  | { kind: "agent"; id: string; status: WorkspaceStatus; activityAt: number }
  | { kind: "terminal"; id: string; status: WorkspaceStatus; activityAt: number };

function agentTabStatus(agent: WireAgent): WorkspaceStatus {
  if (agent.status === "blocked") return "needs_input";
  if (agent.status === "error") return "failed";
  if (agent.status === "running" || agent.status === "starting") return "running";
  return "done";
}

function terminalTabStatus(terminal: WireTerminal): WorkspaceStatus {
  if (terminal.activity === "needs_input") return "needs_input";
  if (terminal.activity === "running") return "running";
  return "done";
}

/**
 * Land on a tab that needs input first. Within each priority, use the last turn for an
 * agent and creation time for a terminal. Ties keep the earlier tab.
 */
export function workspaceLandingTab(
  agents: readonly WireAgent[],
  terminals: readonly WireTerminal[],
  attention: readonly WireAttention[],
): WorkspaceTab | null {
  const pending = new Set(
    attention.filter((item) => item.kind === "permission_pending").map((item) => item.target),
  );
  let best: WorkspaceTab | null = null;
  const consider = (tab: WorkspaceTab) => {
    const priority = Number(tab.status === "needs_input");
    const bestPriority = Number(best?.status === "needs_input");
    if (
      !best ||
      priority > bestPriority ||
      (priority === bestPriority && tab.activityAt > best.activityAt)
    ) {
      best = tab;
    }
  };
  for (const agent of agents) {
    if (agent.archived) continue;
    consider({
      kind: "agent",
      id: agent.id,
      status: pending.has(agent.id) ? "needs_input" : agentTabStatus(agent),
      activityAt: agent.last_turn_at ?? agent.created_at,
    });
  }
  for (const terminal of terminals) {
    consider({
      kind: "terminal",
      id: terminal.id,
      status: terminalTabStatus(terminal),
      activityAt: terminal.created_at,
    });
  }
  return best;
}

/** As in the TS daemon, the highest-priority contribution wins across the workspace. */
export function workspaceStatus(
  agents: readonly WireAgent[],
  attention: readonly WireAttention[],
  terminals: readonly WireTerminal[],
): WorkspaceStatus {
  const active = new Set(agents.filter((agent) => !agent.archived).map((agent) => agent.id));
  const unread = attentionByAgent(attention);
  const pending = new Set(
    attention.filter((item) => item.kind === "permission_pending").map((item) => item.target),
  );
  let status: WorkspaceStatus = attention.some((item) => item.kind === "terminal_waiting")
    ? "attention"
    : "done";
  function consider(bucket: WorkspaceStatus | null) {
    if (
      bucket &&
      getWorkspaceStateBucketPriority(bucket) < getWorkspaceStateBucketPriority(status)
    ) {
      status = bucket;
    }
  }
  for (const agent of agents) {
    if (agent.archived) continue;
    // The directory groups agents by workspace. A missing or archived parent leaves a root.
    const parentId = agent.parent?.slice(agent.parent.lastIndexOf("/") + 1);
    const reason = unread.get(agent.id)?.reason;
    consider(
      workspaceAgentContribution(
        {
          status: agent.status === "starting" ? "running" : agentStatus(agent.status),
          pendingPermissionCount: agent.status === "blocked" || pending.has(agent.id) ? 1 : 0,
          waitingOn: agentWaitingOn(agent),
          requiresAttention: reason != null,
          attentionReason: reason,
        },
        !parentId || !active.has(parentId),
      ),
    );
  }
  for (const terminal of terminals) consider(terminalTabStatus(terminal));
  return status;
}

/** The app's setup words: `succeeded` is `completed`. */
export function setupStatus(state: WireSetupSummary["status"]): SetupStatus {
  if (state === "succeeded") return "completed";
  if (state === "failed") return "failed";
  return "running";
}

/** `host/owner/repo` as a URL the forge helpers parse. */
export function projectRemoteUrl(project: WireProject | undefined): string | null {
  return project?.remote ? `https://${project.remote}` : null;
}

function baseName(path: string): string {
  const parts = path.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? path;
}

function workspaceKind(worktree: boolean, isGit: boolean): WorkspaceDescriptor["workspaceKind"] {
  if (worktree) return "worktree";
  return isGit ? "local_checkout" : "directory";
}

/**
 * Groups one repository's projects across hosts in the sidebar: its root commit, which clones and
 * forks share even when their remotes differ, else the daemon's remote-derived `key`, else the
 * host-local project id (no grouping). Hosts that predate `root_commit` group by `key` only.
 */
export function projectGroupKey(project: WireProject): string {
  if (project.root_commit) return `root:${project.root_commit}`;
  return project.key ?? project.id;
}

/** A project row; `projectKey` is its {@link projectGroupKey}. */
export function toProjectDescriptor(project: WireProject): ProjectDescriptor {
  return {
    projectId: project.id,
    projectKey: projectGroupKey(project),
    projectDisplayName: project.name || baseName(project.path),
    projectCustomName: project.custom_name ?? null,
    projectRootPath: project.path,
    projectKind: isVcsProject(project) ? "git" : "directory",
    remote: project.remote ?? null,
    projectRepoKey: project.key ?? null,
    projectRootCommit: project.root_commit ?? null,
    projectRemotes: project.remotes,
  };
}

export interface WorkspaceViewContext {
  project: WireProject | undefined;
  /** The workspace's agents that are not archived. */
  agents: readonly WireAgent[];
  attention: readonly WireAttention[];
  terminals: readonly WireTerminal[];
  setup: WireSetupSummary | undefined;
  heartbeats?: ReadonlyMap<string, number>;
}

/**
 * The newest turn one of the workspace's live agents ran: a prompt sent, or a turn started or
 * ended. Null when none has, so renames, model and mode switches and favorites never make a
 * workspace recent (`updated_at` moves on all of those).
 */
function lastUserMessageAt(agents: readonly WireAgent[]): number | null {
  let latest: number | null = null;
  for (const agent of agents) {
    const at = agent.last_user_message_at;
    if (at != null && (latest === null || at > latest)) latest = at;
  }
  return latest;
}

function lastTurnAt(agents: readonly WireAgent[]): number | null {
  let latest: number | null = null;
  for (const agent of agents) {
    const at = agent.last_turn_at;
    if (at != null && (latest === null || at > latest)) latest = at;
  }
  return latest;
}

function workspaceProjectFields(
  workspace: WireWorkspace,
  project: WireProject | undefined,
  isGit: boolean,
) {
  const projectPath = project?.path ?? workspace.path;
  const kind: "git" | "directory" = isGit ? "git" : "directory";
  return {
    projectId: workspace.project_id || null,
    projectDisplayName: workspace.project_id ? project?.name || baseName(projectPath) : null,
    projectCustomName: project?.custom_name ?? null,
    projectCustomIconRevision: null,
    projectRootPath: workspace.project_id ? projectPath : null,
    projectKind: workspace.project_id ? kind : null,
  } as const;
}

export function toWorkspaceDescriptor(
  workspace: WireWorkspace,
  ctx: WorkspaceViewContext,
): WorkspaceDescriptor {
  const { project } = ctx;
  const isGit = isVcsWorkspace(workspace, project);
  const worktree = isAddedWorkspace(workspace);
  // Recent dates a workspace by its newest agent turn only. Opening it writes `last_opened_at`, and
  // an open must not reorder the sidebar, the same as TypeScript's sort key.
  const activityAt = lastTurnAt(ctx.agents) ?? -Infinity;
  const promptAt = lastUserMessageAt(ctx.agents);
  const landingTab = workspaceLandingTab(ctx.agents, ctx.terminals, ctx.attention);
  return {
    id: workspace.id,
    ...workspaceProjectFields(workspace, project, isGit),
    workspaceDirectory: workspace.path,
    ...(worktree ? { worktreeSlug: baseName(workspace.path) } : {}),
    // Shows the setup tab; null hides it.
    setupStatus: ctx.setup ? setupStatus(ctx.setup.status) : null,
    workspaceKind: workspaceKind(worktree, isGit),
    background: workspace.background === true,
    hidden: workspace.hidden === true,
    name: workspace.title || workspaceBookmark(workspace) || baseName(workspace.path),
    title: workspace.title || null,
    pinnedAt: null,
    labels: [],
    ...(ctx.heartbeats
      ? {
          heartbeatCount: ctx.agents.reduce(
            (sum, agent) => sum + (ctx.heartbeats?.get(agent.id) ?? 0),
            0,
          ),
        }
      : {}),
    waitingOn: ctx.agents.reduce((sum, agent) => sum + agentWaitingOn(agent), 0),
    status: workspaceStatus(ctx.agents, ctx.attention, ctx.terminals),
    // A workspace pick opens this tab when it needs input or the workspace has no remembered focus.
    latestTab: landingTab,
    // The sidebar's Recent section reads this as the last agent activity: the newest turn, or null
    // when none has happened.
    statusEnteredAt: Number.isFinite(activityAt) ? new Date(activityAt) : null,
    archivingAt: null,
    diffStat: null,
    createdAt: new Date(workspace.created_at),
    // The "last prompt" sort reads this; a workspace no one has prompted has none.
    lastUserMessageAt: promptAt === null ? null : new Date(promptAt),
    // Scripts arrive as `script_status` updates; the replica keeps the row's current list.
    scripts: [],
    gitRuntime: isGit
      ? {
          currentBranch: workspaceBookmark(workspace),
          remoteUrl: projectRemoteUrl(project),
        }
      : null,
    githubRuntime: null,
    project: workspacePlacement(workspace, project) ?? undefined,
    autoArchiveOnMerge: workspace.auto_archive_on_merge ?? false,
    favorite: workspace.favorite === true,
    ...(workspace.origin
      ? { origin: { kind: workspace.origin.kind, sourceId: workspace.origin.source_id ?? null } }
      : {}),
  };
}

export interface WorkspaceTopics {
  workspaces: Iterable<WireWorkspace>;
  projects: Iterable<WireProject>;
  agents: Iterable<WireAgent>;
  attention: Iterable<WireAttention>;
  terminals: Iterable<WireTerminal>;
  setups: ReadonlyMap<string, WireSetupSummary>;
  heartbeats?: Iterable<WireHeartbeatCount>;
}

export interface WorkspaceDirectoryView {
  workspaces: Map<string, WorkspaceDescriptor>;
  projects: Map<string, ProjectDescriptor>;
}

function groupBy<T>(items: Iterable<T>, key: (item: T) => string): Map<string, T[]> {
  const groups = new Map<string, T[]>();
  for (const item of items) {
    const k = key(item);
    const group = groups.get(k);
    if (group) group.push(item);
    else groups.set(k, [item]);
  }
  return groups;
}

const NONE: readonly never[] = [];

/** Every workspace that is not archived, and every project, keyed as the session store keys them. */
export function toWorkspaceDirectory(topics: WorkspaceTopics): WorkspaceDirectoryView {
  const projects = new Map<string, WireProject>();
  for (const project of topics.projects) projects.set(project.id, project);
  // Background agents report to their creator: as TS, they never move a workspace's status,
  // prompt time or landing tab.
  const agents = groupBy(
    Array.from(topics.agents).filter((a) => !a.archived && !a.background),
    (a) => a.workspace_id,
  );
  const heartbeats = topics.heartbeats
    ? new Map(Array.from(topics.heartbeats, ({ id, count }) => [id, count] as const))
    : undefined;
  const attention = groupBy(topics.attention, (a) => a.workspace_id);
  const terminals = groupBy(topics.terminals, (t) => t.workspace_id);

  const workspaces = new Map<string, WorkspaceDescriptor>();
  for (const workspace of topics.workspaces) {
    if (workspace.archived) continue;
    workspaces.set(
      workspace.id,
      toWorkspaceDescriptor(workspace, {
        project: projects.get(workspace.project_id),
        agents: agents.get(workspace.id) ?? NONE,
        attention: attention.get(workspace.id) ?? NONE,
        terminals: terminals.get(workspace.id) ?? NONE,
        setup: topics.setups.get(workspace.id),
        heartbeats,
      }),
    );
  }
  const projectRows = new Map<string, ProjectDescriptor>();
  for (const project of projects.values()) {
    projectRows.set(project.id, toProjectDescriptor(project));
  }
  return { workspaces, projects: projectRows };
}
