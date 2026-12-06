import { z } from "zod";
import { isGroupMarked, setGroupMarked } from "@/projects/group-aliases";

export interface CollapsedProjectsState {
  /**
   * Projects the user has expanded in Show more, by `projectViewKey`. A project not listed here is
   * folded: folding is the default, so a project with no saved state starts folded in every section.
   */
  expandedProjectKeys: Set<string>;
  collapsedWorkspaceGroupKeys: Set<string>;
  collapsedPinned: boolean;
  collapsedFavorites: boolean;
  collapsedRecent: boolean;
  /** Rust builds: the project groups below Recent are shown (Show more). Off by default. */
  showAllProjects: boolean;
  /** Projects expanded inside Favorites and inside Recent (same default as above), per section. */
  expandedFavoriteProjectKeys: Set<string>;
  expandedRecentProjectKeys: Set<string>;
}

/** The Rust sidebar sections whose project groups fold. */
export type FoldableSidebarSection = "favorites" | "recent";

/** Every section that folds projects: Favorites, Recent, and Show more (`expandedProjectKeys`). */
export type SidebarFoldSection = FoldableSidebarSection | "projects";

/** The sidebar sections that collapse as a whole, each remembered as one flag. */
export type CollapsibleSidebarSection = "pinned" | "favorites" | "recent";

const SECTION_FLAG = {
  pinned: "collapsedPinned",
  favorites: "collapsedFavorites",
  recent: "collapsedRecent",
} as const satisfies Record<CollapsibleSidebarSection, keyof CollapsedProjectsState>;

export interface PersistedCollapsedProjects {
  expandedProjectKeys?: string[];
  expandedFavoriteProjectKeys?: string[];
  expandedRecentProjectKeys?: string[];
  /** Before folding was the default: the folded projects. Read so old saves still parse; not used. */
  collapsedProjectKeys?: string[];
  collapsedWorkspaceGroupKeys?: string[];
  collapsedStatusGroupKeys?: string[];
  collapsedPinned?: boolean;
  collapsedFavorites?: boolean;
  collapsedRecent?: boolean;
  showAllProjects?: boolean;
  foldedFavoriteProjectKeys?: string[];
  foldedRecentProjectKeys?: string[];
}

export const PersistedCollapsedProjectsSchema: z.ZodType<PersistedCollapsedProjects> =
  z.strictObject({
    expandedProjectKeys: z.array(z.string()).optional(),
    expandedFavoriteProjectKeys: z.array(z.string()).optional(),
    expandedRecentProjectKeys: z.array(z.string()).optional(),
    collapsedProjectKeys: z.array(z.string()).optional(),
    collapsedWorkspaceGroupKeys: z.array(z.string()).optional(),
    // COMPAT(sidebarWorkspaceGroupCollapse): added in v0.4.0, remove after 2027-02-14.
    collapsedStatusGroupKeys: z.array(z.string()).optional(),
    collapsedPinned: z.boolean().optional(),
    collapsedFavorites: z.boolean().optional(),
    collapsedRecent: z.boolean().optional(),
    showAllProjects: z.boolean().optional(),
    foldedFavoriteProjectKeys: z.array(z.string()).optional(),
    foldedRecentProjectKeys: z.array(z.string()).optional(),
  });

export function toggleSectionCollapsed(
  state: CollapsedProjectsState,
  section: CollapsibleSidebarSection,
): CollapsedProjectsState {
  const flag = SECTION_FLAG[section];
  return { ...state, [flag]: !state[flag] };
}

const EXPANDED_FIELD = {
  favorites: "expandedFavoriteProjectKeys",
  recent: "expandedRecentProjectKeys",
  projects: "expandedProjectKeys",
} as const satisfies Record<SidebarFoldSection, keyof CollapsedProjectsState>;

/** The projects a section has expanded; every other project in it is folded. */
export function expandedKeysOf(
  state: CollapsedProjectsState,
  section: SidebarFoldSection,
): ReadonlySet<string> {
  return state[EXPANDED_FIELD[section]];
}

