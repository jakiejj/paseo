import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useSidebarCollapsedSectionsStore } from "@/stores/sidebar-collapsed-sections-store";

vi.mock("@react-native-async-storage/async-storage", () => ({
  default: {
    getItem: async () => null,
    setItem: async () => undefined,
    removeItem: async () => undefined,
  },
}));
import {
  ALL_SIDEBAR_FOLD_SECTIONS,
  foldAllSidebarProjects,
  publishSidebarFoldTargets,
  setSidebarRowsFolded,
  sidebarFoldAvailability,
  toggleFoldAllSidebarProjects,
  unfoldAllSidebarProjects,
  type SidebarFoldTargets,
} from "./sidebar-fold-all";

const store = () => useSidebarCollapsedSectionsStore.getState();
const keysOf = (set: ReadonlySet<string>) => Array.from(set).sort();

const TARGETS: SidebarFoldTargets = {
  favorites: [["alpha", "alpha-placement"]],
  recent: [["alpha", "alpha-placement"], ["beta"]],
  fromAgents: [["delta"]],
  projects: [["gamma"]],
};

function availability(targets: SidebarFoldTargets, sections = ALL_SIDEBAR_FOLD_SECTIONS) {
  return sidebarFoldAvailability(store(), targets, sections);
}

describe("fold all sidebar projects", () => {
  let unpublish: (() => void) | null = null;

  beforeEach(() => {
    // Projects default to folded, so a fresh store has nothing expanded.
    useSidebarCollapsedSectionsStore.setState({
      expandedProjectKeys: new Set(),
      expandedFavoriteProjectKeys: new Set(),
      expandedRecentProjectKeys: new Set(),
      expandedFromAgentsProjectKeys: new Set(),
      collapsedFavorites: false,
      collapsedRecent: false,
      collapsedFromAgents: false,
    });
  });

  afterEach(() => {
    unpublish?.();
    unpublish = null;
  });

  it("counts open Favorites and Recent headers as foldable", () => {
    expect(availability(TARGETS)).toEqual({ canFold: true, canUnfold: true });
  });

  it("has nothing to do over no rows", () => {
    const none: SidebarFoldTargets = { favorites: [], recent: [], fromAgents: [], projects: [] };
    expect(availability(none)).toEqual({ canFold: false, canUnfold: false });
  });

  it("reads a project expanded under any alias as expanded, per section", () => {
    useSidebarCollapsedSectionsStore.setState({
      expandedFavoriteProjectKeys: new Set(["alpha-placement"]),
    });
    expect(availability(TARGETS, ["favorites"])).toEqual({ canFold: true, canUnfold: false });
    expect(availability(TARGETS, ["recent"])).toEqual({ canFold: false, canUnfold: true });
  });

  it("unfolds and folds only the published rows, under every alias", () => {
    useSidebarCollapsedSectionsStore.setState({
      expandedRecentProjectKeys: new Set(["off-screen"]),
    });
    unpublish = publishSidebarFoldTargets(TARGETS);
    unfoldAllSidebarProjects();
    expect(keysOf(store().expandedFavoriteProjectKeys)).toEqual(["alpha", "alpha-placement"]);
    expect(keysOf(store().expandedRecentProjectKeys)).toEqual([
      "alpha",
      "alpha-placement",
      "beta",
      "off-screen",
    ]);
    expect(availability(TARGETS)).toEqual({ canFold: true, canUnfold: false });
    foldAllSidebarProjects();
    expect(keysOf(store().expandedRecentProjectKeys)).toEqual(["off-screen"]);
    expect(availability(TARGETS)).toEqual({ canFold: false, canUnfold: true });
  });

  it("a section's fold leaves the other sections alone", () => {
    unpublish = publishSidebarFoldTargets(TARGETS);
    unfoldAllSidebarProjects();
    setSidebarRowsFolded(["recent"], true);
    expect(store().expandedRecentProjectKeys.size).toBe(0);
    expect(keysOf(store().expandedFavoriteProjectKeys)).toEqual(["alpha", "alpha-placement"]);
  });

  it("toggles: unfolds while any row is folded, folds once none is", () => {
    unpublish = publishSidebarFoldTargets(TARGETS);
    useSidebarCollapsedSectionsStore.setState({ expandedFavoriteProjectKeys: new Set(["alpha"]) });
    toggleFoldAllSidebarProjects();
    expect(availability(TARGETS)).toEqual({ canFold: true, canUnfold: false });
    toggleFoldAllSidebarProjects();
    expect(availability(TARGETS)).toEqual({ canFold: false, canUnfold: true });
  });

  it("global Fold all and Unfold all also persist the section headers' state", () => {
    unpublish = publishSidebarFoldTargets(TARGETS);
    foldAllSidebarProjects();
    expect(store()).toMatchObject({
      collapsedFavorites: true,
      collapsedRecent: true,
      collapsedFromAgents: true,
    });
    expect(availability(TARGETS)).toEqual({ canFold: false, canUnfold: true });

    unfoldAllSidebarProjects();
    expect(store()).toMatchObject({
      collapsedFavorites: false,
      collapsedRecent: false,
      collapsedFromAgents: false,
    });
    expect(keysOf(store().expandedFromAgentsProjectKeys)).toEqual(["delta"]);
    expect(availability(TARGETS)).toEqual({ canFold: true, canUnfold: false });
    expect(keysOf(store().expandedFavoriteProjectKeys)).toEqual(["alpha", "alpha-placement"]);
    expect(keysOf(store().expandedRecentProjectKeys)).toEqual(["alpha", "alpha-placement", "beta"]);
  });
});
