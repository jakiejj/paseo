import { beforeEach, describe, expect, it } from "vitest";
import { useSidebarCollapsedSectionsStore } from "@/stores/sidebar-collapsed-sections-store";
import {
  foldAllSidebarProjects,
  hasFoldedSidebarProjects,
  registerSidebarFoldTargets,
  toggleFoldAllSidebarProjects,
  unfoldAllSidebarProjects,
  unfoldSidebarSectionProjects,
  foldSidebarSectionProjects,
} from "./sidebar-fold-all";

const store = () => useSidebarCollapsedSectionsStore.getState();
const keysOf = (set: ReadonlySet<string>) => Array.from(set).sort();

describe("fold all sidebar projects", () => {
  beforeEach(() => {
    useSidebarCollapsedSectionsStore.setState({
      collapsedProjectKeys: new Set(),
      foldedFavoriteProjectKeys: new Set(),
      foldedRecentProjectKeys: new Set(),
    });
  });

  it("folds every project on screen in every section", () => {
    const unregister = registerSidebarFoldTargets(() => ({
      favorites: ["alpha"],
      recent: ["alpha", "beta"],
      projects: ["gamma"],
    }));
    foldAllSidebarProjects();
    expect(keysOf(store().foldedFavoriteProjectKeys)).toEqual(["alpha"]);
    expect(keysOf(store().foldedRecentProjectKeys)).toEqual(["alpha", "beta"]);
    expect(keysOf(store().collapsedProjectKeys)).toEqual(["gamma"]);
    unregister();
  });

  it("unfolds every section, and one section alone unfolds only itself", () => {
    const unregister = registerSidebarFoldTargets(() => ({
      favorites: ["alpha"],
      recent: ["beta"],
      projects: ["gamma"],
    }));
    foldAllSidebarProjects();
    unfoldSidebarSectionProjects("recent");
    expect(store().foldedRecentProjectKeys.size).toBe(0);
    expect(keysOf(store().foldedFavoriteProjectKeys)).toEqual(["alpha"]);
    unfoldAllSidebarProjects();
    expect(store().foldedFavoriteProjectKeys.size).toBe(0);
    expect(store().collapsedProjectKeys.size).toBe(0);
    unregister();
  });

  it("toggles: unfolds when anything is folded, folds on screen otherwise", () => {
    const unregister = registerSidebarFoldTargets(() => ({
      favorites: ["alpha"],
      recent: ["alpha"],
      projects: ["gamma"],
    }));
    toggleFoldAllSidebarProjects();
    expect(hasFoldedSidebarProjects("favorites")).toBe(true);
    expect(hasFoldedSidebarProjects("projects")).toBe(true);
    toggleFoldAllSidebarProjects();
    expect(hasFoldedSidebarProjects("favorites")).toBe(false);
    expect(hasFoldedSidebarProjects("recent")).toBe(false);
    expect(hasFoldedSidebarProjects("projects")).toBe(false);
    unregister();
  });

  it("folds nothing without a mounted list, but unfolds still clear", () => {
    foldSidebarSectionProjects("favorites");
    expect(store().foldedFavoriteProjectKeys.size).toBe(0);
    useSidebarCollapsedSectionsStore.setState({ foldedRecentProjectKeys: new Set(["x"]) });
    unfoldAllSidebarProjects();
    expect(store().foldedRecentProjectKeys.size).toBe(0);
  });
});