/**
 * Whether a project row is folded: folded unless the user expanded it under any of its aliases.
 * The one rule. The rows draw themselves with it and Fold all / Unfold all read it.
 */
export function isProjectFolded(
  expanded: ReadonlySet<string>,
  aliases: readonly string[],
): boolean {
  return !isGroupMarked(expanded, aliases);
}

/**
 * The folded projects among `projects`: every one none of whose aliases the user has expanded.
 * Screens derive their folded sets this way, so a project with no saved state is folded.
 */
export function foldedKeysFor(
  expanded: ReadonlySet<string>,
  projects: readonly { viewKey: string; aliases: readonly string[] }[],
): Set<string> {
  return new Set(
    projects.filter((project) => isProjectFolded(expanded, project.aliases)).map((p) => p.viewKey),
  );
}

/** Whether one section's project is folded. */
export function isSectionProjectFolded(
  state: CollapsedProjectsState,
  section: SidebarFoldSection,
  aliases: readonly string[],
): boolean {
  return isProjectFolded(expandedKeysOf(state, section), aliases);
}

/** Flip one section's project between folded and expanded, under every alias of its group. */
export function toggleSectionProjectFold(
  state: CollapsedProjectsState,
  section: FoldableSidebarSection,
  aliases: readonly string[],
): CollapsedProjectsState {
  const field = EXPANDED_FIELD[section];
  const expanded = isGroupMarked(state[field], aliases);
  return { ...state, [field]: setGroupMarked(state[field], aliases, !expanded) };
}

/** Fold or expand each of `projects` in one section, under every alias; leave the others alone. */
export function setSectionProjectsFolded(
  state: CollapsedProjectsState,
  section: SidebarFoldSection,
  projects: readonly (readonly string[])[],
  folded: boolean,
): CollapsedProjectsState {
  const field = EXPANDED_FIELD[section];
  return { ...state, [field]: setGroupMarked(state[field], projects.flat(), !folded) };
}

/** Replace one section's expanded projects: every other project in it stays folded. */
export function setSectionProjectExpanded(
  state: CollapsedProjectsState,
  section: SidebarFoldSection,
  projectViewKeys: readonly string[],
): CollapsedProjectsState {
  return { ...state, [EXPANDED_FIELD[section]]: new Set(projectViewKeys) };
}

export function toggleShowAllProjects(state: CollapsedProjectsState): CollapsedProjectsState {
  return { ...state, showAllProjects: !state.showAllProjects };
}

/** Show more: flip a project between folded and expanded, under every alias of its group. */
export function toggleProjectCollapsed(
  state: CollapsedProjectsState,
  aliases: readonly string[],
): CollapsedProjectsState {
  const expanded = isGroupMarked(state.expandedProjectKeys, aliases);
  return {
    ...state,
    expandedProjectKeys: setGroupMarked(state.expandedProjectKeys, aliases, !expanded),
  };
}

export function toggleWorkspaceGroupCollapsed(
  state: CollapsedProjectsState,
  workspaceGroupKey: string,
): CollapsedProjectsState {
  const next = new Set(state.collapsedWorkspaceGroupKeys);
  if (next.has(workspaceGroupKey)) {
    next.delete(workspaceGroupKey);
  } else {
    next.add(workspaceGroupKey);
  }
  return { ...state, collapsedWorkspaceGroupKeys: next };
}

export function setProjectCollapsed(
  state: CollapsedProjectsState,
  aliases: readonly string[],
  collapsed: boolean,
): CollapsedProjectsState {
  return {
    ...state,
    expandedProjectKeys: setGroupMarked(state.expandedProjectKeys, aliases, !collapsed),
  };
}

