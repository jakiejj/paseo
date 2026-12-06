import { describe, expect, it } from "vitest";
import {
  canGoBackFromNavigationPlace,
  canTraverseNavigationHistory,
  EMPTY_NAVIGATION_HISTORY,
  findPlaceBeforeSettingsIndex,
  getCurrentNavigationPlace,
  isSameNavigationPlace,
  isSettingsPathname,
  pushNavigationPlace,
  replaceCurrentNavigationPlace,
  resolveNavigationPlace,
  traverseNavigationHistory,
  type NavigationHistoryState,
  type NavigationPlace,
} from "./model";
import { buildHostWorkspaceRoute } from "@/utils/host-routes";

function workspace(workspaceId: string, tabId: string | null = null): NavigationPlace {
  return { kind: "workspace", serverId: "srv", workspaceId, tabId };
}

function screen(pathname: string): NavigationPlace {
  return { kind: "screen", pathname, serverId: null };
}

function historyOf(...places: NavigationPlace[]): NavigationHistoryState {
  return places.reduce(
    (state, place) => pushNavigationPlace(state, place),
    EMPTY_NAVIGATION_HISTORY,
  );
}

const always = () => true;

describe("pushNavigationPlace", () => {
  it("appends places and points at the newest", () => {
    const state = historyOf(
      workspace("a", "t1"),
      workspace("b", "t2"),
      screen("/settings/general"),
    );
    expect(state.entries).toHaveLength(3);
    expect(state.index).toBe(2);
    expect(getCurrentNavigationPlace(state)).toEqual(screen("/settings/general"));
  });

  it("ignores a repeat of the current place", () => {
    const state = historyOf(workspace("a", "t1"), workspace("a", "t1"), workspace("a", "t1"));
    expect(state.entries).toEqual([workspace("a", "t1")]);
  });

  it("keeps a place that repeats an older, non-current entry", () => {
    const state = historyOf(workspace("a", "t1"), workspace("b"), workspace("a", "t1"));
    expect(state.entries).toHaveLength(3);
  });

  it("records a tab switch inside the same workspace", () => {
    const state = historyOf(workspace("a", "t1"), workspace("a", "t2"));
    expect(state.entries).toEqual([workspace("a", "t1"), workspace("a", "t2")]);
  });

  it("fills in the tab of a workspace entry that opened before its layout", () => {
    const state = historyOf(screen("/sessions"), workspace("a"), workspace("a", "t1"));
    expect(state.entries).toEqual([screen("/sessions"), workspace("a", "t1")]);
    expect(state.index).toBe(1);
  });

  it("drops forward entries on a new move", () => {
    const start = historyOf(workspace("a"), workspace("b"), workspace("c"));
    const back = traverseNavigationHistory(start, "back", always).state;
    const twiceBack = traverseNavigationHistory(back, "back", always).state;
    const state = pushNavigationPlace(twiceBack, workspace("d"));
    expect(state.entries).toEqual([workspace("a"), workspace("d")]);
    expect(state.index).toBe(1);
    expect(canTraverseNavigationHistory(state, "forward")).toBe(false);
  });

  it("caps the history and drops the oldest entries", () => {
    let state = EMPTY_NAVIGATION_HISTORY;
    for (let i = 0; i < 60; i += 1) {
      state = pushNavigationPlace(state, workspace(`w${i}`), 50);
    }
    expect(state.entries).toHaveLength(50);
    expect(state.entries[0]).toEqual(workspace("w10"));
    expect(state.index).toBe(49);
  });
});

