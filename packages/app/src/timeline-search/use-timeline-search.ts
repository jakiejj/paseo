import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { clusterHostIds, useClusterListState } from "@/clusters/runtime";
import { isRustDaemonAdapterBuild } from "@/rust-host/adapter-build";
import { getHostRuntimeStore, useHosts } from "@/runtime/host-runtime";
import { getTopicSource } from "@/subscriptions/source";
import { navigateToAgent } from "@/utils/navigate-to-agent";
import { timelineSearchHosts } from "./hosts";
import type { TimelineSearchHit } from "./model";
import {
  IDLE_TIMELINE_SEARCH,
  TimelineSearch,
  type TimelineSearchHost,
  type TimelineSearchState,
} from "./search";

/** Timeline search is offered only where every host is a Rust daemon with `agent.search`. */
export const timelineSearchAvailable = isRustDaemonAdapterBuild;

/** Every connected host across every cluster, with the labels its hits carry. */
function useTimelineSearchHosts(enabled: boolean): TimelineSearchHost[] {
  const hosts = useHosts();
  const runtime = getHostRuntimeStore();
  const runtimeVersion = useSyncExternalStore(
    (listener) => runtime.subscribeAll(listener),
    () => runtime.getVersion(),
    () => runtime.getVersion(),
  );
  const { clusters } = useClusterListState();
  return useMemo(() => {
    void runtimeVersion;
    if (!enabled || !timelineSearchAvailable) return [];
    const candidates = hosts.map((host) => {
      const snapshot = runtime.getSnapshot(host.serverId);
      const client = snapshot?.connectionStatus === "online" ? snapshot.client : null;
      return {
        serverId: host.serverId,
        label: host.label,
        source: client ? getTopicSource(client) : null,
      };
    });
    const clusterRefs = clusters.map((cluster) => ({
      name: cluster.name,
      hostIds: clusterHostIds(cluster, hosts),
    }));
    return timelineSearchHosts(candidates, clusterRefs);
  }, [clusters, enabled, hosts, runtime, runtimeVersion]);
}

export interface TimelineSearchResult extends TimelineSearchState {
  loading: boolean;
  open(hit: TimelineSearchHit): void;
}

/** Searches every connected host's timelines for `query` while `enabled`. */
export function useTimelineSearch(input: {
  enabled: boolean;
  query: string;
}): TimelineSearchResult {
  const [search] = useState(() => new TimelineSearch());
  const subscribe = useCallback((listener: () => void) => search.subscribe(listener), [search]);
  const getState = useCallback(() => search.getState(), [search]);
  const state = useSyncExternalStore(subscribe, getState, getState);
  const hosts = useTimelineSearchHosts(input.enabled);
  const hostsRef = useRef(hosts);
  hostsRef.current = hosts;
  // A reconnect hands out a new connection object; only who is asked, and how they are named,
  // starts a new search.
  const hostsKey = hosts
    .map((host) => `${host.serverId}\u0000${host.hostLabel}\u0000${host.clusterName ?? ""}`)
    .join("\n");

  useEffect(() => {
    if (!input.enabled) {
      search.reset();
      return;
    }
    search.search(input.query, hostsRef.current);
  }, [hostsKey, input.enabled, input.query, search]);

  useEffect(() => () => search.reset(), [search]);

  const open = useCallback((hit: TimelineSearchHit) => {
    navigateToAgent({ serverId: hit.serverId, agentId: hit.agentId, workspaceId: hit.workspaceId });
  }, []);

  const visible = input.enabled ? state : IDLE_TIMELINE_SEARCH;
  return useMemo(
    () => ({ ...visible, loading: visible.pending.length > 0, open }),
    [open, visible],
  );
}