export function serializeCollapsedProjects(state: CollapsedProjectsState): {
  expandedProjectKeys: string[];
  expandedFavoriteProjectKeys: string[];
  expandedRecentProjectKeys: string[];
  collapsedWorkspaceGroupKeys: string[];
  collapsedPinned: boolean;
  collapsedFavorites: boolean;
  collapsedRecent: boolean;
  showAllProjects: boolean;
} {
  return {
    expandedProjectKeys: Array.from(state.expandedProjectKeys),
    expandedFavoriteProjectKeys: Array.from(state.expandedFavoriteProjectKeys),
    expandedRecentProjectKeys: Array.from(state.expandedRecentProjectKeys),
    collapsedWorkspaceGroupKeys: Array.from(state.collapsedWorkspaceGroupKeys),
    collapsedPinned: state.collapsedPinned,
    collapsedFavorites: state.collapsedFavorites,
    collapsedRecent: state.collapsedRecent,
    showAllProjects: state.showAllProjects,
  };
}

export function mergePersistedCollapsedProjects<S extends CollapsedProjectsState>(
  persistedValue: unknown,
  current: S,
): S {
  const result = PersistedCollapsedProjectsSchema.safeParse(persistedValue);
  if (!result.success) {
    return current;
  }
  const persisted = result.data;
  // Saves from before folding was the default carry folded lists, not expanded ones, so they are
  // not read: every project starts folded once, and the user's expansions are kept from here on.
  const restoredExpanded = deserializeCollapsedKeys(
    persisted.expandedProjectKeys ?? Array.from(current.expandedProjectKeys),
  );
  const restoredExpandedFavorites = deserializeCollapsedKeys(
    persisted.expandedFavoriteProjectKeys ?? Array.from(current.expandedFavoriteProjectKeys),
  );
  const restoredExpandedRecent = deserializeCollapsedKeys(
    persisted.expandedRecentProjectKeys ?? Array.from(current.expandedRecentProjectKeys),
  );
  const restoredWorkspaceGroups = deserializeCollapsedKeys(
    persisted.collapsedWorkspaceGroupKeys ??
      persisted.collapsedStatusGroupKeys ??
      Array.from(current.collapsedWorkspaceGroupKeys),
  );
  const restoredPinned = persisted.collapsedPinned ?? current.collapsedPinned;
  const restoredFavorites = persisted.collapsedFavorites ?? current.collapsedFavorites;
  const restoredRecent = persisted.collapsedRecent ?? current.collapsedRecent;
  const restoredShowAll = persisted.showAllProjects ?? current.showAllProjects;
  if (
    areSetsEqual(current.expandedProjectKeys, restoredExpanded) &&
    areSetsEqual(current.expandedFavoriteProjectKeys, restoredExpandedFavorites) &&
    areSetsEqual(current.expandedRecentProjectKeys, restoredExpandedRecent) &&
    areSetsEqual(current.collapsedWorkspaceGroupKeys, restoredWorkspaceGroups) &&
    current.collapsedPinned === restoredPinned &&
    current.collapsedFavorites === restoredFavorites &&
    current.collapsedRecent === restoredRecent &&
    current.showAllProjects === restoredShowAll
  ) {
    return current;
  }
  return {
    ...current,
    expandedProjectKeys: restoredExpanded,
    expandedFavoriteProjectKeys: restoredExpandedFavorites,
    expandedRecentProjectKeys: restoredExpandedRecent,
    collapsedWorkspaceGroupKeys: restoredWorkspaceGroups,
    collapsedPinned: restoredPinned,
    collapsedFavorites: restoredFavorites,
    collapsedRecent: restoredRecent,
    showAllProjects: restoredShowAll,
  };
}

function deserializeCollapsedKeys(value: string[]): Set<string> {
  return new Set(value);
}

function areSetsEqual(left: Set<string>, right: Set<string>): boolean {
  if (left.size !== right.size) {
    return false;
  }
  for (const key of left) {
    if (!right.has(key)) {
      return false;
    }
  }
  return true;
}
