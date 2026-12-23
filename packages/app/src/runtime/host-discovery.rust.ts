// Rust builds: a cluster entry host's members from its `hosts` topic. The topic is held in a store
// of its own, keyed by the connection's server id: the shared store keys a cluster member by
// `<clusterId>/<hostId>`, which changes when the cluster that discovery is part of forming gets
// recorded. A standalone host reports just itself, including upgrade changes.

import { hostUpdates } from "./host-updates";
import type { Collection } from "@/subscriptions/collection";
import { getTopicSource } from "@/subscriptions/source";
import { SubscriptionStore } from "@/subscriptions/store";
import { hostsTopic } from "@/subscriptions/topics";
import type { WireHostStatus } from "@/subscriptions/wire";
import type { DiscoveredHost, ObserveHostDirectory } from "./host-discovery-contract";

const NO_PARAMS = {};
const discovery = new SubscriptionStore();

export function toDiscoveredHosts(
  serverId: string,
  hosts: Iterable<WireHostStatus>,
): DiscoveredHost[] {
  const discovered: DiscoveredHost[] = [];
  for (const host of hosts) {
    if (host.id !== serverId)
      discovered.push({
        serverId: host.id,
        label: host.name,
        online: host.reachable,
        costMs: host.cost_ms ?? null,
      });
  }
  return discovered;
}

export const observeHostDirectory: ObserveHostDirectory = (serverId, client, onHosts) => {
  const source = getTopicSource(client);
  if (!source) return () => {};
  discovery.setSource(serverId, source);
  const release = discovery.acquire(serverId, hostsTopic, NO_PARAMS);
  let read: Collection<WireHostStatus> | null = null;
  const project = () => {
    const state = discovery.read(serverId, hostsTopic, NO_PARAMS);
    if (state.status === "loading" || state.value === read) return;
    const prior = read;
    read = state.value;
    for (const host of read.values()) {
      const old = prior?.get(host.id);
      if (
        host.reachable &&
        (!old?.reachable ||
          old.version !== host.version ||
          old.revision !== host.revision ||
          old.upgrade_marker !== host.upgrade_marker)
      ) {
        hostUpdates(host.id).invalidate();
      }
    }
    onHosts(toDiscoveredHosts(serverId, state.value.values()));
  };
  const unsubscribe = discovery.subscribe(project);
  project();
  return () => {
    unsubscribe();
    release();
    discovery.setSource(serverId, null);
  };
};
