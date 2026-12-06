import { beforeEach, describe, expect, it, vi } from "vitest";

const pure = vi.hoisted(() => ({
  navigateToWorkspace: vi.fn((_input: unknown, _deps?: unknown) => "tab-1"),
  navigateToLastWorkspace: vi.fn((_deps?: unknown) => true),
  openTargetFor: vi.fn((_serverId: string, _workspaceId: string) => null as unknown),
}));

vi.mock("./open-target", () => ({
  openTargetFor: pure.openTargetFor,
  drivingAgentTarget: vi.fn(),
}));

vi.mock("./navigation", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./navigation")>()),
  navigateToWorkspace: pure.navigateToWorkspace,
  navigateToLastWorkspace: pure.navigateToLastWorkspace,
}));

import { navigateToLastWorkspace, navigateToWorkspace } from "./index";
import { markUserWorkspaceSelection, takeUserWorkspaceSelection } from "./user-open";

const NOW = 1_000_000;

/** The input the pure navigation received on its last call. */
function lastNavigatedInput(): { target?: unknown } | undefined {
  const calls = pure.navigateToWorkspace.mock.calls as unknown as [{ target?: unknown }][];
  return calls.at(-1)?.[0];
}

describe("user workspace selections", () => {
  it("counts a fresh pick once, for that workspace only", () => {
    markUserWorkspaceSelection("host-a", "w1", NOW);
    expect(takeUserWorkspaceSelection("host-a", "other", NOW + 1)).toBe(false);
    expect(takeUserWorkspaceSelection("host-b", "w1", NOW + 1)).toBe(false);
    expect(takeUserWorkspaceSelection("host-a", "w1", NOW + 1)).toBe(true);
    // Consumed: a re-selection of the same workspace (reconnect) does not count again.
    expect(takeUserWorkspaceSelection("host-a", "w1", NOW + 2)).toBe(false);
  });

  it("expires a pick that the selection never took", () => {
    markUserWorkspaceSelection("host-a", "w1", NOW);
    expect(takeUserWorkspaceSelection("host-a", "w1", NOW + 6_000)).toBe(false);
  });
});

describe("the navigation entry points", () => {
  beforeEach(() => {
    pure.navigateToWorkspace.mockClear();
    pure.navigateToLastWorkspace.mockClear();
    pure.openTargetFor.mockClear();
  });

  it("a sidebar or command center pick lands on the dot's agent tab", () => {
    pure.openTargetFor.mockReturnValueOnce({ kind: "agent", agentId: "agt_1" } as never);
    navigateToWorkspace({ serverId: "host-a", workspaceId: "w1", openOnDrivingTab: true });
    expect(lastNavigatedInput()).toMatchObject({
      target: { kind: "agent", agentId: "agt_1" },
    });
  });

  it("an explicit tab target still wins over the dot's agent", () => {
    pure.openTargetFor.mockReturnValueOnce({ kind: "agent", agentId: "agt_1" } as never);
    navigateToWorkspace({
      serverId: "host-a",
      workspaceId: "w1",
      openOnDrivingTab: true,
      target: { kind: "terminal", terminalId: "t9" },
    });
    expect(lastNavigatedInput()).toMatchObject({
      target: { kind: "terminal", terminalId: "t9" },
    });
    expect(pure.openTargetFor).not.toHaveBeenCalled();
  });

  it("history and other callers without the flag keep the remembered tab", () => {
    navigateToWorkspace({ serverId: "host-a", workspaceId: "w1" });
    expect(lastNavigatedInput()?.target).toBeUndefined();
    expect(pure.openTargetFor).not.toHaveBeenCalled();
  });

  it("the launch restore keeps the remembered tab", () => {
    navigateToLastWorkspace();
    expect(pure.navigateToLastWorkspace).toHaveBeenCalledTimes(1);
    expect(pure.openTargetFor).not.toHaveBeenCalled();
  });

  it("a user pick through navigateToWorkspace counts as an open", () => {
    navigateToWorkspace({ serverId: "host-a", workspaceId: "w1" } as never);
    expect(pure.navigateToWorkspace).toHaveBeenCalledTimes(1);
    expect(takeUserWorkspaceSelection("host-a", "w1")).toBe(true);
  });

  it("the launch restore through navigateToLastWorkspace does not count", () => {
    navigateToLastWorkspace();
    expect(pure.navigateToLastWorkspace).toHaveBeenCalledTimes(1);
    expect(takeUserWorkspaceSelection("host-a", "w1")).toBe(false);
  });
});
