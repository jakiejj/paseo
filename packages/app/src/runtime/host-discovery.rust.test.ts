import { hostUpdates } from "./host-updates";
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
    expect(seen).toEqual([[{ serverId: "h2", label: "desktop", online: true, costMs: null }]]);
    hosts!.delta({ op: "upsert", item: { ...host("h3", "server"), cost_ms: 10 } });
    expect(seen.at(-1)).toEqual([
      { serverId: "h2", label: "desktop", online: true, costMs: null },
      { serverId: "h3", label: "server", online: true, costMs: 10 },
    ]);

    stop();
    expect(closed).toBe(true);
  });
});

it("refreshes standalone verdicts and scopes failover to the new entry snapshot", () => {
  const refreshes: string[] = [];
  const stops = ["a", "peer"].map((id) => hostUpdates(id).watch(() => refreshes.push(id)));
  const discovered: DiscoveredHost[][] = [];
  function connect(id: string) {
    let stream: TopicHandlers | null = null;
    const source: TopicSource = {
      subscribe(topic, _params, handlers, options) {
        expect(topic).toBe("hosts");
        expect(options?.from).toBeUndefined();
        stream = handlers;
        return { close() {} };
      },
      call: async () => null,
    };
    const stop = observeHostDirectory(
      id,
      { rustTopicSource: () => source } as unknown as DaemonClient,
      (hosts) => discovered.push(hosts),
    );
    return { stop, stream: stream! };
  }
  const first = connect("a");
  first.stream.snapshot([host("a", "Standalone")], { resumed: false, seq: 500 });
  expect(discovered.at(-1)).toEqual([]);
  first.stream.delta({ op: "upsert", item: { ...host("a", "Standalone"), upgrade_marker: "1" } });
  first.stream.delta({ op: "upsert", item: host("peer", "Peer") });
  first.stop();
  const second = connect("b");
  second.stream.snapshot([host("peer", "Peer")], { resumed: false, seq: 2 });
  first.stream.delta({ op: "upsert", item: { ...host("peer", "Stale"), revision: "old" } });
  second.stream.delta({ op: "upsert", item: { ...host("peer", "Peer"), revision: "new" } });
  expect(refreshes).toEqual(["a", "a", "peer", "peer", "peer"]);
  second.stream.snapshot([], { resumed: false, seq: 15 });
  expect(discovered.at(-1)).toEqual([]);
  second.stop();
  for (const stop of stops) stop();
});
