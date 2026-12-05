import type { SidebarStateBucket } from "@/hooks/sidebar-workspaces-view-model";
import type { ActiveWorkspaceSelection } from "@/stores/last-workspace-selection";

export interface SidebarGroupItem {
  serverId: string;
  workspaceId: string;
}

export interface SidebarGroupVisibilityInput<T> {
  items: readonly T[];
  expanded: boolean;
  policy: SidebarGroupVisibilityPolicy<T>;
  /** The workspace the group's rows highlight as selected. Null when no row can be selected. */
  selection: ActiveWorkspaceSelection | null;
}

export interface SidebarGroupVisibility<T> {
  /**
   * The open workspace when the collapsed limit would hide it. Rendered before `visibleItems`,
   * out of group order, outside any drag list. Never also present in `visibleItems`.
   */
  leadingItem: T | null;
  visibleItems: T[];
  canToggle: boolean;
}

export type SidebarGroupVisibilityPolicy<T> =
  | { kind: "pinned" }
  | { kind: "workspaces"; getStatusBucket: (item: T) => SidebarStateBucket }
  /**
   * Workspace fold: no count limit. Items `isActive` says are running, waiting on the user, or
   * recently active stay visible; the rest fold behind one toggle.
   */
  | { kind: "recent"; isActive: (item: T) => boolean };

// A placement can outrun its entry: a retained sidebar that is inactive (compact layout with the
// sidebar closed) or still waiting for sessions keeps an empty entry map. A missing entry renders
// no row, so it counts as Done and claims no slot past the limit.
export function createWorkspaceVisibilityPolicy<T extends { workspaceKey: string }>(
  entriesByKey: ReadonlyMap<string, { statusBucket: SidebarStateBucket }>,
): SidebarGroupVisibilityPolicy<T> {
  return {
    kind: "workspaces",
    getStatusBucket: (item) => entriesByKey.get(item.workspaceKey)?.statusBucket ?? "done",
  };
}

/**
 * The workspace fold: a workspace is active when it has a running agent or something waiting on
 * the user (any non-done bucket), or when its status was entered within `recentWindowMs`. Null
 * window means every workspace stays visible. Entry timestamps are the ones the sidebar already
 * carries (`statusEnteredAt`).
 */
export function createRecentWorkspacePolicy<T extends { workspaceKey: string }>(
  entriesByKey: ReadonlyMap<
    string,
    { statusBucket: SidebarStateBucket; statusEnteredAt: Date | null }
  >,
  now: number,
  recentWindowMs: number | null,
): SidebarGroupVisibilityPolicy<T> {
  return {
    kind: "recent",
    isActive: (item) => {
      const entry = entriesByKey.get(item.workspaceKey);
      if (!entry) return false;
      if (recentWindowMs === null || entry.statusBucket !== "done") return true;
      return (
        entry.statusEnteredAt !== null && now - entry.statusEnteredAt.getTime() <= recentWindowMs
      );
    },
  };
}

function isOpenWorkspace(
  item: SidebarGroupItem,
  selection: ActiveWorkspaceSelection | null,
): boolean {
  return (
    selection !== null &&
    item.serverId === selection.serverId &&
    item.workspaceId === selection.workspaceId
  );
}

export function selectSidebarGroupVisibility<T extends SidebarGroupItem>(
  input: SidebarGroupVisibilityInput<T>,
): SidebarGroupVisibility<T> {
  const { items, expanded, policy, selection } = input;
  const limit = policy.kind === "pinned" ? 20 : 7;
  const baseline: T[] = [];
  let leadingItem: T | null = null;
  let canToggle = false;

  items.forEach((item, index) => {
    const inBaseline =
      policy.kind === "recent"
        ? policy.isActive(item)
        : index < limit ||
          (policy.kind === "workspaces" && policy.getStatusBucket(item) !== "done");
    if (inBaseline) {
      baseline.push(item);
    } else if (leadingItem === null && isOpenWorkspace(item, selection)) {
      leadingItem = item;
    } else {
      canToggle = true;
    }
  });

  if (expanded || !canToggle) {
    return { leadingItem: null, visibleItems: items.slice(), canToggle };
  }

  return {
    leadingItem,
    visibleItems: baseline,
    canToggle,
  };
}
