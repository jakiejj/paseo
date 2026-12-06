import { useCallback, useMemo } from "react";
import { useLocalDaemonServerId } from "@/hooks/use-is-local-daemon";
import type { ClusterHost } from "@/rust-host/client";
import { useHosts } from "@/runtime/host-runtime";
import { useSessionStore } from "@/stores/session-store";
import { resolveDaemonVersionLabel } from "@/utils/app-version";
import { useClusterHosts } from "@/rust-v2/hooks";
import { buildVersionLabel } from "@getpaseo/protocol/version-label";

function nonBlank(value: string | null | undefined): string | null {
  const trimmed = value?.trim();
  return trimmed ? trimmed : null;
}

/**
 * The name a host is shown by, everywhere: the name the cluster reports for it (`host.list`, which a
 * rename updates on every peer), then the saved profile label, then its id.
 */
export function resolveHostDisplayName(input: {
  serverId: string;
  clusterName?: string | null;
  profileLabel?: string | null;
}): string {
  return nonBlank(input.clusterName) ?? nonBlank(input.profileLabel) ?? input.serverId;
}

/** The cluster's entries for its members, read from the `host.list` of `entryServerId`. */
export function useClusterHostEntries(
  entryServerId: string | null,
): ReadonlyMap<string, ClusterHost> {
  const cluster = useClusterHosts(entryServerId ?? "", entryServerId !== null);
  return useMemo(
    () => new Map((cluster.data ?? []).map((host) => [host.serverId, host])),
    [cluster.data],
  );
}

/** The names the cluster reports for its members. */
export function useClusterHostNames(entryServerId: string | null): ReadonlyMap<string, string> {
  const entries = useClusterHostEntries(entryServerId);
  return useMemo(() => new Map([...entries].map(([id, host]) => [id, host.label])), [entries]);
}

/**
 * Display names for any host, read from the local daemon's cluster list and the saved profiles. Use
 * it wherever a host is named; the returned function is stable until the names change.
 */
export function useHostNames(): (serverId: string) => string {
  const hosts = useHosts();
  const clusterNames = useClusterHostNames(useLocalDaemonServerId());
  return useCallback(
    (serverId: string) =>
      resolveHostDisplayName({
        serverId,
        clusterName: clusterNames.get(serverId),
        profileLabel: hosts.find((host) => host.serverId === serverId)?.label,
      }),
    [clusterNames, hosts],
  );
}

/** The one display name for a host. */
export function useHostDisplayName(serverId: string): string {
  return useHostNames()(serverId);
}

/**
 * The version a host is shown with: the daemon's own live report when there is a session for it,
 * else what the cluster reports for a member (routed members have no session of their own).
 */
export function useHostVersionLabel(serverId: string): string | null {
  const entries = useClusterHostEntries(useLocalDaemonServerId());
  const serverInfo = useSessionStore((state) => state.sessions[serverId]?.serverInfo);
  const member = entries.get(serverId);
  const clusterLabel = member?.version ? buildVersionLabel(member.version, member.revision) : null;
  return resolveDaemonVersionLabel(serverInfo) ?? clusterLabel;
}
