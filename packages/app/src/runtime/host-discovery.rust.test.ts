import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import { describe, expect, it } from "vitest";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import type { DiscoveredHost } from "./host-discovery-contract";
import { observeHostDirectory } from "./host-discovery.rust";

const host = (id: string, name: string) => ({ id, name, reachable: true, update_required: false });

describe("Rust host discovery", () => {
  it("reports the cluster's other hosts from the hosts topic until stopped", () => {
    let hosts: TopicHandlers | null = null;
    let closed = false;
    const source: TopicSource = {
      subscribe(topic, _params, handlers) {
        if (topic === "hosts") hosts = handlers;
        return { close: () => (closed = true) };
      },
      call: () => Promise.resolve(null),
    };
    const client = { rustTopicSource: () => source } as unknown as DaemonClient;
    const seen: DiscoveredHost[][] = [];
    const stop = observeHostDirectory("h1", client, (found) => seen.push(found));

    hosts!.snapshot([host("h1", "laptop"), host("h2", "desktop")], { resumed: false });
    expect(seen).toEqual([[{ serverId: "h2", label: "desktop", online: true }]]);
    hosts!.delta({ op: "upsert", item: host("h3", "server") });
    expect(seen.at(-1)).toEqual([
      { serverId: "h2", label: "desktop", online: true },
      { serverId: "h3", label: "server", online: true },
    ]);

    stop();
    expect(closed).toBe(true);
  });
});
