import { describe, expect, it } from "vitest";
import { revealHidden } from "./reveal-hidden";

function fakeSource(replies: Record<string, unknown> = {}) {
  const calls: Array<{ method: string; params: unknown }> = [];
  return {
    calls,
    source: {
      call: async (method: string, params: unknown) => {
        calls.push({ method, params });
        return replies[method] ?? {};
      },
    },
  };
}

describe("revealHidden", () => {
  it("shows a hidden agent and its hidden workspace", async () => {
    const { calls, source } = fakeSource();
    await revealHidden({
      source,
      agentId: "a1",
      agent: { hidden: true, workspaceId: "w1" },
      workspaceOf: (id) => (id === "w1" ? { hidden: true } : undefined),
    });
    expect(calls).toEqual([
      { method: "agent.hidden.set", params: { id: "a1", hidden: false } },
      { method: "workspace.hidden.set", params: { id: "w1", hidden: false } },
    ]);
  });

  it("leaves shown items and background-only items alone", async () => {
    const { calls, source } = fakeSource();
    await revealHidden({
      source,
      agentId: "a1",
      agent: { hidden: false, workspaceId: "w1" },
      workspaceOf: () => ({ hidden: false }),
    });
    expect(calls).toEqual([]);
  });

  it("shows a hidden workspace opened by its id", async () => {
    const { calls, source } = fakeSource();
    await revealHidden({ source, workspaceId: "w1", workspaceOf: () => ({ hidden: true }) });
    expect(calls).toEqual([
      { method: "workspace.hidden.set", params: { id: "w1", hidden: false } },
    ]);
  });

  it("asks the host about an agent the app has not loaded yet", async () => {
    const { calls, source } = fakeSource({
      "agent.get": { id: "a1", workspace_id: "w1", hidden: true },
    });
    await revealHidden({
      source,
      agentId: "a1",
      workspaceOf: (id) => (id === "w1" ? { hidden: true } : undefined),
    });
    expect(calls.map((call) => call.method)).toEqual([
      "agent.get",
      "agent.hidden.set",
      "workspace.hidden.set",
    ]);
  });
});
