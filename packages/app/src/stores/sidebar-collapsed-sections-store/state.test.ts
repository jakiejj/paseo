import { describe, expect, it } from "vitest";
import {
  type CollapsedProjectsState,
  mergePersistedCollapsedProjects,
  serializeCollapsedProjects,
  setProjectCollapsed,
  toggleProjectCollapsed,
  toggleSectionCollapsed,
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
    };

    expect(serializeCollapsedProjects(state)).toEqual({
      collapsedProjectKeys: ["project-a", "project-b"],
      collapsedWorkspaceGroupKeys: ["running"],
      collapsedPinned: true,
      collapsedFavorites: false,
      collapsedRecent: true,
      showAllProjects: true,
    });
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
