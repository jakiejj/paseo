import { z } from "zod";

export interface CollapsedProjectsState {
  collapsedProjectKeys: Set<string>;
  collapsedWorkspaceGroupKeys: Set<string>;
  collapsedPinned: boolean;
  collapsedFavorites: boolean;
  collapsedRecent: boolean;
  /** Rust builds: the project groups below Recent are shown (Show more). Off by default. */
  showAllProjects: boolean;
  /** Projects folded inside Favorites and inside Recent, by `projectViewKey`; per section. */
  foldedFavoriteProjectKeys: Set<string>;
  foldedRecentProjectKeys: Set<string>;
}

/** The Rust sidebar sections whose project groups fold. */
export type FoldableSidebarSection = "favorites" | "recent";

/** Every section that folds projects: Favorites, Recent, and Show more (`collapsedProjectKeys`). */
export type SidebarFoldSection = FoldableSidebarSection | "projects";

/** The sidebar sections that collapse as a whole, each remembered as one flag. */
export type CollapsibleSidebarSection = "pinned" | "favorites" | "recent";

const SECTION_FLAG = {
  pinned: "collapsedPinned",
  favorites: "collapsedFavorites",
  recent: "collapsedRecent",
} as const satisfies Record<CollapsibleSidebarSection, keyof CollapsedProjectsState>;

export interface PersistedCollapsedProjects {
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

const FOLD_FIELD = {
  favorites: "foldedFavoriteProjectKeys",
  recent: "foldedRecentProjectKeys",
} as const satisfies Record<FoldableSidebarSection, keyof CollapsedProjectsState>;

export function toggleSectionProjectFold(
  state: CollapsedProjectsState,
  section: FoldableSidebarSection,
  projectViewKey: string,
): CollapsedProjectsState {
  const field = FOLD_FIELD[section];
  const next = new Set(state[field]);
  if (next.has(projectViewKey)) next.delete(projectViewKey);
  else next.add(projectViewKey);
  return { ...state, [field]: next };
}

/** Replace one section's folded projects: every key folds, an empty list unfolds the section. */
export function setSectionProjectFolds(
  state: CollapsedProjectsState,
  section: SidebarFoldSection,
  projectViewKeys: readonly string[],
): CollapsedProjectsState {
  const next = new Set(projectViewKeys);
  if (section === "projects") return { ...state, collapsedProjectKeys: next };
  return { ...state, [FOLD_FIELD[section]]: next };
}

export function toggleShowAllProjects(state: CollapsedProjectsState): CollapsedProjectsState {
  return { ...state, showAllProjects: !state.showAllProjects };
}

export function toggleProjectCollapsed(
  state: CollapsedProjectsState,
  projectKey: string,
): CollapsedProjectsState {
  const next = new Set(state.collapsedProjectKeys);
  if (next.has(projectKey)) {
    next.delete(projectKey);
  } else {
    next.add(projectKey);
  }
  return { ...state, collapsedProjectKeys: next };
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
  projectKey: string,
  collapsed: boolean,
): CollapsedProjectsState {
  const next = new Set(state.collapsedProjectKeys);
  if (collapsed) {
    next.add(projectKey);
  } else {
    next.delete(projectKey);
  }
  return { ...state, collapsedProjectKeys: next };
}

export function serializeCollapsedProjects(state: CollapsedProjectsState): {
  collapsedProjectKeys: string[];
  collapsedWorkspaceGroupKeys: string[];
  collapsedPinned: boolean;
  collapsedFavorites: boolean;
  collapsedRecent: boolean;
  showAllProjects: boolean;
  foldedFavoriteProjectKeys: string[];
  foldedRecentProjectKeys: string[];
} {
  return {
    collapsedProjectKeys: Array.from(state.collapsedProjectKeys),
    collapsedWorkspaceGroupKeys: Array.from(state.collapsedWorkspaceGroupKeys),
    collapsedPinned: state.collapsedPinned,
    collapsedFavorites: state.collapsedFavorites,
    collapsedRecent: state.collapsedRecent,
    showAllProjects: state.showAllProjects,
    foldedFavoriteProjectKeys: Array.from(state.foldedFavoriteProjectKeys),
    foldedRecentProjectKeys: Array.from(state.foldedRecentProjectKeys),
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
  const restoredProjects = deserializeCollapsedKeys(
    persisted.collapsedProjectKeys ?? Array.from(current.collapsedProjectKeys),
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
  const restoredFoldedFavorites = deserializeCollapsedKeys(
    persisted.foldedFavoriteProjectKeys ?? Array.from(current.foldedFavoriteProjectKeys),
  );
  const restoredFoldedRecent = deserializeCollapsedKeys(
    persisted.foldedRecentProjectKeys ?? Array.from(current.foldedRecentProjectKeys),
  );
  if (
    areSetsEqual(current.collapsedProjectKeys, restoredProjects) &&
    areSetsEqual(current.collapsedWorkspaceGroupKeys, restoredWorkspaceGroups) &&
    current.collapsedPinned === restoredPinned &&
    current.collapsedFavorites === restoredFavorites &&
    current.collapsedRecent === restoredRecent &&
    current.showAllProjects === restoredShowAll &&
    areSetsEqual(current.foldedFavoriteProjectKeys, restoredFoldedFavorites) &&
    areSetsEqual(current.foldedRecentProjectKeys, restoredFoldedRecent)
  ) {
    return current;
  }
  return {
    ...current,
    collapsedProjectKeys: restoredProjects,
    collapsedWorkspaceGroupKeys: restoredWorkspaceGroups,
    collapsedPinned: restoredPinned,
    collapsedFavorites: restoredFavorites,
    collapsedRecent: restoredRecent,
    showAllProjects: restoredShowAll,
    foldedFavoriteProjectKeys: restoredFoldedFavorites,
    foldedRecentProjectKeys: restoredFoldedRecent,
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
