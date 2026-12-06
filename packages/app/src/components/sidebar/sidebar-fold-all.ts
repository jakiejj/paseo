// Fold and unfold every project row in the sidebar, from the section menus, the Workspaces header
// menu, the Command Center and the keyboard. Projects default to folded, so the store keeps the
// expanded ones.
//
// The project list publishes the rows it is drawing (`publishSidebarFoldTargets`): per section, one
// entry per project row, as that row's aliases. A collapsed section, Show more while closed, and a
// section with nothing in it publish no rows, so they are outside every scope. Every question below
// reads a row's folded state through `isSectionProjectFolded`, the function the rows draw with.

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
  "projects",
];

const NO_TARGETS: SidebarFoldTargets = { favorites: [], recent: [], projects: [] };

const useSidebarFoldTargetsStore = create<{ targets: SidebarFoldTargets }>(() => ({
  targets: NO_TARGETS,
}));

/** The project list calls this with the rows it draws; returns the unpublish. */
export function publishSidebarFoldTargets(targets: SidebarFoldTargets): () => void {
  useSidebarFoldTargetsStore.setState({ targets });
  return () => {
    if (useSidebarFoldTargetsStore.getState().targets === targets) {
      useSidebarFoldTargetsStore.setState({ targets: NO_TARGETS });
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
): SidebarFoldAvailability {
  let canFold = false;
  let canUnfold = false;
  for (const section of sections) {
    for (const row of targets[section]) {
      if (isSectionProjectFolded(state, section, row)) canUnfold = true;
      else canFold = true;
    }
  }
  return { canFold, canUnfold };
}

/** Live availability for a menu: re-reads whenever the rows or the store change. */
export function useSidebarFoldAvailability(
  sections: readonly SidebarFoldSection[],
): SidebarFoldAvailability {
  const targets = useSidebarFoldTargetsStore((state) => state.targets);
  const canFold = useSidebarCollapsedSectionsStore(
    useCallback(
      (state: CollapsedProjectsState) => sidebarFoldAvailability(state, targets, sections).canFold,
      [targets, sections],
    ),
  );
  const canUnfold = useSidebarCollapsedSectionsStore(
    useCallback(
      (state: CollapsedProjectsState) =>
        sidebarFoldAvailability(state, targets, sections).canUnfold,
      [targets, sections],
    ),
  );
  return { canFold, canUnfold };
}

function readAvailability(sections: readonly SidebarFoldSection[]): SidebarFoldAvailability {
  return sidebarFoldAvailability(
    useSidebarCollapsedSectionsStore.getState(),
    useSidebarFoldTargetsStore.getState().targets,
    sections,
  );
}

/** Fold (or unfold) every row in `sections`. Rows outside them keep their state. */
export function setSidebarRowsFolded(
  sections: readonly SidebarFoldSection[],
  folded: boolean,
): void {
  const { targets } = useSidebarFoldTargetsStore.getState();
  const store = useSidebarCollapsedSectionsStore.getState();
  for (const section of sections) {
    store.setSectionProjectsFolded(section, targets[section], folded);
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
