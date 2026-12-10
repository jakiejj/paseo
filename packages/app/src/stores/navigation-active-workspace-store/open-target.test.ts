import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { deriveEffectiveWorkspaceStatus } from "@/workspace-status";
import { useSessionStore, type WorkspaceDescriptor } from "@/stores/session-store";
import {
  selectRememberedFocusedTabId,
  useWorkspaceLayoutStore,
} from "@/stores/workspace-layout-store";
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

const LAYOUT_KEY = "host:wks_1";

beforeAll(async () => {
  await useWorkspaceLayoutStore.persist.rehydrate();
});

function openAgentTab(agentId: string): string {
  const tabId = useWorkspaceLayoutStore.getState().openTab({
    workspaceKey: LAYOUT_KEY,
    target: { kind: "agent", agentId },
    intent: "reveal",
  });
  if (!tabId) throw new Error(`no tab for ${agentId}`);
  return tabId;
}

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
  beforeEach(() => {
    useSessionStore.setState({ sessions: {} } as never);
    useWorkspaceLayoutStore.setState({ layoutByWorkspace: {} });
  });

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

describe("returning to a workspace keeps the tab the user left focused", () => {
  const latest: WorkspaceTab = {
    kind: "agent",
    id: "agt_latest",
    status: "running",
    activityAt: 9,
  };

  beforeEach(() => {
    useSessionStore.setState({ sessions: {} } as never);
    useWorkspaceLayoutStore.setState({ layoutByWorkspace: {} });
    seed(descriptor(latest, "running"), { agentId: "agt_root", status: "running" });
  });

  afterEach(() => vi.restoreAllMocks());

  it("a sidebar or command center pick names no tab when the workspace remembers one", () => {
    openAgentTab("agt_latest");
    const left = openAgentTab("agt_left");
    expect(selectRememberedFocusedTabId(useWorkspaceLayoutStore.getState(), LAYOUT_KEY)).toBe(left);
    expect(openTargetFor("host", "wks_1")).toBeNull();
  });

  it.each([
    [
      { kind: "agent", id: "agt_waiting", status: "needs_input", activityAt: 9 },
      { kind: "agent", agentId: "agt_waiting" },
    ],
    [
      { kind: "terminal", id: "term_waiting", status: "needs_input", activityAt: 9 },
      { kind: "terminal", terminalId: "term_waiting" },
    ],
  ] as const)("opens the waiting tab over the remembered tab (%o)", (tab, target) => {
    openAgentTab("agt_left");
    seed(descriptor(tab, "needs_input"));

    expect(openTargetFor("host", "wks_1")).toEqual(target);

    seed(descriptor(latest, "running"));
    expect(openTargetFor("host", "wks_1")).toBeNull();
  });

  it("opens a waiting agent on hosts without a latest-tab descriptor", () => {
    openAgentTab("agt_left");
    seed(descriptor(undefined, "done"), { agentId: "agt_waiting", status: "needs_input" });

    expect(openTargetFor("host", "wks_1")).toEqual({ kind: "agent", agentId: "agt_waiting" });
  });

  it("a remembered terminal is kept over a newer agent", () => {
    useWorkspaceLayoutStore.getState().openTab({
      workspaceKey: LAYOUT_KEY,
      target: { kind: "terminal", terminalId: "term_1" },
      intent: "reveal",
    });
    expect(openTargetFor("host", "wks_1")).toBeNull();
  });

  it("closing the focused tab keeps the close rule's successor, not the dot's tab", () => {
    const first = openAgentTab("agt_first");
    const second = openAgentTab("agt_second");
    useWorkspaceLayoutStore.getState().closeTab(LAYOUT_KEY, second);
    expect(selectRememberedFocusedTabId(useWorkspaceLayoutStore.getState(), LAYOUT_KEY)).toBe(
      first,
    );
    expect(openTargetFor("host", "wks_1")).toBeNull();
  });

  it("closing the last tab keeps the launcher the close rule leaves, not the dot's tab", () => {
    const only = openAgentTab("agt_only");
    useWorkspaceLayoutStore.getState().closeTab(LAYOUT_KEY, only);
    expect(selectRememberedFocusedTabId(useWorkspaceLayoutStore.getState(), LAYOUT_KEY)).not.toBe(
      null,
    );
    expect(openTargetFor("host", "wks_1")).toBeNull();
  });

  it("a workspace never opened on this device lands on the dot's tab", () => {
    expect(openTargetFor("host", "wks_1")).toEqual({ kind: "agent", agentId: "agt_latest" });
  });

  it("before the layout hydrates, names no tab so the remembered one can win", () => {
    vi.spyOn(useWorkspaceLayoutStore.persist, "hasHydrated").mockReturnValue(false);
    expect(openTargetFor("host", "wks_1")).toBeNull();
  });
});
