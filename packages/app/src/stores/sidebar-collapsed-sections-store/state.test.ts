import { describe, expect, it } from "vitest";
import type { StateStorage } from "zustand/middleware";
import { createValidatedPersistStorage } from "@/storage/validated-persist-storage";
import {
  type CollapsedProjectsState,
  foldedKeysFor,
  isSectionProjectFolded,
  mergePersistedCollapsedProjects,
  PersistedCollapsedProjectsSchema,
  serializeCollapsedProjects,
  setProjectCollapsed,
  setSectionProjectExpanded,
  toggleArchivedExpanded,
  toggleProjectCollapsed,
  toggleSectionCollapsed,
  toggleSectionProjectFold,
  toggleShowAllProjects,
  toggleWorkspaceGroupCollapsed,
  toggleWorkspacesCollapsed,
} from "@/stores/sidebar-collapsed-sections-store/state";

function emptyState(): CollapsedProjectsState {
  return {
    expandedProjectKeys: new Set(),
    collapsedWorkspaceGroupKeys: new Set(),
    collapsedPinned: false,
    collapsedFavorites: false,
    collapsedRecent: false,
    collapsedFromAgents: false,
    showAllProjects: false,
    expandedFavoriteProjectKeys: new Set(),
    expandedRecentProjectKeys: new Set(),
    expandedFromAgentsProjectKeys: new Set(),
    collapsedWorkspaces: false,
    collapsedPlugins: false,
    expandedArchived: false,
  };
}

describe("projects default to folded", () => {
  it("folds every project nothing has expanded, in every section", () => {
    const state = emptyState();
    for (const section of ["favorites", "recent", "fromAgents", "projects"] as const) {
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
      collapsedWorkspaces: true,
      collapsedPlugins: false,
      expandedArchived: true,
    };
    expect(serializeCollapsedProjects(state)).toEqual({
      expandedProjectKeys: ["project-a"],
      expandedFavoriteProjectKeys: ["alpha"],
      expandedRecentProjectKeys: [],
      expandedFromAgentsProjectKeys: [],
      collapsedWorkspaceGroupKeys: ["running"],
      collapsedPinned: true,
      collapsedFavorites: false,
      collapsedRecent: false,
      collapsedFromAgents: false,
      showAllProjects: false,
      collapsedWorkspaces: true,
      collapsedPlugins: false,
      expandedArchived: true,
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

  it("restores From agents' expansions and collapse on their own", () => {
    const restored = mergePersistedCollapsedProjects(
      { expandedFromAgentsProjectKeys: ["gamma"], collapsedFromAgents: true },
      emptyState(),
    );
    expect(isSectionProjectFolded(restored, "fromAgents", ["gamma"])).toBe(false);
    expect(isSectionProjectFolded(restored, "recent", ["gamma"])).toBe(true);
    expect(restored.collapsedFromAgents).toBe(true);
    expect(toggleSectionCollapsed(restored, "fromAgents").collapsedFromAgents).toBe(false);
  });

  it("toggles and restores the Workspaces section collapse flag", () => {
    expect(toggleWorkspacesCollapsed(emptyState()).collapsedWorkspaces).toBe(true);

    const restored = mergePersistedCollapsedProjects({ collapsedWorkspaces: true }, emptyState());
    expect(restored.collapsedWorkspaces).toBe(true);
  });

  it("starts with the archived group closed and remembers that it was opened", () => {
    expect(toggleArchivedExpanded(emptyState()).expandedArchived).toBe(true);

    const restored = mergePersistedCollapsedProjects({ expandedArchived: true }, emptyState());
    expect(restored.expandedArchived).toBe(true);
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

function storedCollapsedSections(state: Record<string, unknown>) {
  const values = new Map([["sidebar-collapsed-sections", JSON.stringify({ state, version: 0 })]]);
  const backing: StateStorage = {
    getItem: (name) => values.get(name) ?? null,
    setItem: (name, value) => void values.set(name, value),
    removeItem: (name) => void values.delete(name),
  };
  return createValidatedPersistStorage(backing, PersistedCollapsedProjectsSchema);
}

async function restore(state: Record<string, unknown>): Promise<CollapsedProjectsState> {
  const stored = await storedCollapsedSections(state).getItem("sidebar-collapsed-sections");
  return mergePersistedCollapsedProjects(stored?.state, emptyState());
}

describe("sidebar collapsed sections across versions", () => {
  it("keeps what v0.20 saved, except its folded projects: status groups and Pinned", async () => {
    const restored = await restore({
      collapsedProjectKeys: ["project-a"],
      collapsedWorkspaceGroupKeys: ["done"],
      collapsedPinned: true,
    });

    expect(restored.expandedProjectKeys.size).toBe(0);
    expect(Array.from(restored.collapsedWorkspaceGroupKeys)).toEqual(["done"]);
    expect(restored.collapsedPinned).toBe(true);
    expect(restored.collapsedWorkspaces).toBe(false);
    expect(restored.expandedArchived).toBe(false);
  });

  it("keeps it all when a newer build saved a section this build does not know", async () => {
    const restored = await restore({
      expandedProjectKeys: ["project-a"],
      collapsedPinned: true,
      collapsedWorkspaces: true,
      expandedArchived: true,
      collapsedSectionFromANewerBuild: true,
    });

    expect(Array.from(restored.expandedProjectKeys)).toEqual(["project-a"]);
    expect(restored.collapsedPinned).toBe(true);
    expect(restored.collapsedWorkspaces).toBe(true);
    expect(restored.expandedArchived).toBe(true);
  });
});
