// The project-mode sidebar on Rust builds: Favorites, then Recent, then From agents, then
// everything else under its project. A workspace takes the first section it qualifies for in the
// order Favorites, From agents, Recent, so an agent-made workspace never shows in Recent. The
// sections are grouped by project, so a row there is found under its project header. Pure, so the
// list and the keyboard shortcuts read the same split.

import { isGroupMarked } from "@/projects/group-aliases";
import type { WorkspaceOrigin } from "@/stores/session-store";
import { isSidebarWorkspaceBusy } from "@/utils/sidebar-agent-state";
import type {
  SidebarProjectEntry,
  SidebarStateBucket,
  SidebarWorkspacePlacement,
} from "@/hooks/sidebar-workspaces-view-model";

export type RecentWindow = "24h" | "3d" | "7d" | "off";

const DAY_MS = 24 * 60 * 60 * 1000;

export const RECENT_WINDOW_OPTIONS: readonly { value: RecentWindow; ms: number | null }[] = [
  { value: "24h", ms: DAY_MS },
  { value: "3d", ms: 3 * DAY_MS },
  { value: "7d", ms: 7 * DAY_MS },
  { value: "off", ms: null },
];

export const DEFAULT_RECENT_WINDOW: RecentWindow = "24h";

/** The window in ms; null turns the Recent section off. */
export function recentWindowMs(value: RecentWindow): number | null {
  const option = RECENT_WINDOW_OPTIONS.find((candidate) => candidate.value === value);
  return option ? option.ms : DAY_MS;
}

export interface SidebarSectionEntry {
  favorite?: boolean;
  /** What made the workspace; kind `agent` puts it in From agents. */
  origin?: Pick<WorkspaceOrigin, "kind"> | null;
  statusBucket: SidebarStateBucket;
  /** Latest activity; on Rust hosts the newest agent update. */
  statusEnteredAt: Date | null;
}

/** Whether another agent made the workspace, which puts it in From agents. */
export function isAgentMadeWorkspace(entry: Pick<SidebarSectionEntry, "origin">): boolean {
  return entry.origin?.kind === "agent";
}

/**
 * The id of the agent that made the workspace, from `<host id>/<agent id>`; null when no agent did.
 */
export function originAgentId(origin: WorkspaceOrigin | null | undefined): string | null {
  if (origin?.kind !== "agent" || !origin.sourceId) return null;
  const agentId = origin.sourceId.slice(origin.sourceId.lastIndexOf("/") + 1);
  return agentId.length > 0 ? agentId : null;
}

/** One project's rows inside a section. Cross-host projects arrive as one group. */
export interface SidebarSectionGroup {
  projectViewKey: string;
  projectAliases: readonly string[];
  projectName: string;
  /** Most recent first; a busy workspace ranks above every idle one. */
  workspaces: SidebarWorkspacePlacement[];
}

export interface SidebarSections {
  /** Starred workspaces by project, projects sorted by name. */
  favorites: SidebarSectionGroup[];
  /** Busy and recently active workspaces by project, projects by their newest workspace. */
  recent: SidebarSectionGroup[];
  /** Workspaces another agent made, busy or not, by project; ordered like Recent. */
  fromAgents: SidebarSectionGroup[];
  /**
   * The projects with their remaining workspaces. A project whose workspaces all moved up keeps
   * its header, which carries the new-workspace action.
   */
  projects: SidebarProjectEntry[];
  /**
   * When the next idle row in Recent passes the window and drops back to its project, epoch ms;
   * null when none will. The sidebar re-splits at that moment.
   */
  nextChangeAt: number | null;
}

export interface SidebarSectionsInput {
  projects: readonly SidebarProjectEntry[];
  entriesByKey: ReadonlyMap<string, SidebarSectionEntry>;
  /** Per-device activity stamps by workspace key, epoch ms. */
  localActivityAtByKey: Readonly<Record<string, number>>;
  /** The clock the window counts back from; the sidebar ticks it each minute. */
  now: number;
  recentWindowMs: number | null;
  /** The selected row can stay in Recent past its cutoff if it was already there. */
  retainedRecentWorkspaceKey?: string | null;
}

/** The later of the host's activity time and this device's stamp; -Infinity when neither. */
function activityAt(workspaceKey: string, input: SidebarSectionsInput): number {
  const hostAt = input.entriesByKey.get(workspaceKey)?.statusEnteredAt?.getTime();
  const localAt = input.localActivityAtByKey[workspaceKey];
  return Math.max(hostAt ?? Number.NEGATIVE_INFINITY, localAt ?? Number.NEGATIVE_INFINITY);
}

/** Busy workspaces rank above every idle one; idle ones by their latest activity. */
function rank(workspace: SidebarWorkspacePlacement, input: SidebarSectionsInput): number {
  const entry = input.entriesByKey.get(workspace.workspaceKey);
  if (isSidebarWorkspaceBusy(entry?.statusBucket)) return Number.POSITIVE_INFINITY;
  return activityAt(workspace.workspaceKey, input);
}

