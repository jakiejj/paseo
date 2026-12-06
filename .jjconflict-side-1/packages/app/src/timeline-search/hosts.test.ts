import { describe, expect, it } from "vitest";
import type { TopicSource } from "@/subscriptions/source";
import { timelineSearchHosts } from "./hosts";

const source: TopicSource = {
  subscribe: () => ({ close: () => undefined }),
  call: () => Promise.resolve([]),
};

describe("timelineSearchHosts", () => {
  const candidates = [
    { serverId: "a", label: "Laptop", source },
    { serverId: "b", label: "", source },
    { serverId: "c", label: "Offline", source: null },
    { serverId: "d", label: "Desk", source },
  ];

  it("asks every connected host and leaves offline ones out", () => {
    expect(timelineSearchHosts(candidates, []).map((host) => host.serverId)).toEqual([
      "a",
      "b",
      "d",
    ]);
  });

  it("names a host by its server id when it has no label", () => {
    expect(timelineSearchHosts(candidates, [])[1].hostLabel).toBe("b");
  });

  it("names clusters only when the app holds more than one", () => {
    const one = [{ name: "Home", hostIds: ["a", "b"] }];
    expect(timelineSearchHosts(candidates, one).map((host) => host.clusterName)).toEqual([
      null,
      null,
      null,
    ]);
    const two = [...one, { name: "Work", hostIds: ["d"] }];
    expect(timelineSearchHosts(candidates, two).map((host) => host.clusterName)).toEqual([
      "Home",
      "Home",
      "Work",
    ]);
  });
});
