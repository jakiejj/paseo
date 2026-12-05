import { beforeEach, describe, expect, it } from "vitest";
import { useSessionStore } from "@/stores/session-store";
import { drivingAgentTarget, openTargetFor } from "./open-target";

describe("drivingAgentTarget", () => {
  it("opens the agent whose state drives the dot", () => {
    expect(drivingAgentTarget({ agentId: "agt_1", status: "running", enteredAt: null })).toEqual({
      kind: "agent",
      agentId: "agt_1",
    });
  });

  it("leaves the remembered tab when no root agent drives the workspace", () => {
    expect(drivingAgentTarget(undefined)).toBeNull();
  });
});

describe("openTargetFor", () => {
  beforeEach(() => {
    useSessionStore.setState({
      sessions: {
        host: {
          workspaces: new Map([["wks_1", { id: "wks_1" }]]),
          workspaceAgentActivity: new Map([
            ["wks_1", { agentId: "agt_needs", status: "needs_input", enteredAt: null }],
          ]),
        },
      },
    } as never);
  });

  it("reads the index the dot reads, for the workspace the user picked", () => {
    expect(openTargetFor("host", "wks_1")).toEqual({ kind: "agent", agentId: "agt_needs" });
    expect(openTargetFor("host", "wks_other")).toBeNull();
    expect(openTargetFor("unknown-host", "wks_1")).toBeNull();
  });
});
