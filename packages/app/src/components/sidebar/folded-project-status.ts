// The one indicator a folded project header shows: the indicator of its most recently active
// workspace, whatever that workspace's row would show.

import type { HostRuntimeConnectionStatus } from "@/runtime/host-runtime";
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

/** A host's dot when it is not online: the host dot's colour and label. */
export type HostDotStatus = "connecting" | "offline";

/**
 * The dot a host's workspaces show instead of their own status, or null when the host is online.
 * Idle and error hosts read as offline, as the host status dot draws them.
 */
export function hostDotStatus(status: HostRuntimeConnectionStatus): HostDotStatus | null {
  if (status === "online") return null;
  return status === "connecting" ? "connecting" : "offline";
}

/**
 * What a project header draws. `badge` is the row's own badge for an active bucket. `idle` is a
 * muted dot for a done workspace, which rows draw too. `host` replaces both while the latest
 * workspace's host is not online, so no status is claimed for it. `activityAt` is the time for
 * its label, null when the project has never had activity.
 */
export type FoldedHeaderIndicator =
  | { kind: "badge"; bucket: Exclude<SidebarStateBucket, "done"> }
  | { kind: "idle"; activityAt: Date | null }
  | { kind: "host"; status: HostDotStatus };

/**
 * A folded header's indicator (expanded headers show none): the badge for an active
 * latest workspace, otherwise the idle dot, so a header is never blank. The latest workspace's
 * host decides first: while it is not online the header shows that instead.
 */
export function headerIndicator(
  latest: FoldableWorkspaceStatus | null,
  hostStatus: HostRuntimeConnectionStatus = "online",
): FoldedHeaderIndicator {
  const host = hostDotStatus(hostStatus);
  if (latest && host) return { kind: "host", status: host };
  if (latest && latest.statusBucket !== "done") {
    return { kind: "badge", bucket: latest.statusBucket };
  }
  return { kind: "idle", activityAt: latest?.statusEnteredAt ?? null };
}

/**
 * The indicator a header draws in its current fold state. The folded indicator (badge or idle dot)
 * is folded-only, since an expanded header's workspaces carry their own status. An offline host
 * shows either way: its workspaces claim no status, and expanded rows say nothing about it.
 */
export function headerIndicatorShownWhen(
  indicator: FoldedHeaderIndicator | null | undefined,
  folded: boolean,
): FoldedHeaderIndicator | null {
  if (!indicator) return null;
  if (folded || indicator.kind === "host") return indicator;
  return null;
}

/**
 * One indicator per section group, from only the workspaces that group lists. A project in two
 * sections gets an indicator in each, so a running workspace in Recent does not light up its
 * project's idle header in Show more.
 */
export function headerIndicatorsByKey<T extends FoldableWorkspaceStatus & { serverId: string }>(
  groups: readonly { key: string; workspaces: readonly T[] }[],
  hostStatusByServerId: ReadonlyMap<string, HostRuntimeConnectionStatus | undefined>,
): Map<string, FoldedHeaderIndicator> {
  return new Map(
    groups.map((group) => {
      const latest = latestActiveWorkspace(group.workspaces);
      const hostStatus = latest
        ? (hostStatusByServerId.get(latest.serverId) ?? "connecting")
        : "online";
      return [group.key, headerIndicator(latest, hostStatus)] as const;
    }),
  );
}
