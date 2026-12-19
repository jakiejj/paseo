import type { SidebarProjectEntry } from "@/hooks/use-sidebar-workspaces-list";
import { createProjectIconTarget, type ProjectIconTarget } from "@/projects/icon-target";
import type { HostRuntimeConnectionStatus } from "@/runtime/host-runtime";

export interface SidebarProjectHostTarget {
  serverId: string;
  projectId: string;
  iconWorkingDir: string;
  customIconRevision?: string | null;
  iconRevision?: string;
}

// FORK(sidebar-new-workspace-targets): why a project cannot take a new workspace; the header
// shows the reason on its disabled action.
export type SidebarNewWorkspaceBlockReason = "needs_jj";

const EMPTY_MULTIPLICITY_MAP: ReadonlyMap<string, boolean> = new Map();
function hostTarget(input: {
  serverId: string;
  projectId: string;
  iconWorkingDir: string;
  customIconRevision?: string | null;
  iconRevision?: string;
}): SidebarProjectHostTarget | null {
  const iconWorkingDir = input.iconWorkingDir.trim();
  if (!input.serverId || !iconWorkingDir) {
    return null;
  }
  return {
    serverId: input.serverId,
    projectId: input.projectId,
    iconWorkingDir,
    customIconRevision: input.customIconRevision,
    iconRevision: input.iconRevision,
  };
}

export function resolveSidebarProjectIconTarget(
  project: SidebarProjectEntry,
): SidebarProjectHostTarget | null {
  for (const host of project.hosts) {
    const target = hostTarget(host);
    if (target) {
      return target;
    }
  }
  return null;
}

export type SidebarProjectIconTarget = ProjectIconTarget;

export function resolveSidebarProjectIconTargets(
  projects: readonly SidebarProjectEntry[],
): SidebarProjectIconTarget[] {
  return projects.flatMap((project) => {
    const target = resolveSidebarProjectIconTarget(project);
    const iconTarget = target
      ? createProjectIconTarget({ projectViewKey: project.viewKey, placement: target })
      : null;
    return iconTarget ? [iconTarget] : [];
  });
}

export function resolveSidebarProjectLocalPath(
  project: SidebarProjectEntry,
  localServerId: string | null,
): string {
  if (!localServerId) return "";
  return project.hosts.find((host) => host.serverId === localServerId)?.iconWorkingDir.trim() ?? "";
}

// A project can host a brand-new workspace on a host when that host can create a
// git worktree (git projects) OR the host supports running multiple independent
// workspaces per directory (`workspaceMultiplicity`), which is what lets non-git
// directories add a second workspace. Mirrors the gate used by the global "New
// workspace" affordances (use-global-new-workspace-action.ts and left-sidebar's
// SidebarNewWorkspaceHeaderRow): `canCreateWorktree || supportsMultiplicity`.
export function resolveCapableProjectHosts(
  project: SidebarProjectEntry,
  supportsMultiplicityByServerId: ReadonlyMap<string, boolean> = EMPTY_MULTIPLICITY_MAP,
): SidebarProjectHostTarget[] {
  const hosts: SidebarProjectHostTarget[] = [];
  for (const host of project.hosts) {
    if (
      host.worktreeSupport === "unsupported" &&
      !supportsMultiplicityByServerId.get(host.serverId)
    ) {
      continue;
    }
    const target = hostTarget(host);
    if (target) {
      hosts.push(target);
    }
  }
  return hosts;
}

export function resolveProjectCreateHost(
  target: {
    connectedHosts: readonly SidebarProjectHostTarget[];
    fallbackHost: SidebarProjectHostTarget;
  },
  activeServerId: string | null | undefined,
): SidebarProjectHostTarget {
  if (activeServerId) {
    const match = target.connectedHosts.find((host) => host.serverId === activeServerId);
    if (match) return match;
  }
  return target.fallbackHost;
}

// FORK(sidebar-new-workspace-targets): the + of a project with several placements lists each one.
/** Targets with the preferred host's first. */
export function orderNewWorkspaceTargets(
  targets: readonly SidebarProjectHostTarget[],
  preferredServerId: string | null | undefined,
): SidebarProjectHostTarget[] {
  const preferred = targets.filter((target) => target.serverId === preferredServerId);
  const others = targets.filter((target) => target.serverId !== preferredServerId);
  return [...preferred, ...others];
}

/** Every placement that can take a new workspace, the preferred host's first. */
export function listNewWorkspaceTargets(
  project: SidebarProjectEntry,
  supportsMultiplicityByServerId: ReadonlyMap<string, boolean>,
  preferredServerId: string | null | undefined,
): SidebarProjectHostTarget[] {
  return orderNewWorkspaceTargets(
    resolveCapableProjectHosts(project, supportsMultiplicityByServerId),
    preferredServerId,
  );
}

// FORK(sidebar-new-workspace-targets): every host here is a directory or a repo without jj, and
// RS creates workspaces only in jj repos.
export function resolveNewWorkspaceBlockReason(
  project: SidebarProjectEntry,
  capableHosts: readonly SidebarProjectHostTarget[],
): SidebarNewWorkspaceBlockReason | undefined {
  return project.hosts.length > 0 && capableHosts.length === 0 ? "needs_jj" : undefined;
}

/**
 * The host the No project '+' opens New workspace on: one that can create a workspace with no
 * project, connected hosts first. Among those, the host you are on, then a host already in the
 * group, then any other. With none connected, a capable host in the group, where the screen says
 * the host is not connected. Null when no host can create one.
 */
export function resolveNoProjectNewWorkspaceServerId(input: {
  activeServerId: string | null;
  groupServerIds: readonly string[];
  serverIds: readonly string[];
  connectionStatusByServerId: ReadonlyMap<string, HostRuntimeConnectionStatus>;
  supportsNoProjectByServerId: ReadonlyMap<string, boolean>;
}): string | null {
  const canCreate = (serverId: string) => input.supportsNoProjectByServerId.get(serverId) === true;
  const isOnline = (serverId: string) =>
    input.connectionStatusByServerId.get(serverId) === "online";
  const preferred = [
    ...(input.activeServerId ? [input.activeServerId] : []),
    ...input.groupServerIds,
    ...input.serverIds,
  ];
  const connected = preferred.find((serverId) => isOnline(serverId) && canCreate(serverId));
  return connected ?? input.groupServerIds.find(canCreate) ?? null;
}
