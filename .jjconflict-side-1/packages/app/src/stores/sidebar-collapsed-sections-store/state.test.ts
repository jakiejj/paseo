import { describe, expect, it } from "vitest";
import {
  type CollapsedProjectsState,
  foldedKeysFor,
  isSectionProjectFolded,
  mergePersistedCollapsedProjects,
  serializeCollapsedProjects,
  setProjectCollapsed,
  setSectionProjectExpanded,
  toggleProjectCollapsed,
  toggleSectionCollapsed,
  toggleSectionProjectFold,
  toggleShowAllProjects,
  toggleWorkspaceGroupCollapsed,
} from "@/stores/sidebar-collapsed-sections-store/state";

function emptyState(): CollapsedProjectsState {
  return {
    expandedProjectKeys: new Set(),
    collapsedWorkspaceGroupKeys: new Set(),
    collapsedPinned: false,
    collapsedFavorites: false,
    collapsedRecent: false,
    showAllProjects: false,
    expandedFavoriteProjectKeys: new Set(),
    expandedRecentProjectKeys: new Set(),
  };
}

describe("projects default to folded", () => {
  it("folds every project nothing has expanded, in every section", () => {
    const state = emptyState();
    for (const section of ["favorites", "recent", "projects"] as const) {
      expect(isSectionProjectFolded(state, section, ["alpha"])).toBe(true);
    }
    expect(
      Array.from(
        foldedKeysFor(state.expandedProjectKeys, [
          { viewKey: "alpha", aliases: ["alpha"] },
          { viewKey: "beta", aliases: ["beta"] },
        ]),
      ),
    ).toEqual(["alpha", "beta"]);
  });

  it("finds an expansion saved under an older alias of the group", () => {
    const expanded = toggleSectionProjectFold(emptyState(), "favorites", ["root:r1"]);
    expect(isSectionProjectFolded(expanded, "favorites", ["remote:a/app", "root:r1"])).toBe(false);
    const folded = toggleSectionProjectFold(expanded, "favorites", ["remote:a/app", "root:r1"]);
    expect(folded.expandedFavoriteProjectKeys.size).toBe(0);
  });

  it("keeps only the expanded projects folded-free, and only in their section", () => {
    const expanded = toggleSectionProjectFold(emptyState(), "favorites", ["alpha"]);
    expect(isSectionProjectFolded(expanded, "favorites", ["alpha"])).toBe(false);
    expect(isSectionProjectFolded(expanded, "recent", ["alpha"])).toBe(true);
    expect(isSectionProjectFolded(expanded, "projects", ["alpha"])).toBe(true);
    const back = toggleSectionProjectFold(expanded, "favorites", ["alpha"]);
    expect(isSectionProjectFolded(back, "favorites", ["alpha"])).toBe(true);
  });

  it("sets a section's expansions, and an empty list folds the whole section", () => {
    const expanded = setSectionProjectExpanded(emptyState(), "recent", ["alpha", "gamma"]);
    expect(isSectionProjectFolded(expanded, "recent", ["beta"])).toBe(true);
    expect(isSectionProjectFolded(expanded, "recent", ["gamma"])).toBe(false);
    const folded = setSectionProjectExpanded(expanded, "recent", []);
    expect(folded.expandedRecentProjectKeys.size).toBe(0);
  });

  it("Show more toggles and sets its projects the same way", () => {
    const toggled = toggleProjectCollapsed(emptyState(), ["alpha"]);
    expect(toggled.expandedProjectKeys.has("alpha")).toBe(true);
    const expanded = setProjectCollapsed(emptyState(), ["alpha"], false);
    expect(expanded.expandedProjectKeys.has("alpha")).toBe(true);
    expect(setProjectCollapsed(expanded, ["alpha"], true).expandedProjectKeys.size).toBe(0);
  });
});

describe("section and group flags", () => {
  it("toggles each section's flag on its own", () => {
    expect(toggleSectionCollapsed(emptyState(), "pinned").collapsedPinned).toBe(true);
    expect(toggleSectionCollapsed(emptyState(), "favorites").collapsedFavorites).toBe(true);
    expect(toggleSectionCollapsed(emptyState(), "recent").collapsedRecent).toBe(true);
    expect(toggleShowAllProjects(emptyState()).showAllProjects).toBe(true);
    expect(
      toggleWorkspaceGroupCollapsed(emptyState(), "running").collapsedWorkspaceGroupKeys,
    ).toEqual(new Set(["running"]));
  });
});

describe("persistence", () => {
  it("serializes expansions for storage", () => {
    const state: CollapsedProjectsState = {
      ...emptyState(),
      expandedProjectKeys: new Set(["project-a"]),
      collapsedWorkspaceGroupKeys: new Set(["running"]),
      collapsedPinned: true,
      expandedFavoriteProjectKeys: new Set(["alpha"]),
      expandedRecentProjectKeys: new Set(),
    };
    expect(serializeCollapsedProjects(state)).toEqual({
      expandedProjectKeys: ["project-a"],
      expandedFavoriteProjectKeys: ["alpha"],
      expandedRecentProjectKeys: [],
      collapsedWorkspaceGroupKeys: ["running"],
      collapsedPinned: true,
      collapsedFavorites: false,
      collapsedRecent: false,
      showAllProjects: false,
    });
  });

  it("restores expansions per section", () => {
    const restored = mergePersistedCollapsedProjects(
      { expandedRecentProjectKeys: ["beta"] },
      emptyState(),
    );
    expect(Array.from(restored.expandedRecentProjectKeys)).toEqual(["beta"]);
    expect(restored.expandedFavoriteProjectKeys.size).toBe(0);
    expect(isSectionProjectFolded(restored, "recent", ["beta"])).toBe(false);
  });

  it("does not read a save from before folding was the default, so every project starts folded", () => {
    // That save's lists are the folded projects; reading them as expanded would flip them.
    const restored = mergePersistedCollapsedProjects(
      { collapsedProjectKeys: ["alpha"], foldedFavoriteProjectKeys: ["alpha"] },
      emptyState(),
    );
    expect(restored.expandedProjectKeys.size).toBe(0);
    expect(restored.expandedFavoriteProjectKeys.size).toBe(0);
    expect(isSectionProjectFolded(restored, "favorites", ["alpha"])).toBe(true);
  });

  it("rejects the whole value when a persisted key is invalid", () => {
    const restored = mergePersistedCollapsedProjects(
      { expandedProjectKeys: ["a", 42] },
      emptyState(),
    );
    expect(restored.expandedProjectKeys.size).toBe(0);
  });
});
