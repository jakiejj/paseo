// Favorites and per-project folding for the workspace list. Pure: the sidebar feeds in the
// workspaces it already projects, in its own order, and renders what comes back.

/** Sidebar state buckets (`WorkspaceDescriptor["status"]`); "done" is the only idle one. */
export type FoldBucket = "needs_input" | "failed" | "running" | "attention" | "done";

export interface FoldWorkspace {
  key: string;
  projectKey: string;
  /** Starred by the user; stored on the daemon (`Workspace.favorite`). */
  favorite: boolean;
  bucket: FoldBucket;
  /** Latest activity timestamp in ms, or null when the workspace has none. */
  lastActivityAt: number | null;
}

export interface FoldProject {
  projectKey: string;
  /** Active workspaces, always shown, in input order. Expanded projects append the folded ones. */
  visible: FoldWorkspace[];
  /** Idle workspaces hidden behind "Show N more". Empty when the project is expanded. */
  folded: FoldWorkspace[];
  expanded: boolean;
}

export interface FoldResult {
  favorites: FoldWorkspace[];
  projects: FoldProject[];
}

export interface FoldInput {
  /** Workspaces in the sidebar's order. */
  workspaces: readonly FoldWorkspace[];
  now: number;
  /** The "recent" window in ms; null shows every workspace. */
  recentWindowMs: number | null;
  expandedProjectKeys: ReadonlySet<string>;
}

export type RecentWindow = "24h" | "3d" | "7d" | "always";

const HOUR_MS = 60 * 60 * 1000;
const DAY_MS = 24 * HOUR_MS;

export const RECENT_WINDOW_OPTIONS: readonly { value: RecentWindow; ms: number | null }[] = [
  { value: "24h", ms: DAY_MS },
  { value: "3d", ms: 3 * DAY_MS },
  { value: "7d", ms: 7 * DAY_MS },
  { value: "always", ms: null },
];

export const DEFAULT_RECENT_WINDOW: RecentWindow = "24h";

export function recentWindowMs(value: RecentWindow): number | null {
  return RECENT_WINDOW_OPTIONS.find((option) => option.value === value)?.ms ?? DAY_MS;
}

function isActive(workspace: FoldWorkspace, input: FoldInput): boolean {
  if (workspace.bucket !== "done") return true;
  if (input.recentWindowMs === null) return true;
  return (
    workspace.lastActivityAt !== null &&
    input.now - workspace.lastActivityAt <= input.recentWindowMs
  );
}

export function foldWorkspaceList(input: FoldInput): FoldResult {
  const favorites: FoldWorkspace[] = [];
  const byProject = new Map<string, FoldWorkspace[]>();
  for (const workspace of input.workspaces) {
    if (workspace.favorite) {
      favorites.push(workspace);
      continue;
    }
    const group = byProject.get(workspace.projectKey);
    if (group) group.push(workspace);
    else byProject.set(workspace.projectKey, [workspace]);
  }

  const projects: FoldProject[] = [];
  for (const [projectKey, group] of byProject) {
    const expanded = input.expandedProjectKeys.has(projectKey);
    const visible: FoldWorkspace[] = [];
    const folded: FoldWorkspace[] = [];
    for (const workspace of group) {
      if (expanded || isActive(workspace, input)) visible.push(workspace);
      else folded.push(workspace);
    }
    projects.push({ projectKey, visible, folded, expanded });
  }
  return { favorites, projects };
}
