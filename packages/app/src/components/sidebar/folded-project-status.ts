// The one indicator a folded project header shows: the indicator of its most recently active
// workspace, whatever that workspace's row would show.

import type { SidebarStateBucket } from "@/utils/sidebar-agent-state";

export interface FoldableWorkspaceStatus {
  statusBucket: SidebarStateBucket;
  /** The activity time the Recent section reads: the latest turn or open. */
  statusEnteredAt: Date | null;
}

/**
 * The workspace a folded project speaks for: the one with the latest activity, whatever its
 * bucket. Ties keep the earlier workspace. Null for a project with no workspaces.
 */
export function latestActiveWorkspace<T extends FoldableWorkspaceStatus>(
  workspaces: readonly T[],
): T | null {
  let best: T | null = null;
  let bestAt = Number.NEGATIVE_INFINITY;
  for (const workspace of workspaces) {
    const at = workspace.statusEnteredAt?.getTime() ?? Number.NEGATIVE_INFINITY;
    if (best === null || at > bestAt) {
      best = workspace;
      bestAt = at;
    }
  }
  return best;
}

/**
 * What a project header draws. `badge` is the row's own badge for an active bucket. `idle` is a
 * muted dot for a done workspace, which rows draw too. `activityAt` is the time for its label, null
 * when the project has never had activity.
 */
export type FoldedHeaderIndicator =
  | { kind: "badge"; bucket: Exclude<SidebarStateBucket, "done"> }
  | { kind: "idle"; activityAt: Date | null };

/**
 * The header's indicator, shown whether the project is folded or expanded: the badge for an active
 * latest workspace, otherwise the idle dot, so a header is never blank.
 */
export function headerIndicator(latest: FoldableWorkspaceStatus | null): FoldedHeaderIndicator {
  if (latest && latest.statusBucket !== "done") {
    return { kind: "badge", bucket: latest.statusBucket };
  }
  return { kind: "idle", activityAt: latest?.statusEnteredAt ?? null };
}
