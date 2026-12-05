import { beforeEach, describe, expect, it, vi } from "vitest";

const pure = vi.hoisted(() => ({
  navigateToWorkspace: vi.fn(() => "tab-1"),
  navigateToLastWorkspace: vi.fn(() => true),
}));

vi.mock("./navigation", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./navigation")>()),
  navigateToWorkspace: pure.navigateToWorkspace,
  navigateToLastWorkspace: pure.navigateToLastWorkspace,
}));

import { navigateToLastWorkspace, navigateToWorkspace } from "./index";
import { markUserWorkspaceSelection, takeUserWorkspaceSelection } from "./user-open";

const NOW = 1_000_000;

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