function isRecent(
  workspaceKey: string,
  entry: SidebarSectionEntry,
  input: SidebarSectionsInput,
): boolean {
  if (input.recentWindowMs === null) return false;
  return (
    workspaceKey === input.retainedRecentWorkspaceKey ||
    isSidebarWorkspaceBusy(entry.statusBucket) ||
    input.now - activityAt(workspaceKey, input) <= input.recentWindowMs
  );
}

/**
 * Groups by project in the order the projects came in, with each group's workspaces sorted by
 * rank (stable, so ties keep sidebar order). The caller orders the groups.
 */
function groupByProject(
  workspaces: readonly SidebarWorkspacePlacement[],
  input: SidebarSectionsInput,
  projectNames: ReadonlyMap<string, string>,
): SidebarSectionGroup[] {
  const groups = new Map<string, SidebarSectionGroup>();
  for (const workspace of workspaces) {
    // Sections are built from project groups, so every row here has a project.
    const projectViewKey = workspace.projectViewKey;
    if (projectViewKey === null) continue;
    const group = groups.get(projectViewKey) ?? {
      projectViewKey,
      projectAliases: workspace.projectAliases,
      projectName: projectNames.get(projectViewKey) ?? workspace.projectName ?? projectViewKey,
      workspaces: [],
    };
    group.workspaces.push(workspace);
    groups.set(projectViewKey, group);
  }
  for (const group of groups.values()) {
    group.workspaces.sort((left, right) =>
      compareDescending(rank(left, input), rank(right, input)),
    );
  }
  return [...groups.values()];
}

function compareDescending(a: number, b: number): number {
  if (a === b) return 0;
  return b > a ? 1 : -1;
}

export function splitSidebarSections(input: SidebarSectionsInput): SidebarSections {
  const favorites: SidebarWorkspacePlacement[] = [];
  const fromAgents: SidebarWorkspacePlacement[] = [];
  const recent: SidebarWorkspacePlacement[] = [];
  const projectNames = new Map(
    input.projects.map((project) => [project.viewKey, project.projectName]),
  );
  let nextChangeAt: number | null = null;
  const projects = input.projects.map((project) => {
    const workspaces = project.workspaces.filter((workspace) => {
      const entry = input.entriesByKey.get(workspace.workspaceKey);
      if (!entry) return true;
      if (entry.favorite) {
        favorites.push(workspace);
        return false;
      }
      if (isAgentMadeWorkspace(entry)) {
        fromAgents.push(workspace);
        return false;
      }
      if (isRecent(workspace.workspaceKey, entry, input)) {
        recent.push(workspace);
        if (!isSidebarWorkspaceBusy(entry.statusBucket) && input.recentWindowMs !== null) {
          const leavesAt = activityAt(workspace.workspaceKey, input) + input.recentWindowMs;
          if (leavesAt >= input.now) {
            nextChangeAt = nextChangeAt === null ? leavesAt : Math.min(nextChangeAt, leavesAt);
          }
        }
        return false;
      }
      return true;
    });
    return workspaces.length === project.workspaces.length ? project : { ...project, workspaces };
  });

  const favoriteGroups = groupByProject(favorites, input, projectNames);
  favoriteGroups.sort((left, right) => left.projectName.localeCompare(right.projectName));
  return {
    favorites: favoriteGroups,
    recent: groupByNewestProject(recent, input, projectNames),
    fromAgents: groupByNewestProject(fromAgents, input, projectNames),
    projects,
    nextChangeAt,
  };
}

/** Groups by project, the project with the newest activity first. */
function groupByNewestProject(
  workspaces: readonly SidebarWorkspacePlacement[],
  input: SidebarSectionsInput,
  projectNames: ReadonlyMap<string, string>,
): SidebarSectionGroup[] {
  const groups = groupByProject(workspaces, input, projectNames);
  groups.sort((left, right) => compareDescending(topRank(left, input), topRank(right, input)));
  return groups;
}

function topRank(group: SidebarSectionGroup, input: SidebarSectionsInput): number {
  const first = group.workspaces[0];
  return first ? rank(first, input) : Number.NEGATIVE_INFINITY;
}

/** The rows of a sectioned list, in the order they render. */
export function flattenSectionGroups(
  groups: readonly SidebarSectionGroup[],
): SidebarWorkspacePlacement[] {
  return groups.flatMap((group) => group.workspaces);
}

/**
 * The rows a sectioned list shows: every group's rows except those of a project folded in that
 * section. Keyboard order and the visible-row reader walk this, so folded rows are skipped.
 */
export function unfoldedSectionWorkspaces(
  groups: readonly SidebarSectionGroup[],
  foldedProjectKeys: ReadonlySet<string>,
): SidebarWorkspacePlacement[] {
  return groups.flatMap((group) =>
    isGroupMarked(foldedProjectKeys, group.projectAliases) ? [] : group.workspaces,
  );
}
