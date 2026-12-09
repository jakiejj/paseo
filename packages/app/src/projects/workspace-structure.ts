import type { ProjectDescriptor, WorkspaceDescriptor } from "@/stores/session-store";
import { projectDisplayNameFromProjectId } from "@/utils/project-display-name";
import { compareNames, compareText } from "@/utils/collation";
import { claimGroupAliases, groupAliases } from "./group-aliases";
import { pickGroupName } from "./group-name";
import {
  groupProjects,
  placementKey,
  projectRemotes,
  type ProjectGroup,
  type ProjectGroupInput,
} from "./project-groups";

export interface WorkspaceStructureHostPlacement {
  serverId: string;
  projectId: string;
  iconWorkingDir: string;
  worktreeSupport: "supported" | "unsupported" | "unknown";
  customIconRevision?: string | null;
  iconRevision?: string;
}

export interface WorkspaceStructureProject {
  viewKey: string;
  /** Every saved-state key this group owns; see group-aliases.ts. The current `viewKey` is first. */
  aliases: readonly string[];
  projectKey: string | null;
  projectName: string;
  projectKind: WorkspaceDescriptor["projectKind"] | "unknown";
  iconWorkingDir: string;
  hosts: WorkspaceStructureHostPlacement[];
  workspaceKeys: string[];
}

export interface WorkspaceStructure {
  projects: WorkspaceStructureProject[];
}

interface WorkspaceStructureSession {
  serverId: string;
  projects: Iterable<ProjectDescriptor>;
  workspaces: Iterable<WorkspaceDescriptor>;
}

export type WorkspaceSort = "manual" | "created" | "lastPrompt" | "lastTurn";

interface WorkspaceSortItem {
  workspaceName: string;
  workspaceKey: string;
  sortTime: number;
}

interface PlacementEntry extends ProjectGroupInput {
  project: ProjectDescriptor;
}

/** The single app boundary that turns host-local projects into grouped display projects. */
export function buildWorkspaceStructureProjects(input: {
  sessions: WorkspaceStructureSession[];
  workspaceSort?: WorkspaceSort;
}): WorkspaceStructureProject[] {
  const entries = input.sessions.flatMap((session) =>
    Array.from(session.projects, (project) => toPlacementEntry(session.serverId, project)),
  );
  const groups = groupProjects(entries);
  const groupKeyByPlacement = new Map<string, string>();
  for (const group of groups) {
    for (const member of group.members) {
      groupKeyByPlacement.set(placementKey(member), group.key);
    }
  }
  const aliasesByGroup = claimGroupAliases(
    groups.map((group) => ({
      key: group.key,
      aliases: groupAliases({
        key: group.key,
        memberKeys: group.members.flatMap((member) => (member.key ? [member.key] : [])),
        placementKeys: group.members.map(placementKey),
      }),
    })),
  );

  const workspacesByGroup = new Map<string, WorkspaceSortItem[]>();
  for (const session of input.sessions) {
    for (const workspace of session.workspaces) {
      const groupKey = groupKeyByPlacement.get(
        placementKey({ serverId: session.serverId, projectId: workspace.projectId }),
      );
      if (!groupKey) continue;
      const items = workspacesByGroup.get(groupKey) ?? [];
      items.push({
        sortTime: workspaceSortTime(workspace, input.workspaceSort),
        workspaceName: workspace.name,
        workspaceKey: `${session.serverId}:${workspace.id}`,
      });
      workspacesByGroup.set(groupKey, items);
    }
  }

  return groups
    .map((group) =>
      buildGroupProject(
        group,
        aliasesByGroup.get(group.key) ?? [group.key],
        workspacesByGroup.get(group.key) ?? [],
        input,
      ),
    )
    .sort(
      (left, right) =>
        compareNames(left.projectName, right.projectName) ||
        compareText(left.viewKey, right.viewKey),
    );
}

function toPlacementEntry(serverId: string, project: ProjectDescriptor): PlacementEntry {
  const key = project.projectRepoKey ?? null;
  return {
    serverId,
    projectId: project.projectId,
    isRepo: project.projectKind === "git",
    rootCommit: project.projectRootCommit ?? null,
    key,
    remotes: projectRemotes({ key, remotes: project.projectRemotes }),
    project,
  };
}

/** A group keyed by its placement has no shared identity to report. */
function hasSharedIdentity(
  group: ProjectGroup<PlacementEntry>,
  members: readonly PlacementEntry[],
): boolean {
  return group.rootCommit !== null || members.some((member) => member.key !== null);
}

function buildGroupProject(
  group: ProjectGroup<PlacementEntry>,
  aliases: string[],
  workspaces: WorkspaceSortItem[],
  input: { workspaceSort?: WorkspaceSort },
): WorkspaceStructureProject {
  const members = group.members;
  const first = members[0];
  return {
    viewKey: group.key,
    aliases,
    projectKey: hasSharedIdentity(group, members) ? group.key : null,
    projectName: pickGroupName(
      members.map(({ project }) => ({
        displayName:
          project.projectDisplayName || projectDisplayNameFromProjectId(project.projectId),
        customName: project.projectCustomName ?? null,
      })),
    ),
    projectKind: first?.project.projectKind ?? "directory",
    iconWorkingDir: first?.project.projectRootPath ?? "",
    hosts: members.map(({ serverId, project }) => ({
      serverId,
      projectId: project.projectId,
      iconWorkingDir: project.projectRootPath,
      worktreeSupport: project.projectKind === "git" ? "supported" : "unsupported",
      customIconRevision: project.projectCustomIconRevision,
      iconRevision: project.projectIconRevision,
    })),
    workspaceKeys: workspaces
      .sort(input.workspaceSort ? compareWorkspaceTimes : compareWorkspaceStructureItems)
      .map((workspace) => workspace.workspaceKey),
  };
}

export function createProjectViewKey(
  identity:
    | { kind: "equivalence"; projectKey: string }
    | { kind: "placement"; serverId: string; projectId: string },
): string {
  return identity.kind === "equivalence"
    ? identity.projectKey
    : JSON.stringify([identity.serverId, identity.projectId]);
}

function compareWorkspaceStructureItems(left: WorkspaceSortItem, right: WorkspaceSortItem): number {
  return (
    compareNames(left.workspaceName, right.workspaceName) ||
    compareText(left.workspaceKey, right.workspaceKey)
  );
}

export function workspaceSortTime(
  workspace: Pick<WorkspaceDescriptor, "createdAt" | "lastUserMessageAt" | "statusEnteredAt">,
  sort: WorkspaceSort | undefined,
): number {
  if (!sort) return 0;
  if (sort === "lastTurn") {
    return workspace.statusEnteredAt?.getTime() ?? Number.NEGATIVE_INFINITY;
  }
  const time = sort === "lastPrompt" ? workspaceLastPromptSortAt(workspace) : workspace.createdAt;
  return time?.getTime() ?? 0;
}

export function workspaceLastPromptSortAt(
  workspace: Pick<WorkspaceDescriptor, "lastUserMessageAt" | "createdAt">,
): Date | null {
  return workspace.lastUserMessageAt ?? workspace.createdAt;
}

function compareWorkspaceTimes(left: WorkspaceSortItem, right: WorkspaceSortItem): number {
  return right.sortTime - left.sortTime || left.workspaceKey.localeCompare(right.workspaceKey);
}
