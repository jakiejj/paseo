import { beforeEach, describe, expect, it } from "vitest";
import { deriveEffectiveWorkspaceStatus } from "@/workspace-status";
import { useSessionStore, type WorkspaceDescriptor } from "@/stores/session-store";
import type { WorkspaceTab } from "@/view-models/workspace";
import { drivingAgentTarget, openTargetFor } from "./open-target";

function descriptor(
  latestTab: WorkspaceTab | null | undefined,
  status: WorkspaceDescriptor["status"],
) {
  return {
    id: "wks_1",
    status,
    statusEnteredAt: null,
    latestTab,
  } as unknown as WorkspaceDescriptor;
}

function seed(workspace: WorkspaceDescriptor, rootActivity?: { agentId: string; status: string }) {
  useSessionStore.setState({
    sessions: {
      host: {
        workspaces: new Map([["wks_1", workspace]]),
        workspaceAgentActivity: new Map(
          rootActivity ? [["wks_1", { ...rootActivity, enteredAt: null }]] : [],
        ),
      },
    },
  } as never);
}

const dotOf = (workspace: WorkspaceDescriptor) =>
  deriveEffectiveWorkspaceStatus({ serverId: "host", workspace }).status;

describe("drivingAgentTarget", () => {
  it("is the root agent of the TypeScript fallback, and null without one", () => {
    expect(drivingAgentTarget({ agentId: "agt_1", status: "running", enteredAt: null })).toEqual({
      kind: "agent",
      agentId: "agt_1",
    });
    expect(drivingAgentTarget(undefined)).toBeNull();
  });
});

describe("the dot and the landing tab are one item", () => {
  beforeEach(() => useSessionStore.setState({ sessions: {} } as never));

  it("lands on the latest agent tab, and the dot is that tab's status", () => {
    const tab: WorkspaceTab = { kind: "agent", id: "agt_child", status: "running", activityAt: 9 };
    seed(descriptor(tab, "running"));
    expect(openTargetFor("host", "wks_1")).toEqual({ kind: "agent", agentId: "agt_child" });
    expect(dotOf(descriptor(tab, "running"))).toBe("running");
  });

  it("lands on a terminal when a terminal is the latest tab, not on the older root agent", () => {
    const tab: WorkspaceTab = {
      kind: "terminal",
      id: "term_1",
      status: "needs_input",
      activityAt: 9,
    };
    seed(descriptor(tab, "needs_input"), { agentId: "agt_root", status: "running" });
    expect(openTargetFor("host", "wks_1")).toEqual({ kind: "terminal", terminalId: "term_1" });
    expect(dotOf(descriptor(tab, "needs_input"))).toBe("needs_input");
  });

  it("with no tab, lands nowhere and the dot is done", () => {
    seed(descriptor(null, "done"), { agentId: "agt_stale", status: "running" });
    expect(openTargetFor("host", "wks_1")).toBeNull();
    expect(dotOf(descriptor(null, "done"))).toBe("done");
  });
});
