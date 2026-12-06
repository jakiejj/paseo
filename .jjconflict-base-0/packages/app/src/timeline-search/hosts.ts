import type { TopicSource } from "@/subscriptions/source";
import type { TimelineSearchHost } from "./search";

export interface TimelineSearchHostCandidate {
  serverId: string;
  label: string;
  /** The host's Rust connection, or null while it is offline (or not a Rust host). */
  source: TopicSource | null;
}

export interface TimelineSearchClusterRef {
  name: string;
  hostIds: readonly string[];
}

/**
 * The hosts a search asks: every connected one, from every cluster the app holds. A host's cluster
 * is named only when there is more than one, since one cluster tells the reader nothing.
 */
export function timelineSearchHosts(
  candidates: readonly TimelineSearchHostCandidate[],
  clusters: readonly TimelineSearchClusterRef[],
): TimelineSearchHost[] {
  const clusterByHost = new Map<string, string>();
  if (clusters.length > 1) {
    for (const cluster of clusters) {
      for (const hostId of cluster.hostIds) clusterByHost.set(hostId, cluster.name);
    }
  }
  return candidates.flatMap((candidate) =>
    candidate.source
      ? [
          {
            serverId: candidate.serverId,
            hostLabel: candidate.label || candidate.serverId,
            clusterName: clusterByHost.get(candidate.serverId) ?? null,
            source: candidate.source,
          },
        ]
      : [],
  );
}
