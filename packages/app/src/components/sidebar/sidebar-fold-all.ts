// Fold and unfold every project row in the sidebar, from the section menus, the Workspaces header
// menu, the Command Center and the keyboard. Projects default to folded, so the store keeps the
// expanded ones.
//
// The project list publishes visible rows and complete section rows (`publishSidebarFoldTargets`).
// Section menus use visible rows; global actions also include groups under a collapsed Favorites,
// Recent or From agents header so unfolding the header restores its groups too. Show more while closed is out of
// scope. Every question reads row state through `isSectionProjectFolded`, the function rows use.

import { useCallback } from "react";
import { create } from "zustand";
import { recordFeatureUse } from "@/feature-usage";
import { useSidebarCollapsedSectionsStore } from "@/stores/sidebar-collapsed-sections-store";
import {
  isSectionProjectFolded,
  type CollapsedProjectsState,
  type SidebarFoldSection,
} from "@/stores/sidebar-collapsed-sections-store/state";

/** One project row, as its aliases: the store may hold the project under any of them. */
export type SidebarFoldRow = readonly string[];
export type SidebarFoldTargets = Record<SidebarFoldSection, readonly SidebarFoldRow[]>;

export const ALL_SIDEBAR_FOLD_SECTIONS: readonly SidebarFoldSection[] = [
  "favorites",
  "recent",
  "fromAgents",
  "projects",
];

const NO_TARGETS: SidebarFoldTargets = { favorites: [], recent: [], fromAgents: [], projects: [] };

/** The sections whose header Fold all and Unfold all collapse and open as well. */
type CollapsibleFoldSection = "favorites" | "recent" | "fromAgents";
/** Which of those sections has rows, so its header is on screen. */
type SectionPresence = Record<CollapsibleFoldSection, boolean>;

const COLLAPSED_FLAG = {
  favorites: "collapsedFavorites",
  recent: "collapsedRecent",
  fromAgents: "collapsedFromAgents",
} as const satisfies Record<CollapsibleFoldSection, keyof CollapsedProjectsState>;

const COLLAPSIBLE_FOLD_SECTIONS = Object.keys(COLLAPSED_FLAG) as CollapsibleFoldSection[];

const NO_SECTIONS: SectionPresence = { favorites: false, recent: false, fromAgents: false };

function presenceOf(targets: SidebarFoldTargets): SectionPresence {
  return {
    favorites: targets.favorites.length > 0,
    recent: targets.recent.length > 0,
    fromAgents: targets.fromAgents.length > 0,
  };
}

const useSidebarFoldTargetsStore = create<{
  targets: SidebarFoldTargets;
  globalTargets: SidebarFoldTargets;
  sectionPresence: SectionPresence;
}>(() => ({
  targets: NO_TARGETS,
  globalTargets: NO_TARGETS,
  sectionPresence: NO_SECTIONS,
}));

/** The project list calls this with the rows it draws; returns the unpublish. */
export function publishSidebarFoldTargets(
  targets: SidebarFoldTargets,
  globalTargets: SidebarFoldTargets = targets,
  sectionPresence: SectionPresence = presenceOf(globalTargets),
): () => void {
  useSidebarFoldTargetsStore.setState({ targets, globalTargets, sectionPresence });
  return () => {
    if (useSidebarFoldTargetsStore.getState().targets === targets) {
      useSidebarFoldTargetsStore.setState({
        targets: NO_TARGETS,
        globalTargets: NO_TARGETS,
        sectionPresence: NO_SECTIONS,
      });
    }
  };
}

export interface SidebarFoldAvailability {
  /** A row in scope is expanded: Fold all has something to do. */
  canFold: boolean;
  /** A row in scope is folded: Unfold all has something to do. */
  canUnfold: boolean;
}

