import { isGroupMarked, setGroupMarked } from "@/projects/group-aliases";
import type { WorkspaceDescriptor, WorkspaceOrigin } from "@/stores/session-store";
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
  /** Starred on a Rust host (`workspace.update`), so every device shows it in Favorites. */
  favorite?: boolean;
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
  /** Hosts whose daemon stores `favorite`; the rest keep the device-local `projectFavorites`. */
  isRustHost?: IsRustHost;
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
    if (isFavoriteProject(project, input.entriesByKey, starred, input.isRustHost)) {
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

export type IsRustHost = (serverId: string) => boolean;

const NO_RUST_HOSTS: IsRustHost = () => false;

function projectServerIds(project: SidebarProjectEntry): Set<string> {
  return new Set([
    ...project.hosts.map((host) => host.serverId),
    ...project.workspaces.map((row) => row.serverId),
  ]);
}

/** The project has a placement on a host that keeps the device-local star (a TypeScript host). */
function hasLocalStarHost(project: SidebarProjectEntry, isRustHost: IsRustHost): boolean {
  return [...projectServerIds(project)].some((serverId) => !isRustHost(serverId));
}

/**
 * A project is a favorite when any of its workspaces, on any host, is starred on its daemon, or
 * when it has a TypeScript-host placement and this device starred it (docs/rs-accounts.md).
 */
export function isFavoriteProject(
  project: SidebarProjectEntry,
  entriesByKey: ReadonlyMap<string, Pick<SidebarSectionEntry, "favorite">>,
  localFavorites: ReadonlySet<string>,
  isRustHost: IsRustHost = NO_RUST_HOSTS,
): boolean {
  if (project.workspaces.some((row) => entriesByKey.get(row.workspaceKey)?.favorite === true)) {
    return true;
  }
  return hasLocalStarHost(project, isRustHost) && isGroupMarked(localFavorites, project.aliases);
}

export interface FavoriteCandidate {
  favorite?: boolean;
  workspaceKind: WorkspaceDescriptor["workspaceKind"];
  createdAt: Date | null;
}

export interface FavoriteWrite {
  serverId: string;
  workspaceId: string;
  favorite: boolean;
}

interface FavoritePlanInput {
  project: SidebarProjectEntry;
  entriesByKey: ReadonlyMap<string, FavoriteCandidate>;
  projectFavorites: readonly string[];
  isRustHost: IsRustHost;
}

/**
 * The workspace that carries a new star on each Rust host that has the project: its main checkout,
 * else its newest workspace. A host where the project is already starred gets no write.
 */
function starWrites(input: FavoritePlanInput, onlyServerId?: string): FavoriteWrite[] {
  const byHost = new Map<string, { workspaceId: string; entry: FavoriteCandidate }[]>();
  for (const row of input.project.workspaces) {
    if (onlyServerId !== undefined && row.serverId !== onlyServerId) continue;
    if (!input.isRustHost(row.serverId)) continue;
    const entry = input.entriesByKey.get(row.workspaceKey);
    if (!entry) continue;
    byHost.set(row.serverId, [
      ...(byHost.get(row.serverId) ?? []),
      { workspaceId: row.workspaceId, entry },
    ]);
  }
  const writes: FavoriteWrite[] = [];
  for (const [serverId, rows] of byHost) {
    if (rows.some((row) => row.entry.favorite === true)) continue;
    const rank = (row: (typeof rows)[number]) => [
      row.entry.workspaceKind === "worktree" ? 0 : 1,
      row.entry.createdAt?.getTime() ?? -Infinity,
    ];
    const [target] = [...rows].sort((a, b) => {
      const [aMain, aAt] = rank(a);
      const [bMain, bAt] = rank(b);
      return bMain - aMain || bAt - aAt;
    });
    if (target) writes.push({ serverId, workspaceId: target.workspaceId, favorite: true });
  }
  return writes;
}

/**
 * Starring writes `favorite` to one workspace per Rust host and keeps the local star when the
 * project has a TypeScript-host placement. Unstarring clears every starred workspace on every host
 * and the local star.
 */
export function planProjectFavoriteToggle(input: FavoritePlanInput): {
  favorite: boolean;
  writes: FavoriteWrite[];
  projectFavorites: string[];
} {
  const local = new Set(input.projectFavorites);
  const { project } = input;
  if (isFavoriteProject(project, input.entriesByKey, local, input.isRustHost)) {
    const writes = project.workspaces.flatMap((row) =>
      input.isRustHost(row.serverId) && input.entriesByKey.get(row.workspaceKey)?.favorite
        ? [{ serverId: row.serverId, workspaceId: row.workspaceId, favorite: false }]
        : [],
    );
    return {
      favorite: false,
      writes,
      projectFavorites: [...setGroupMarked(local, project.aliases, false)],
    };
  }
  return {
    favorite: true,
    writes: starWrites(input),
    projectFavorites: hasLocalStarHost(project, input.isRustHost)
      ? [...setGroupMarked(local, project.aliases, true)]
      : [...local],
  };
}

/**
 * The one-time move of this device's stars to a Rust host: each locally starred project with
 * workspaces on `serverId` is starred there. `dropped` are the aliases of projects that live only
 * on Rust hosts, which the local list no longer needs.
 */
export function planFavoritesImport(input: {
  serverId: string;
  projects: readonly SidebarProjectEntry[];
  entriesByKey: ReadonlyMap<string, FavoriteCandidate>;
  projectFavorites: readonly string[];
  isRustHost: IsRustHost;
}): { writes: FavoriteWrite[]; dropped: string[] } {
  const local = new Set(input.projectFavorites);
  const writes: FavoriteWrite[] = [];
  const dropped: string[] = [];
  if (!input.isRustHost(input.serverId)) return { writes, dropped };
  for (const project of input.projects) {
    if (!isGroupMarked(local, project.aliases)) continue;
    if (!project.workspaces.some((row) => row.serverId === input.serverId)) continue;
    writes.push(...starWrites({ ...input, project }, input.serverId));
    if (!hasLocalStarHost(project, input.isRustHost)) {
      dropped.push(...project.aliases.filter((alias) => local.has(alias)));
    }
  }
  return { writes, dropped };
}
