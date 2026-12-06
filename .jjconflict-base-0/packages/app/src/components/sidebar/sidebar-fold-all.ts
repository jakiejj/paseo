// Fold and unfold every project in the sidebar, from the section menus, the Command Center and the
// keyboard. Projects default to folded, so the store keeps the expanded ones. The project list
// registers what it is showing (`registerSidebarFoldTargets`): a fold clears a section's expansions,
// and an unfold expands every project on screen.

import { useSidebarCollapsedSectionsStore } from "@/stores/sidebar-collapsed-sections-store";
import type { SidebarFoldSection } from "@/stores/sidebar-collapsed-sections-store/state";

export type SidebarFoldTargets = Record<SidebarFoldSection, readonly string[]>;

const NO_TARGETS: SidebarFoldTargets = { favorites: [], recent: [], projects: [] };
const SECTIONS: readonly SidebarFoldSection[] = ["favorites", "recent", "projects"];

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

function setExpanded(section: SidebarFoldSection, keys: readonly string[]): void {
  useSidebarCollapsedSectionsStore.getState().setSectionProjectExpanded(section, keys);
}

/** Fold every project in a section: none stays expanded. */
export function foldSidebarSectionProjects(section: SidebarFoldSection): void {
  setExpanded(section, []);
}

/** Expand every project the section shows. */
export function unfoldSidebarSectionProjects(section: SidebarFoldSection): void {
  setExpanded(section, readSidebarFoldTargets()[section]);
}

export function foldAllSidebarProjects(): void {
  for (const section of SECTIONS) foldSidebarSectionProjects(section);
}

export function unfoldAllSidebarProjects(): void {
  for (const section of SECTIONS) unfoldSidebarSectionProjects(section);
}

/** Whether one section shows a folded project. */
export function hasFoldedSidebarProjects(section: SidebarFoldSection): boolean {
  const expanded = expandedIn(section);
  return readSidebarFoldTargets()[section].some((key) => !expanded.has(key));
}

/** Whether a section has an expanded project (its "Fold all" has something to do). */
export function hasExpandedSidebarProjects(section: SidebarFoldSection): boolean {
  return expandedIn(section).size > 0;
}

/** Unfolds everything when anything is folded; otherwise folds everything on screen. */
export function toggleFoldAllSidebarProjects(): void {
  if (SECTIONS.some((section) => hasFoldedSidebarProjects(section))) unfoldAllSidebarProjects();
  else foldAllSidebarProjects();
}

function expandedIn(section: SidebarFoldSection): ReadonlySet<string> {
  const state = useSidebarCollapsedSectionsStore.getState();
  if (section === "projects") return state.expandedProjectKeys;
  return section === "favorites"
    ? state.expandedFavoriteProjectKeys
    : state.expandedRecentProjectKeys;
}