describe("traverseNavigationHistory", () => {
  it("goes back and forward", () => {
    const start = historyOf(workspace("a"), workspace("b"), workspace("c"));
    const back = traverseNavigationHistory(start, "back", always);
    expect(back.target).toEqual(workspace("b"));
    expect(back.state.index).toBe(1);

    const forward = traverseNavigationHistory(back.state, "forward", always);
    expect(forward.target).toEqual(workspace("c"));
    expect(forward.state.index).toBe(2);
  });

  it("reports when there is nowhere to go", () => {
    const empty = EMPTY_NAVIGATION_HISTORY;
    expect(canTraverseNavigationHistory(empty, "back")).toBe(false);
    expect(canTraverseNavigationHistory(empty, "forward")).toBe(false);
    expect(traverseNavigationHistory(empty, "back", always).target).toBeNull();

    const single = historyOf(workspace("a"));
    expect(canTraverseNavigationHistory(single, "back")).toBe(false);
    expect(traverseNavigationHistory(single, "back", always)).toEqual({
      state: single,
      target: null,
    });
    expect(traverseNavigationHistory(single, "forward", always).target).toBeNull();
  });

  it("skips stale entries going back and removes them", () => {
    const start = historyOf(
      workspace("a"),
      workspace("gone-1"),
      workspace("gone-2"),
      workspace("d"),
    );
    const isAvailable = (place: NavigationPlace) =>
      !(place.kind === "workspace" && place.workspaceId.startsWith("gone"));
    const back = traverseNavigationHistory(start, "back", isAvailable);
    expect(back.target).toEqual(workspace("a"));
    expect(back.state.entries).toEqual([workspace("a"), workspace("d")]);
    expect(back.state.index).toBe(0);

    const forward = traverseNavigationHistory(back.state, "forward", isAvailable);
    expect(forward.target).toEqual(workspace("d"));
  });

  it("skips stale entries going forward and removes them", () => {
    let state = historyOf(workspace("a"), workspace("gone"), workspace("c"));
    state = traverseNavigationHistory(state, "back", always).state;
    state = traverseNavigationHistory(state, "back", always).state;
    expect(state.index).toBe(0);

    const isAvailable = (place: NavigationPlace) =>
      !(place.kind === "workspace" && place.workspaceId === "gone");
    const forward = traverseNavigationHistory(state, "forward", isAvailable);
    expect(forward.target).toEqual(workspace("c"));
    expect(forward.state.entries).toEqual([workspace("a"), workspace("c")]);
    expect(forward.state.index).toBe(1);
  });

  it("removes every stale entry and disables the direction when none is left", () => {
    const start = historyOf(workspace("gone-1"), workspace("gone-2"), workspace("c"));
    const isAvailable = (place: NavigationPlace) =>
      !(place.kind === "workspace" && place.workspaceId.startsWith("gone"));
    const back = traverseNavigationHistory(start, "back", isAvailable);
    expect(back.target).toBeNull();
    expect(back.state).toEqual({ entries: [workspace("c")], index: 0 });
    expect(canTraverseNavigationHistory(back.state, "back")).toBe(false);

    let forwardState = historyOf(workspace("a"), workspace("gone"));
    forwardState = traverseNavigationHistory(forwardState, "back", always).state;
    const forward = traverseNavigationHistory(forwardState, "forward", isAvailable);
    expect(forward.target).toBeNull();
    expect(forward.state).toEqual({ entries: [workspace("a")], index: 0 });
    expect(canTraverseNavigationHistory(forward.state, "forward")).toBe(false);
  });
});

describe("replaceCurrentNavigationPlace", () => {
  it("swaps the current entry and keeps forward entries", () => {
    let state = historyOf(workspace("a", "t1"), workspace("b"));
    state = traverseNavigationHistory(state, "back", always).state;
    state = replaceCurrentNavigationPlace(state, workspace("a", "t2"));
    expect(state.entries).toEqual([workspace("a", "t2"), workspace("b")]);
    expect(state.index).toBe(0);
  });
});

