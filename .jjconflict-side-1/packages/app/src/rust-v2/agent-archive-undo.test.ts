import { describe, expect, it } from "vitest";
import { AgentArchiveUndo } from "./agent-archive-undo";
import type { RustCallError } from "./source";

function harness(call: (method: string, params: unknown) => Promise<unknown>) {
  const calls: [string, unknown][] = [];
  const events: string[] = [];
  const failures: RustCallError[] = [];
  const undo = new AgentArchiveUndo({
    agentId: "agt_1",
    source: {
      call: (method: string, params: unknown) => {
        calls.push([method, params]);
        return call(method, params);
      },
    } as never,
    onRestored: (workspaceId) => events.push(`restored:${workspaceId}`),
    onFailure: (failure) => failures.push(failure),
  });
  undo.dismiss = () => events.push("dismissed");
  return { undo, calls, events, failures };
}

describe("AgentArchiveUndo", () => {
  it("unarchives the agent, then reopens it in the workspace the daemon returns", async () => {
    const { undo, calls, events, failures } = harness(async () => ({
      id: "agt_1",
      workspace_id: "wks_1",
      provider: "claude",
      title: "Agent",
      status: "idle",
      capabilities: [],
      archived: false,
    }));
    await undo.restore();
    expect(calls).toEqual([["agent.unarchive", { id: "agt_1" }]]);
    expect(events).toEqual(["dismissed", "restored:wks_1"]);
    expect(failures).toEqual([]);
  });

  it("reopens without a workspace when the reply is not an agent", async () => {
    const { undo, events, failures } = harness(async () => ({ id: "agt_1" }));
    await undo.restore();
    expect(events).toEqual(["dismissed", "restored:null"]);
    expect(failures).toEqual([]);
  });

  it("reports the daemon's error and does not reopen", async () => {
    const error = Object.assign(new Error("workspace is archived"), { code: "conflict" });
    const { undo, events, failures } = harness(async () => {
      throw error;
    });
    await undo.restore();
    expect(events).toEqual(["dismissed"]);
    expect(failures).toEqual([
      { code: "conflict", message: "workspace is archived", data: undefined },
    ]);
  });
});
