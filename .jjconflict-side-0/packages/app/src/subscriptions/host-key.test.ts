import { beforeEach, describe, expect, it, vi } from "vitest";

const state = vi.hoisted(() => ({
  clusters: [] as { id: string; hosts: string[] }[],
}));

vi.mock("@/runtime/host-runtime", () => ({
  getHostRuntimeStore: () => ({ getHosts: () => [] }),
}));

vi.mock("@/clusters/runtime", () => ({
  getClusterList: () => ({ getState: () => ({ clusters: state.clusters }) }),
  clusterHostIds: (cluster: { hosts: string[] }) => cluster.hosts,
}));

import { subscriptionHostKey } from "./host-key";

describe("subscriptionHostKey", () => {
  beforeEach(() => {
    state.clusters = [];
  });

  it("keys a cluster member by its cluster", () => {
    state.clusters = [{ id: "c1", hosts: ["member"] }];
    expect(subscriptionHostKey("member")).toBe("c1/member");
    expect(subscriptionHostKey("alone")).toBe("alone");
  });

  it("keeps a host's key when its cluster becomes known later", () => {
    // The agent feed keys its entries and its source when the host connects, which can be before
    // the cluster list loads (or before a new cluster records its entry host). A chat or file
    // panel opened later must find the same entries, not an entry no source ever reaches.
    expect(subscriptionHostKey("early")).toBe("early");
    state.clusters = [{ id: "c2", hosts: ["early"] }];
    expect(subscriptionHostKey("early")).toBe("early");
  });
});