/** What Fold all and Unfold all would do over `sections`, from the rows and the store. */
export function sidebarFoldAvailability(
  state: CollapsedProjectsState,
  targets: SidebarFoldTargets,
  sections: readonly SidebarFoldSection[],
  sectionPresence: SectionPresence = presenceOf(targets),
): SidebarFoldAvailability {
  let canFold = false;
  let canUnfold = false;
  for (const section of sections) {
    for (const row of targets[section]) {
      if (isSectionProjectFolded(state, section, row)) canUnfold = true;
      else canFold = true;
    }
  }
  if (ALL_SIDEBAR_FOLD_SECTIONS.every((section) => sections.includes(section))) {
    for (const section of COLLAPSIBLE_FOLD_SECTIONS) {
      if (!sectionPresence[section]) continue;
      if (state[COLLAPSED_FLAG[section]]) canUnfold = true;
      else canFold = true;
    }
  }
  return { canFold, canUnfold };
}

/** Live availability for a menu: re-reads whenever the rows or the store change. */
export function useSidebarFoldAvailability(
  sections: readonly SidebarFoldSection[],
): SidebarFoldAvailability {
  const published = useSidebarFoldTargetsStore();
  const global = ALL_SIDEBAR_FOLD_SECTIONS.every((section) => sections.includes(section));
  const targets = global ? published.globalTargets : published.targets;
  const canFold = useSidebarCollapsedSectionsStore(
    useCallback(
      (state: CollapsedProjectsState) =>
        sidebarFoldAvailability(state, targets, sections, published.sectionPresence).canFold,
      [targets, sections, published.sectionPresence],
    ),
  );
  const canUnfold = useSidebarCollapsedSectionsStore(
    useCallback(
      (state: CollapsedProjectsState) =>
        sidebarFoldAvailability(state, targets, sections, published.sectionPresence).canUnfold,
      [targets, sections, published.sectionPresence],
    ),
  );
  return { canFold, canUnfold };
}

function readAvailability(sections: readonly SidebarFoldSection[]): SidebarFoldAvailability {
  const published = useSidebarFoldTargetsStore.getState();
  const global = ALL_SIDEBAR_FOLD_SECTIONS.every((section) => sections.includes(section));
  return sidebarFoldAvailability(
    useSidebarCollapsedSectionsStore.getState(),
    global ? published.globalTargets : published.targets,
    sections,
    published.sectionPresence,
  );
}

/** Fold (or unfold) every row in `sections`. Rows outside them keep their state. */
export function setSidebarRowsFolded(
  sections: readonly SidebarFoldSection[],
  folded: boolean,
): void {
  const published = useSidebarFoldTargetsStore.getState();
  const global = ALL_SIDEBAR_FOLD_SECTIONS.every((section) => sections.includes(section));
  const targets = global ? published.globalTargets : published.targets;
  const store = useSidebarCollapsedSectionsStore.getState();
  for (const section of sections) {
    store.setSectionProjectsFolded(section, targets[section], folded);
  }
  if (global) {
    useSidebarCollapsedSectionsStore.setState({
      collapsedFavorites: folded && published.sectionPresence.favorites,
      collapsedRecent: folded && published.sectionPresence.recent,
      collapsedFromAgents: folded && published.sectionPresence.fromAgents,
    });
  }
}

export function foldAllSidebarProjects(): void {
  recordFeatureUse("sidebar.foldAll");
  setSidebarRowsFolded(ALL_SIDEBAR_FOLD_SECTIONS, true);
}

export function unfoldAllSidebarProjects(): void {
  recordFeatureUse("sidebar.unfoldAll");
  setSidebarRowsFolded(ALL_SIDEBAR_FOLD_SECTIONS, false);
}

/** Unfolds every row when any is folded; otherwise folds them all. */
export function toggleFoldAllSidebarProjects(): void {
  const { canUnfold } = readAvailability(ALL_SIDEBAR_FOLD_SECTIONS);
  setSidebarRowsFolded(ALL_SIDEBAR_FOLD_SECTIONS, !canUnfold);
}
