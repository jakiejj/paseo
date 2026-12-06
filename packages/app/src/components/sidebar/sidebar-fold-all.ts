// Fold and unfold every project in the sidebar, from the section menus, the Command Center and the
// keyboard. Projects default to folded, so the store keeps the expanded ones. The project list
// registers what it is showing (`registerSidebarFoldTargets`): a fold clears a section's expansions,
// and an unfold expands every project on screen.

import { isGroupMarked } from "@/projects/group-aliases";
import { useSidebarCollapsedSectionsStore } from "@/stores/sidebar-collapsed-sections-store";
import type { SidebarFoldSection } from "@/stores/sidebar-collapsed-sections-store/state";

/**
 * One project per entry, as its aliases: the store may hold the project under any of them, and a
 * project is expanded when one is (the same rule the rows read with).
 */
export type SidebarFoldGroup = readonly string[];
export type SidebarFoldTargets = Record<SidebarFoldSection, readonly SidebarFoldGroup[]>;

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
  setExpanded(section, readSidebarFoldTargets()[section].flat());
}

export function foldAllSidebarProjects(): void {
  for (const section of SECTIONS) foldSidebarSectionProjects(section);
}

export function unfoldAllSidebarProjects(): void {
  for (const section of SECTIONS) unfoldSidebarSectionProjects(section);
}

/** Whether one section shows a folded project (its "Unfold all" has something to do). */
export function hasFoldedSidebarProjects(section: SidebarFoldSection): boolean {
  const expanded = expandedIn(section);
  return readSidebarFoldTargets()[section].some((group) => !isGroupMarked(expanded, group));
}

/** Whether a section shows an expanded project (its "Fold all" has something to do). */
export function hasExpandedSidebarProjects(section: SidebarFoldSection): boolean {
  const expanded = expandedIn(section);
  return readSidebarFoldTargets()[section].some((group) => isGroupMarked(expanded, group));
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
