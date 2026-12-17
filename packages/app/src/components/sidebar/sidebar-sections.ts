import { isGroupMarked } from "@/projects/group-aliases";
import type { WorkspaceOrigin } from "@/stores/session-store";
import { isSidebarWorkspaceBusy } from "@/utils/sidebar-agent-state";
import type {
  SidebarProjectEntry,
  SidebarStateBucket,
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
  statusBucket: SidebarStateBucket;
  /** Latest activity; on Rust hosts the newest agent update. */
  statusEnteredAt: Date | null;
}

/**
 * The id of the agent that made the workspace, from `<host id>/<agent id>`; null when no agent did.
 */
export function originAgentId(origin: WorkspaceOrigin | null | undefined): string | null {
  if (origin?.kind !== "agent" || !origin.sourceId) return null;
  const agentId = origin.sourceId.slice(origin.sourceId.lastIndexOf("/") + 1);
  return agentId.length > 0 ? agentId : null;
}

export interface SidebarSectionsInput {
  projects: readonly SidebarProjectEntry[];
  entriesByKey: ReadonlyMap<string, SidebarSectionEntry>;
  projectFavorites?: readonly string[];
  localActivityAtByKey: Readonly<Record<string, number>>;
  now: number;
  recentWindowMs: number | null;
  retainedRecentWorkspaceKey?: string | null;
}

export function splitSidebarSections(input: SidebarSectionsInput) {
  const starred = new Set(input.projectFavorites);
  const favorites: SidebarProjectEntry[] = [];
  const recent: SidebarProjectEntry[] = [];
  const projects: SidebarProjectEntry[] = [];
  const ranks = new Map<SidebarProjectEntry, number>();
  let nextChangeAt: number | null = null;
  for (const project of input.projects) {
    if (isGroupMarked(starred, project.aliases)) {
      favorites.push(project);
      continue;
    }
    if (input.recentWindowMs === null) {
      projects.push(project);
      continue;
    }
    let latest = -Infinity;
    let retained = false;

    for (const row of project.workspaces) {
      const key = row.workspaceKey;
      const entry = input.entriesByKey.get(key);
      if (!entry) continue;

      const rank = isSidebarWorkspaceBusy(entry.statusBucket)
        ? Infinity
        : Math.max(
            entry.statusEnteredAt?.getTime() ?? -Infinity,
            input.localActivityAtByKey[key] ?? -Infinity,
          );
      latest = Math.max(latest, rank);
      retained ||= key === input.retainedRecentWorkspaceKey;
    }
    if (retained || latest + input.recentWindowMs >= input.now) {
      recent.push(project);
      ranks.set(project, latest);
      const expiry = latest + input.recentWindowMs;
      if (Number.isFinite(expiry) && expiry >= input.now)
        nextChangeAt = Math.min(nextChangeAt ?? Infinity, expiry);
    } else {
      projects.push(project);
    }
  }
  const newestFirst = (a: SidebarProjectEntry, b: SidebarProjectEntry) =>
    ranks.get(b)! - ranks.get(a)!;
  favorites.sort((a, b) => a.projectName.localeCompare(b.projectName));
  recent.sort(newestFirst);
  return { favorites, recent, projects, nextChangeAt };
}
