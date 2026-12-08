import { beforeEach, describe, expect, it, vi } from "vitest";
import { backFromUnavailableHostRoute, traverseNavigationHistoryNow } from "./runtime";
import { navigationHistoryStore } from "./store";
import { EMPTY_NAVIGATION_HISTORY, type NavigationPlace } from "./model";

const { router, getSnapshot, getState, getWorkspaceTabs, navigateToWorkspace, revealWorkspaceTab } =
  vi.hoisted(() => ({
    router: { canGoBack: vi.fn(), back: vi.fn(), replace: vi.fn() },
    getSnapshot: vi.fn(),
    getState: vi.fn(),
    getWorkspaceTabs: vi.fn(),
    navigateToWorkspace: vi.fn(),
    revealWorkspaceTab: vi.fn(),
  }));

vi.mock("expo-router", () => ({ router }));
vi.mock("@/runtime/host-runtime", () => ({ getHostRuntimeStore: () => ({ getSnapshot }) }));
vi.mock("@/stores/navigation-active-workspace-store", () => ({ navigateToWorkspace }));
vi.mock("@/stores/session-store", () => ({ useSessionStore: { getState } }));
vi.mock("@/stores/workspace-layout-store", () => ({
  useWorkspaceLayoutStore: { getState: () => ({ getWorkspaceTabs }) },
}));
vi.mock("@/workspace-tabs/navigation", () => ({ revealWorkspaceTab }));
vi.mock("@/navigation/settings-navigation", () => ({ returnFromSettings: vi.fn() }));

const previous: NavigationPlace = {
  kind: "workspace",
  serverId: "previous-host",
  workspaceId: "previous-workspace",
  tabId: "previous-tab",
};
const unavailable: NavigationPlace = {
  kind: "workspace",
  serverId: "unavailable-host",
  workspaceId: "unavailable-workspace",
  tabId: null,
};

function seedHistory() {
  navigationHistoryStore.store.setState({
    history: { entries: [previous, unavailable], index: 1 },
  });
}

describe("Back from an unavailable host route", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    navigationHistoryStore.observe(null);
    navigationHistoryStore.store.setState({ history: EMPTY_NAVIGATION_HISTORY });
  });

  it("restores the same previous agent tab as the top-bar Back button", () => {
    getSnapshot.mockReturnValue({ connectionStatus: "online" });
    getState.mockReturnValue({
      sessions: {
        "previous-host": {
          workspaces: new Map([["previous-workspace", { id: "previous-workspace" }]]),
          agents: new Map(),
        },
      },
    });
    getWorkspaceTabs.mockReturnValue([
      { tabId: "previous-tab", target: { kind: "agent", agentId: "previous-agent" } },
    ]);
    router.canGoBack.mockReturnValue(true);

    seedHistory();
    traverseNavigationHistoryNow("back");
    expect(navigateToWorkspace).toHaveBeenCalledWith({
      serverId: "previous-host",
      workspaceId: "previous-workspace",
    });
    expect(revealWorkspaceTab).toHaveBeenCalledWith(expect.any(String), "previous-tab");
    const headerWorkspaceCalls = [...navigateToWorkspace.mock.calls];
    const headerTabCalls = [...revealWorkspaceTab.mock.calls];

    navigateToWorkspace.mockClear();
    revealWorkspaceTab.mockClear();
    seedHistory();
    backFromUnavailableHostRoute("unavailable-host");

    expect(navigateToWorkspace.mock.calls).toEqual(headerWorkspaceCalls);
    expect(revealWorkspaceTab.mock.calls).toEqual(headerTabCalls);
    expect(navigationHistoryStore.store.getState().history.index).toBe(0);
    expect(router.canGoBack).not.toHaveBeenCalled();
  });

  it("falls back to Expo Back when the app history has no available destination", () => {
    seedHistory();
    router.canGoBack.mockReturnValue(true);

    backFromUnavailableHostRoute("unavailable-host");

    expect(router.back).toHaveBeenCalledOnce();
    expect(router.replace).not.toHaveBeenCalled();
    expect(navigateToWorkspace).not.toHaveBeenCalled();
  });

  it.each([
    ["unavailable-host", "/h/unavailable-host"],
    ["", "/"],
  ])("uses the root route for host %j when neither history has a destination", (serverId, root) => {
    router.canGoBack.mockReturnValue(false);

    backFromUnavailableHostRoute(serverId);

    expect(router.replace).toHaveBeenCalledWith(root);
    expect(router.back).not.toHaveBeenCalled();
  });
});
