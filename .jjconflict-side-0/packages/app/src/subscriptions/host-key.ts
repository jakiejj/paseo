// The subscription store's host key. Host ids are unique only inside one cluster (V10), so a host
// that belongs to a cluster is keyed `<clusterId>/<hostId>`; a host outside any cluster keeps its
// server id.
//
// A host's key is fixed the first time it is asked for. The agent feed keys the host's source when
// the host connects, which can come before the cluster list loads from storage or before a new
// cluster records its entry host; a key that changed afterwards would send every later reader (a
// chat, a file, git status) to an entry no source reaches, loading forever. The host runtime holds
// one host per server id, so a fixed key cannot collide.

import { clusterHostKey } from "@/clusters/model";
import { clusterHostIds, getClusterList } from "@/clusters/runtime";
import { getHostRuntimeStore } from "@/runtime/host-runtime";

const keys = new Map<string, string>();

export function subscriptionHostKey(serverId: string): string {
  const known = keys.get(serverId);
  if (known) return known;
  const hosts = getHostRuntimeStore().getHosts();
  const cluster = getClusterList()
    .getState()
    .clusters.find((c) => clusterHostIds(c, hosts).includes(serverId));
  const key = cluster ? clusterHostKey({ cluster: cluster.id, host: serverId }) : serverId;
  keys.set(serverId, key);
  return key;
}
