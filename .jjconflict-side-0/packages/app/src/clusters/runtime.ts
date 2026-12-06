import AsyncStorage from "@react-native-async-storage/async-storage";
import { randomUUID } from "expo-crypto";
import { useSyncExternalStore } from "react";
import { getHostRuntimeStore, type HostRuntimeStore } from "@/runtime/host-runtime";
import type { HostProfile } from "@/types/host-connection";
import { ClusterList, type ClusterListState } from "./cluster-list";
import { ClusterConnector, type EntryHostState } from "./connector";
import type { Cluster, ClusterId } from "./model";
import { clusterTokenStorage } from "./token-storage";

// Wires the cluster list to the app's current data flow: each cluster's entry host is a saved host
// profile (password = the cluster's client token), and the other members reach the app as routed
// hosts through it, exactly as the Rust adapter already presents a cluster. The session store
// merges agents and attention across every saved host, so connected clusters merge with it.

let clusterList: ClusterList | null = null;
let connector: ClusterConnector | null = null;

/**
 * The list lives in AsyncStorage; tokens live in the platform's secure store (`token-storage.*`):
 * SecureStore on iOS/Android, `safeStorage` on Electron, AsyncStorage on browser web.
 */
export function getClusterList(): ClusterList {
  clusterList ??= new ClusterList({
    backends: { list: AsyncStorage, tokens: clusterTokenStorage },
    createId: () => `c_${randomUUID()}`,
  });
  return clusterList;
}

function entryHostState(store: HostRuntimeStore, hostId: string): EntryHostState {
  if (!store.getHosts().some((host) => host.serverId === hostId)) return "missing";
  const status = store.getSnapshot(hostId)?.connectionStatus;
  if (status === "online") return "online";
  if (status === "offline" || status === "error") return "down";
  return "pending";
}

/** The cluster's entry host profile plus the members routed through it. */
export function clusterHostIds(cluster: Cluster, hosts: readonly HostProfile[]): string[] {
  const entry = cluster.entryHostId;
  if (!entry) return [];
  return hosts
    .filter(
      (host) =>
        host.serverId === entry ||
        host.connections.some(
          (connection) => connection.type === "routed" && connection.originServerId === entry,
        ),
    )
    .map((host) => host.serverId);
}

async function forgetEntryHost(store: HostRuntimeStore, hostId: string): Promise<void> {
  // A member is dropped only when this entry host was its sole route to the app.
  const hostIds = store
    .getHosts()
    .filter(
      (host) =>
        host.serverId === hostId ||
        host.connections.every(
          (connection) => connection.type === "routed" && connection.originServerId === hostId,
        ),
    )
    .map((host) => host.serverId);
  for (const id of hostIds) await store.removeHost(id);
}

export function getClusterConnector(): ClusterConnector {
  if (connector) return connector;
  const list = getClusterList();
  const store = getHostRuntimeStore();
  connector = new ClusterConnector({
    probe: async ({ address, token }) => {
      const { serverId } = await store.probeAndUpsertDirectConnection({
        endpoint: address.endpoint,
        useTls: address.useTls,
        password: token,
      });
      return { hostId: serverId };
    },
    forgetHost: (hostId) => forgetEntryHost(store, hostId),
    recordEntryHost: (input) => {
      void list.recordEntryHost(input);
    },
    getToken: (id) => list.getToken(id),
    entryHostState: (hostId) => entryHostState(store, hostId),
    now: () => Date.now(),
  });
  return connector;
}

/** Removes the cluster, its token, and the host profiles it put in the host registry. */
export async function removeClusterAndHosts(id: ClusterId): Promise<void> {
  const list = getClusterList();
  const cluster = list.getCluster(id);
  getClusterConnector().forget(id);
  await list.remove(id);
  if (cluster?.entryHostId) await forgetEntryHost(getHostRuntimeStore(), cluster.entryHostId);
}

function subscribeClusterList(listener: () => void): () => void {
  return getClusterList().subscribe(listener);
}

function getClusterListState(): ClusterListState {
  return getClusterList().getState();
}

export function useClusterListState(): ClusterListState {
  return useSyncExternalStore(subscribeClusterList, getClusterListState, getClusterListState);
}
