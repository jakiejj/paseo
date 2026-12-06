import type { Agent, WorkspaceDescriptor } from "@/stores/session-store";

export interface AttentionSession {
  agents: ReadonlyMap<string, Agent>;
  workspaces: ReadonlyMap<string, Pick<WorkspaceDescriptor, "background">>;
}

/**
 * The hosts with an agent waiting on the user: a pending permission or an unread finish, the same
 * agents the favicon counts. Archived agents and background workspaces are left out.
 */
export function hostsNeedingAttention(
  sessions: Record<string, AttentionSession | undefined>,
): string[] {
  const hosts: string[] = [];
  for (const [serverId, session] of Object.entries(sessions)) {
    if (!session) continue;
    for (const agent of session.agents.values()) {
      if (agent.background || agent.archivedAt) continue;
      if (agent.workspaceId && session.workspaces.get(agent.workspaceId)?.background) continue;
      if (agent.requiresAttention || agent.pendingPermissions.length > 0) {
        hosts.push(serverId);
        break;
      }
    }
  }
  return hosts.sort();
}

export interface ClusterAttention {
  /** Clusters with a host that needs attention. */
  clusterIds: ReadonlySet<string>;
  /** Some host that needs attention is outside the sidebar's current cluster filter. */
  hiddenByFilter: boolean;
}

/**
 * Which clusters need attention, and whether any of that is hidden while the sidebar shows one
 * cluster. With no filter (All clusters) the sidebar already shows every host.
 */
export function deriveClusterAttention(input: {
  clusters: readonly { id: string; hostIds: readonly string[] }[];
  hostFilters: readonly string[];
  attentionHostIds: readonly string[];
}): ClusterAttention {
  const attention = new Set(input.attentionHostIds);
  const clusterIds = new Set(
    input.clusters
      .filter((cluster) => cluster.hostIds.some((id) => attention.has(id)))
      .map((cluster) => cluster.id),
  );
  const shown = new Set(input.hostFilters);
  const hiddenByFilter =
    input.hostFilters.length > 0 && input.attentionHostIds.some((id) => !shown.has(id));
  return { clusterIds, hiddenByFilter };
}
