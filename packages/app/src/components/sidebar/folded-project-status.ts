// The one indicator a folded project header shows for its workspaces.

import { STATUS_BUCKET_PRIORITY, type SidebarStateBucket } from "@/utils/sidebar-agent-state";

export interface FoldableWorkspaceStatus {
  statusBucket: SidebarStateBucket;
  statusEnteredAt: Date | null;
}

/**
 * The status a folded project shows: the most urgent bucket among its workspaces (needs input,
 * failed, running and attention rank above done, as on the rows), and between workspaces in that
 * bucket the most recently active one. A project with no workspaces shows done.
 */
export function foldedProjectStatus(
  workspaces: readonly FoldableWorkspaceStatus[],
): SidebarStateBucket {
  let best: FoldableWorkspaceStatus | null = null;
  let bestRank = Number.POSITIVE_INFINITY;
  for (const workspace of workspaces) {
    const rank = STATUS_BUCKET_PRIORITY.indexOf(workspace.statusBucket);
    if (rank === -1) continue;
    const at = workspace.statusEnteredAt?.getTime() ?? Number.NEGATIVE_INFINITY;
    const bestAt = best?.statusEnteredAt?.getTime() ?? Number.NEGATIVE_INFINITY;
    if (rank < bestRank || (rank === bestRank && at > bestAt)) {
      best = workspace;
      bestRank = rank;
    }
  }
  return best?.statusBucket ?? "done";
}