describe("resolveNavigationPlace", () => {
  it("maps a workspace route with its focused tab", () => {
    expect(
      resolveNavigationPlace({
        pathname: buildHostWorkspaceRoute("srv", "/repo/main"),
        focusedTabId: "tab-1",
        isCompact: false,
      }),
    ).toEqual({ kind: "workspace", serverId: "srv", workspaceId: "/repo/main", tabId: "tab-1" });
  });

  it("maps app-wide screens", () => {
    expect(
      resolveNavigationPlace({
        pathname: "/settings/general",
        focusedTabId: null,
        isCompact: false,
      }),
    ).toEqual(screen("/settings/general"));
    expect(
      resolveNavigationPlace({ pathname: "/sessions", focusedTabId: null, isCompact: false }),
    ).toEqual(screen("/sessions"));
    expect(
      resolveNavigationPlace({
        pathname: "/settings/hosts/srv/daemon",
        focusedTabId: null,
        isCompact: false,
      }),
    ).toEqual({ kind: "screen", pathname: "/settings/hosts/srv/daemon", serverId: "srv" });
    expect(
      resolveNavigationPlace({
        pathname: "/h/srv/plugin/p/surface",
        focusedTabId: null,
        isCompact: false,
      }),
    ).toEqual({ kind: "screen", pathname: "/h/srv/plugin/p/surface", serverId: "srv" });
  });

  it("treats the settings root as a place only on compact layouts", () => {
    expect(
      resolveNavigationPlace({ pathname: "/settings", focusedTabId: null, isCompact: false }),
    ).toBeNull();
    expect(
      resolveNavigationPlace({ pathname: "/settings", focusedTabId: null, isCompact: true }),
    ).toEqual(screen("/settings"));
  });

  it("ignores redirect and bootstrap routes", () => {
    for (const pathname of [
      "/",
      "/welcome",
      "/new",
      "/open-project",
      "/h/srv",
      "/h/srv/open-project",
      "/h/srv/agent/agent-1",
      "/h/srv/sessions",
      "/h/srv/settings",
    ]) {
      expect(resolveNavigationPlace({ pathname, focusedTabId: null, isCompact: false })).toBeNull();
    }
  });
});

describe("Back from Settings", () => {
  it("is available on Settings with nothing earlier in the history", () => {
    const history = pushNavigationPlace(EMPTY_NAVIGATION_HISTORY, screen("/settings/general"));
    expect(canTraverseNavigationHistory(history, "back")).toBe(false);
    expect(canGoBackFromNavigationPlace(history)).toBe(true);
  });

  it("is unavailable on the first workspace visited", () => {
    const history = pushNavigationPlace(EMPTY_NAVIGATION_HISTORY, workspace("a"));
    expect(canGoBackFromNavigationPlace(history)).toBe(false);
  });

  it("follows the history when there is somewhere earlier", () => {
    let history = pushNavigationPlace(EMPTY_NAVIGATION_HISTORY, workspace("a"));
    history = pushNavigationPlace(history, screen("/sessions"));
    expect(canGoBackFromNavigationPlace(history)).toBe(true);
  });
});

describe("exit from Settings", () => {
  const anyPlace = () => true;

  it("finds the nearest earlier place that is not Settings", () => {
    const state: NavigationHistoryState = {
      entries: [
        workspace("a"),
        screen("/sessions"),
        screen("/settings/general"),
        screen("/settings/hosts"),
      ],
      index: 3,
    };
    expect(findPlaceBeforeSettingsIndex(state, anyPlace)).toBe(1);
  });

  it("skips earlier places that are no longer available", () => {
    const state: NavigationHistoryState = {
      entries: [workspace("a"), workspace("gone"), screen("/settings/general")],
      index: 2,
    };
    expect(
      findPlaceBeforeSettingsIndex(
        state,
        (place) => !isSameNavigationPlace(place, workspace("gone")),
      ),
    ).toBe(0);
  });

  it("finds nothing when only Settings places come before", () => {
    const state: NavigationHistoryState = {
      entries: [screen("/settings/general"), screen("/settings/hosts")],
      index: 1,
    };
    expect(findPlaceBeforeSettingsIndex(state, anyPlace)).toBeNull();
  });

  it("finds nothing on an empty history", () => {
    expect(findPlaceBeforeSettingsIndex(EMPTY_NAVIGATION_HISTORY, anyPlace)).toBeNull();
  });
});

describe("isSettingsPathname", () => {
  it("matches the settings routes and nothing that only starts with the same letters", () => {
    expect(isSettingsPathname("/settings")).toBe(true);
    expect(isSettingsPathname("/settings/general")).toBe(true);
    expect(isSettingsPathname("/settings/hosts/srv/plugins")).toBe(true);
    expect(isSettingsPathname("/settings-old")).toBe(false);
    expect(isSettingsPathname("/h/srv/workspace/ws")).toBe(false);
  });
});
