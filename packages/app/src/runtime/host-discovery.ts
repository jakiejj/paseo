// The TypeScript daemon's connected hosts (`observeHosts`). Rust builds resolve
// host-discovery.rust.ts instead.

import type { HostDirectory } from "@getpaseo/protocol/hosts";
import type { DiscoveredHost, ObserveHostDirectory } from "./host-discovery-contract";

function discovered(serverId: string, directory: HostDirectory): DiscoveredHost[] {
  const hosts: DiscoveredHost[] = [];
  for (const target of directory.hosts) {
    if (!target.serverId || target.serverId === serverId) continue;
    hosts.push({
      serverId: target.serverId,
      label: target.label ?? null,
      online: target.status === "online",
      // A routed channel's pings are answered by the target itself.
      costMs: 0,
    });
  }
  return hosts;
}

export const observeHostDirectory: ObserveHostDirectory = (serverId, client, onHosts) => {
  let stopped = false;
  const observation = client.observeHosts();
  const apply = (directory: HostDirectory) => {
    if (!stopped) onHosts(discovered(serverId, directory));
  };
  const unsubscribe = observation.subscribe({
    snapshot: apply,
    update: (message) => {
      if (message.type === "hosts.changed") apply(message.payload.directory);
    },
  });
  void observation.ready.catch(() => undefined);
  return () => {
    stopped = true;
    unsubscribe();
    void observation.release().catch(() => undefined);
  };
};
