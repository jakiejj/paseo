import { beforeEach, describe, expect, it } from "vitest";
import { useSidebarCollapsedSectionsStore } from "@/stores/sidebar-collapsed-sections-store";
import {
  foldAllSidebarProjects,
  foldSidebarSectionProjects,
  hasExpandedSidebarProjects,
  hasFoldedSidebarProjects,
  registerSidebarFoldTargets,
  toggleFoldAllSidebarProjects,
  unfoldAllSidebarProjects,
} from "./sidebar-fold-all";

const store = () => useSidebarCollapsedSectionsStore.getState();
const keysOf = (set: ReadonlySet<string>) => Array.from(set).sort();

describe("fold all sidebar projects", () => {
  beforeEach(() => {
    // Projects default to folded, so a fresh store has nothing expanded.
    useSidebarCollapsedSectionsStore.setState({
      expandedProjectKeys: new Set(),
      expandedFavoriteProjectKeys: new Set(),
      expandedRecentProjectKeys: new Set(),
    });
  });

  it("starts every project folded, and reports folded projects on screen", () => {
    const unregister = registerSidebarFoldTargets(() => ({
      favorites: [["alpha"]],
      recent: [["alpha"], ["beta"]],
      projects: [["gamma"]],
    }));
    expect(hasFoldedSidebarProjects("favorites")).toBe(true);
    expect(hasExpandedSidebarProjects("favorites")).toBe(false);
    unregister();
  });

  it("unfolds every project a section shows, and leaves the other sections folded", () => {
    const unregister = registerSidebarFoldTargets(() => ({
      favorites: [["alpha"]],
      recent: [["beta"]],
      projects: [["gamma"]],
    }));
    unfoldAllSidebarProjects();
    expect(keysOf(store().expandedFavoriteProjectKeys)).toEqual(["alpha"]);
    expect(keysOf(store().expandedRecentProjectKeys)).toEqual(["beta"]);
    expect(keysOf(store().expandedProjectKeys)).toEqual(["gamma"]);
    expect(hasFoldedSidebarProjects("projects")).toBe(false);
    unregister();
  });

  it("folds one section without touching the others", () => {
    const unregister = registerSidebarFoldTargets(() => ({
      favorites: [["alpha"]],
      recent: [["beta"]],
      projects: [["gamma"]],
    }));
    unfoldAllSidebarProjects();
    foldSidebarSectionProjects("recent");
    expect(store().expandedRecentProjectKeys.size).toBe(0);
    expect(keysOf(store().expandedFavoriteProjectKeys)).toEqual(["alpha"]);
    foldAllSidebarProjects();
    expect(store().expandedFavoriteProjectKeys.size).toBe(0);
    expect(store().expandedProjectKeys.size).toBe(0);
    unregister();
  });

  it("toggles: expands everything when anything is folded, folds everything otherwise", () => {
    const unregister = registerSidebarFoldTargets(() => ({
      favorites: [["alpha"]],
      recent: [["alpha"]],
      projects: [["gamma"]],
    }));
    toggleFoldAllSidebarProjects();
    expect(hasFoldedSidebarProjects("favorites")).toBe(false);
    expect(hasFoldedSidebarProjects("projects")).toBe(false);
    toggleFoldAllSidebarProjects();
    expect(hasExpandedSidebarProjects("favorites")).toBe(false);
    expect(hasExpandedSidebarProjects("recent")).toBe(false);
    expect(hasExpandedSidebarProjects("projects")).toBe(false);
    unregister();
  });

  it("with no list mounted, a fold still clears expansions and an unfold expands nothing", () => {
    useSidebarCollapsedSectionsStore.setState({ expandedRecentProjectKeys: new Set(["x"]) });
    unfoldAllSidebarProjects();
    expect(store().expandedRecentProjectKeys.size).toBe(0);
    useSidebarCollapsedSectionsStore.setState({ expandedFavoriteProjectKeys: new Set(["y"]) });
    foldSidebarSectionProjects("favorites");
    expect(store().expandedFavoriteProjectKeys.size).toBe(0);
  });

  it("counts a project expanded under one of its aliases as expanded, as the rows do", () => {
    // The store may hold the project by its placement key only; the project is still expanded.
    useSidebarCollapsedSectionsStore.setState({
      expandedFavoriteProjectKeys: new Set(["placement"]),
    });
    const unregister = registerSidebarFoldTargets(() => ({
      favorites: [["plain", "placement"]],
      recent: [],
      projects: [],
    }));
    expect(hasFoldedSidebarProjects("favorites")).toBe(false);
    expect(hasExpandedSidebarProjects("favorites")).toBe(true);
    toggleFoldAllSidebarProjects();
    expect(keysOf(store().expandedFavoriteProjectKeys)).toEqual([]);
    unregister();
  });
});
