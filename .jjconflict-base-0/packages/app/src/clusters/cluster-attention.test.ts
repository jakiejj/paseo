import { describe, expect, it } from "vitest";
import type { Agent } from "@/stores/session-store";
import { deriveClusterAttention, hostsNeedingAttention } from "./cluster-attention";

function agent(overrides: Partial<Agent>): Agent {
  return {
    id: "agt",
    status: "running",
    background: false,
    archivedAt: null,
    requiresAttention: false,
    pendingPermissions: [],
    workspaceId: "wks",
    ...overrides,
  } as Agent;
}

function session(agents: Agent[], backgroundWorkspaces: string[] = []) {
  return {
    agents: new Map(agents.map((entry) => [entry.id, entry])),
    workspaces: new Map(backgroundWorkspaces.map((id) => [id, { background: true }])),
  };
}

const permission = [{ id: "perm" }] as unknown as Agent["pendingPermissions"];

describe("hostsNeedingAttention", () => {
  it("names hosts with a pending permission or an unread finish", () => {
    expect(
      hostsNeedingAttention({
        "srv-c": session([agent({ id: "a1", pendingPermissions: permission })]),
        "srv-b": session([agent({ id: "a2", status: "idle", requiresAttention: true })]),
        "srv-a": session([agent({ id: "a3" })]),
        "srv-d": undefined,
      }),
    ).toEqual(["srv-b", "srv-c"]);
  });

  it("leaves out archived agents and background workspaces", () => {
    expect(
      hostsNeedingAttention({
        "srv-a": session([agent({ id: "a1", requiresAttention: true, archivedAt: new Date() })]),
        "srv-b": session(
          [agent({ id: "a2", requiresAttention: true, workspaceId: "wks-bg" })],
          ["wks-bg"],
        ),
      }),
    ).toEqual([]);
  });
});

describe("deriveClusterAttention", () => {
  const clusters = [
    { id: "alpha", hostIds: ["srv-a", "srv-b"] },
    { id: "beta", hostIds: ["srv-c"] },
  ];

  it("marks a permission on beta while the sidebar shows alpha", () => {
    const result = deriveClusterAttention({
      clusters,
      hostFilters: ["srv-a", "srv-b"],
      attentionHostIds: ["srv-c"],
    });
    expect([...result.clusterIds]).toEqual(["beta"]);
    expect(result.hiddenByFilter).toBe(true);
  });

  it("does not mark the switcher while the sidebar shows every cluster", () => {
    const result = deriveClusterAttention({
      clusters,
      hostFilters: [],
      attentionHostIds: ["srv-c"],
    });
    expect([...result.clusterIds]).toEqual(["beta"]);
    expect(result.hiddenByFilter).toBe(false);
  });

  it("does not mark the switcher when the attention is in the cluster shown", () => {
    const result = deriveClusterAttention({
      clusters,
      hostFilters: ["srv-c"],
      attentionHostIds: ["srv-c"],
    });
    expect(result.hiddenByFilter).toBe(false);
  });
});
