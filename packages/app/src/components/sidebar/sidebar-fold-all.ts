// Fold and unfold every project in the sidebar, from the section menus, the Command Center and the
// keyboard. The project list registers what it is showing (`registerSidebarFoldTargets`), so a fold
// acts on the projects on screen; an unfold clears every section and needs no list.

import { useSidebarCollapsedSectionsStore } from "@/stores/sidebar-collapsed-sections-store";
import type { SidebarFoldSection } from "@/stores/sidebar-collapsed-sections-store/state";

export type SidebarFoldTargets = Record<SidebarFoldSection, readonly string[]>;

const NO_TARGETS: SidebarFoldTargets = { favorites: [], recent: [], projects: [] };

let readTargets: (() => SidebarFoldTargets) | null = null;

/** The project list calls this while it is mounted; returns the unregister. */
export function registerSidebarFoldTargets(read: () => SidebarFoldTargets): () => void {
  readTargets = read;
  return () => {
    if (readTargets === read) readTargets = null;
  };
}

export function readSidebarFoldTargets(): SidebarFoldTargets {
  return readTargets?.() ?? NO_TARGETS;
}

function setFolds(section: SidebarFoldSection, keys: readonly string[]): void {
  useSidebarCollapsedSectionsStore.getState().setSectionProjectFolds(section, keys);
}

const SECTIONS: readonly SidebarFoldSection[] = ["favorites", "recent", "projects"];

export function foldSidebarSectionProjects(section: SidebarFoldSection): void {
  setFolds(section, readSidebarFoldTargets()[section]);
}

export function unfoldSidebarSectionProjects(section: SidebarFoldSection): void {
  setFolds(section, []);
}

export function foldAllSidebarProjects(): void {
  for (const section of SECTIONS) foldSidebarSectionProjects(section);
}

export function unfoldAllSidebarProjects(): void {
  for (const section of SECTIONS) unfoldSidebarSectionProjects(section);
}

/** Unfolds everything when anything is folded; otherwise folds everything on screen. */
export function toggleFoldAllSidebarProjects(): void {
  const state = useSidebarCollapsedSectionsStore.getState();
  const anyFolded =
    state.collapsedProjectKeys.size > 0 ||
    state.foldedFavoriteProjectKeys.size > 0 ||
    state.foldedRecentProjectKeys.size > 0;
  if (anyFolded) unfoldAllSidebarProjects();
  else foldAllSidebarProjects();
}

/** Whether one section has folded projects (its "Unfold all" has something to do). */
export function hasFoldedSidebarProjects(section: SidebarFoldSection): boolean {
  const state = useSidebarCollapsedSectionsStore.getState();
  if (section === "projects") return state.collapsedProjectKeys.size > 0;
  return (
    (section === "favorites" ? state.foldedFavoriteProjectKeys : state.foldedRecentProjectKeys)
      .size > 0
  );
}
