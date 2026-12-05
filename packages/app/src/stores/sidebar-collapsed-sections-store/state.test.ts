import { describe, expect, it } from "vitest";
import {
  type CollapsedProjectsState,
  mergePersistedCollapsedProjects,
  serializeCollapsedProjects,
  setProjectCollapsed,
  toggleProjectCollapsed,
  toggleSectionCollapsed,
  setSectionProjectFolds,
  toggleSectionProjectFold,
  toggleShowAllProjects,
  toggleWorkspaceGroupCollapsed,
} from "@/stores/sidebar-collapsed-sections-store/state";

function emptyState(): CollapsedProjectsState {
  return {
    collapsedProjectKeys: new Set(),
    collapsedWorkspaceGroupKeys: new Set(),
    collapsedPinned: false,
    collapsedFavorites: false,
    collapsedRecent: false,
    showAllProjects: false,
    foldedFavoriteProjectKeys: new Set(),
    foldedRecentProjectKeys: new Set(),
  };
}

describe("sidebar collapsed projects transitions", () => {
  it("tracks collapsed project keys as a Set", () => {
    let state = emptyState();

    state = setProjectCollapsed(state, "project-a", true);
    state = toggleProjectCollapsed(state, "project-b");
    state = toggleProjectCollapsed(state, "project-a");
    state = toggleWorkspaceGroupCollapsed(state, "running");

    expect(Array.from(state.collapsedProjectKeys)).toEqual(["project-b"]);
    expect(Array.from(state.collapsedWorkspaceGroupKeys)).toEqual(["running"]);
  });

  it("serializes collapsed project keys for preference storage", () => {
    const state: CollapsedProjectsState = {
      collapsedProjectKeys: new Set(["project-a", "project-b"]),
      collapsedWorkspaceGroupKeys: new Set(["running"]),
      collapsedPinned: true,
      collapsedFavorites: false,
      collapsedRecent: true,
      showAllProjects: true,
      foldedFavoriteProjectKeys: new Set(["alpha"]),
      foldedRecentProjectKeys: new Set(),
    };

    expect(serializeCollapsedProjects(state)).toEqual({
      collapsedProjectKeys: ["project-a", "project-b"],
      collapsedWorkspaceGroupKeys: ["running"],
      collapsedPinned: true,
      collapsedFavorites: false,
      collapsedRecent: true,
      showAllProjects: true,
      foldedFavoriteProjectKeys: ["alpha"],
      foldedRecentProjectKeys: [],
    });
  });

  it("folds a project inside one section without folding it in the other", () => {
    const folded = toggleSectionProjectFold(emptyState(), "favorites", "alpha");
    expect(Array.from(folded.foldedFavoriteProjectKeys)).toEqual(["alpha"]);
    expect(folded.foldedRecentProjectKeys.has("alpha")).toBe(false);
    const unfolded = toggleSectionProjectFold(folded, "favorites", "alpha");
    expect(unfolded.foldedFavoriteProjectKeys.size).toBe(0);
  });

  it("restores folds per section and keeps the rest when the stored value has none", () => {
    const restored = mergePersistedCollapsedProjects(
      { foldedRecentProjectKeys: ["beta"] },
      emptyState(),
    );
    expect(Array.from(restored.foldedRecentProjectKeys)).toEqual(["beta"]);
    expect(restored.foldedFavoriteProjectKeys.size).toBe(0);
  });

  it("toggles and restores each section's collapse flag on its own", () => {
    const toggled = toggleSectionCollapsed(emptyState(), "pinned");
    expect(toggled.collapsedPinned).toBe(true);
    expect(toggleSectionCollapsed(emptyState(), "favorites").collapsedFavorites).toBe(true);
    const recent = toggleSectionCollapsed(emptyState(), "recent");
    expect([recent.collapsedPinned, recent.collapsedFavorites, recent.collapsedRecent]).toEqual([
      false,
      false,
      true,
    ]);

    const restored = mergePersistedCollapsedProjects(
      { collapsedPinned: true, collapsedRecent: true },
      emptyState(),
    );
    expect(restored.collapsedPinned).toBe(true);
    expect(restored.collapsedFavorites).toBe(false);
    expect(restored.collapsedRecent).toBe(true);
  });

  it("hides the project groups until Show more, and restores the choice", () => {
    expect(emptyState().showAllProjects).toBe(false);
    expect(toggleShowAllProjects(emptyState()).showAllProjects).toBe(true);
    expect(
      mergePersistedCollapsedProjects({ showAllProjects: true }, emptyState()).showAllProjects,
    ).toBe(true);
  });

  it("rejects the complete value when a persisted project key is invalid", () => {
    const restored = mergePersistedCollapsedProjects(
      { collapsedProjectKeys: ["project-a", "project-b", 42] },
      emptyState(),
    );

    expect(Array.from(restored.collapsedProjectKeys)).toEqual([]);
    expect(Array.from(restored.collapsedWorkspaceGroupKeys)).toEqual([]);
  });

  it("keeps the existing state object when persisted preferences do not change collapsed keys", () => {
    const currentState = emptyState();

    expect(mergePersistedCollapsedProjects(undefined, currentState)).toBe(currentState);
    expect(mergePersistedCollapsedProjects({}, currentState)).toBe(currentState);
    expect(mergePersistedCollapsedProjects({ collapsedProjectKeys: [] }, currentState)).toBe(
      currentState,
    );
  });
});

describe("setSectionProjectFolds", () => {
  it("replaces one section's folds; an empty list unfolds only that section", () => {
    const base = { ...emptyState(), foldedRecentProjectKeys: new Set(["beta"]) };
    const folded = setSectionProjectFolds(base, "favorites", ["alpha", "gamma"]);
    expect(Array.from(folded.foldedFavoriteProjectKeys)).toEqual(["alpha", "gamma"]);
    expect(Array.from(folded.foldedRecentProjectKeys)).toEqual(["beta"]);
    const unfolded = setSectionProjectFolds(folded, "favorites", []);
    expect(unfolded.foldedFavoriteProjectKeys.size).toBe(0);
    expect(Array.from(unfolded.foldedRecentProjectKeys)).toEqual(["beta"]);
  });

  it("folds the Show more projects through their own set", () => {
    const folded = setSectionProjectFolds(emptyState(), "projects", ["alpha"]);
    expect(Array.from(folded.collapsedProjectKeys)).toEqual(["alpha"]);
  });
});
