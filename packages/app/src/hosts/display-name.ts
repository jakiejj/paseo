import { useCallback, useMemo } from "react";
import { useLocalDaemonServerId } from "@/hooks/use-is-local-daemon";
import { useHosts } from "@/runtime/host-runtime";
import { useClusterHosts } from "@/rust-v2/hooks";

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

/** The names the cluster reports for its members, read from the `host.list` of `entryServerId`. */
export function useClusterHostNames(entryServerId: string | null): ReadonlyMap<string, string> {
  const cluster = useClusterHosts(entryServerId ?? "", entryServerId !== null);
  return useMemo(
    () => new Map((cluster.data ?? []).map((host) => [host.serverId, host.label])),
    [cluster.data],
  );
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
