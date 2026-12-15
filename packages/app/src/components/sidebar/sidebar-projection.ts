import type { TFunction } from "i18next";
import { buildStatusGroups } from "@/hooks/sidebar-status-view-model";
import { sortUngroupedWorkspaces } from "@/hooks/sidebar-ungrouped-view-model";
import {
  splitPinnedSidebarGroups,
  type PinnedSidebarGroups,
  type PinnedSidebarKeys,
} from "@/hooks/use-sidebar-pins";
import type {
  SidebarProjectEntry,
  SidebarWorkspaceEntry,
  SidebarWorkspacePlacement,
} from "@/hooks/use-sidebar-workspaces-list";
import type { SidebarGroupMode } from "@/stores/sidebar-view-store";
import {
  resolveSidebarProjectIconTargets,
  type SidebarProjectIconTarget,
} from "@/utils/sidebar-project-row-model";
import {
  buildSidebarShortcutSections,
  type SidebarShortcutModel,
  type SidebarShortcutSection,
} from "@/utils/sidebar-shortcuts";
import { statusWorkspaceGroups, type SidebarWorkspaceGroup } from "./sidebar-labels";
import {
  splitSidebarSections,
  unfoldedSectionWorkspaces,
  type SidebarSections,
} from "./sidebar-sections";
import { resolveUngroupedSortForHosts, type SidebarSort } from "./sidebar-sort";

const UNGROUPED_GROUP_KEY = "all";
/** The project-mode group of workspaces that belong to no project. Folds like any group. */
export const NO_PROJECT_GROUP_KEY = "no-project";
const EMPTY_WORKSPACE_GROUPS: SidebarWorkspaceGroup[] = [];

export interface SidebarStructuralProjection {
  pinnedGroups: PinnedSidebarGroups;
  projectIconTargets: SidebarProjectIconTarget[];
}

export interface SidebarProjection {
  pinnedGroups: PinnedSidebarGroups;
  workspaceGroups: SidebarWorkspaceGroup[];
  /**
   * The project icons this projection needs fetched, keyed by `projectViewKey` — one per project,
   * whatever the mode groups by. It sits here rather than beside `useProjectIcons` in the list
   * because it is the same `projects` the rows above are projected from: a mode that renders a
   * row can only ever ask for an icon this list already covers. It used to be derived in the
   * list, under a `groupMode === "status"` gate written when status was the only mode that put
   * icons on rows.
   */
  projectIconTargets: SidebarProjectIconTarget[];
  shortcutModel: SidebarShortcutModel;
  /**
   * Project mode's Favorites, Recent, From agents and project groups, built from
   * `pinnedGroups.unpinnedProjects` so a pinned workspace never shows twice. Status mode leaves
   * the sections above the project groups empty.
   */
  sections: SidebarSections;
}

export interface SidebarProjectionInput {
  projects: SidebarProjectEntry[];
  unownedWorkspaces: SidebarWorkspacePlacement[];
  pinnedKeys: PinnedSidebarKeys;
  pinnedWorkspaceOrder: string[];
  workspaceEntriesByKey: ReadonlyMap<string, SidebarWorkspaceEntry>;
  projectNamesByViewKey: Map<string, string>;
  groupMode: SidebarGroupMode;
  workspaceSort: SidebarSort;
  /** False when a host predates the Created and Last prompt times. */
  workspaceSortSupported: boolean;
  pinnedCollapsed: boolean;
  favoritesCollapsed: boolean;
  recentCollapsed: boolean;
  fromAgentsCollapsed: boolean;
  /** Projects folded inside Favorites, Recent and From agents (`projectViewKey`). */
  foldedFavoriteProjectKeys: ReadonlySet<string>;
  foldedRecentProjectKeys: ReadonlySet<string>;
  foldedFromAgentsProjectKeys: ReadonlySet<string>;
  /** Rust builds: project mode's groups sit behind Show more and are not shown yet. */
  projectsHidden: boolean;
  /** Epoch ms the Recent window counts back from. */
  now: number;
  /** Per-device activity stamps (`useSidebarLocalActivity`). */
  localActivityAtByKey: Readonly<Record<string, number>>;
  /** The Recent window; null turns the section off (always on TypeScript builds). */
  recentWindowMs: number | null;
  retainedRecentWorkspaceKey?: string | null;
  /** The Workspaces section is folded to its header, so none of its rows are reachable. */
  workspacesCollapsed: boolean;
  collapsedProjectKeys: ReadonlySet<string>;
  collapsedWorkspaceGroupKeys: ReadonlySet<string>;
  t: TFunction;
}

export function buildSidebarStructuralProjection(input: {
  projects: SidebarProjectEntry[];
  unownedWorkspaces: SidebarWorkspacePlacement[];
  pinnedKeys: PinnedSidebarKeys;
  pinnedWorkspaceOrder: string[];
}): SidebarStructuralProjection {
  return {
    pinnedGroups: splitPinnedSidebarGroups({
      projects: input.projects,
      unownedWorkspaces: input.unownedWorkspaces,
      keys: input.pinnedKeys,
      pinnedWorkspaceOrder: input.pinnedWorkspaceOrder,
    }),
    projectIconTargets: resolveSidebarProjectIconTargets(input.projects),
  };
}

export function buildSidebarWorkspaceGroups(input: {
  groupMode: SidebarGroupMode;
  pinnedKeys: PinnedSidebarKeys;
  workspaceEntriesByKey: ReadonlyMap<string, SidebarWorkspaceEntry>;
  projectNamesByViewKey: Map<string, string>;
  workspaceSort: SidebarSort;
  workspaceSortSupported: boolean;
  t: TFunction;
}): SidebarWorkspaceGroup[] {
  if (input.groupMode === "project") {
    return EMPTY_WORKSPACE_GROUPS;
  }
  const pinnedWorkspaceKeys = new Set(input.pinnedKeys.pinnedWorkspaceKeys);
  const unpinnedWorkspaces = Array.from(input.workspaceEntriesByKey.values()).filter(
    (workspace) => !pinnedWorkspaceKeys.has(workspace.workspaceKey),
  );
  // One switch decides both what the list groups by and what the keyboard shortcuts walk, so the
  // two cannot disagree and a new grouping mode is a compile error here rather than a silent
  // fall-through to the project rows.
  return buildWorkspaceGroups(input, unpinnedWorkspaces);
}

export function buildSidebarProjection(
  input: SidebarProjectionInput,
  structural = buildSidebarStructuralProjection(input),
): SidebarProjection {
  const { pinnedGroups, projectIconTargets } = structural;
  const workspaceGroups = buildSidebarWorkspaceGroups(input);

  const sections: SidebarSections =
    input.groupMode === "project"
      ? splitSidebarSections({
          projects: pinnedGroups.unpinnedProjects,
          entriesByKey: input.workspaceEntriesByKey,
          localActivityAtByKey: input.localActivityAtByKey,
          now: input.now,
          recentWindowMs: input.recentWindowMs,
          retainedRecentWorkspaceKey: input.retainedRecentWorkspaceKey,
        })
      : {
          favorites: [],
          recent: [],
          fromAgents: [],
          projects: pinnedGroups.unpinnedProjects,
          nextChangeAt: null,
        };

  // Shortcut order is the rendered order: Favorites, Pinned, Recent, From agents, then the groups.
  const shortcutSections: SidebarShortcutSection[] = [
    {
      workspaces: unfoldedSectionWorkspaces(sections.favorites, input.foldedFavoriteProjectKeys),
      collapsed: input.favoritesCollapsed,
    },
    { workspaces: pinnedGroups.pinnedChats, collapsed: input.pinnedCollapsed },
    {
      workspaces: unfoldedSectionWorkspaces(sections.recent, input.foldedRecentProjectKeys),
      collapsed: input.recentCollapsed,
    },
    {
      workspaces: unfoldedSectionWorkspaces(sections.fromAgents, input.foldedFromAgentsProjectKeys),
      collapsed: input.fromAgentsCollapsed,
    },
  ];
  // Nothing under a folded Workspaces header is on screen to walk to.
  if (!input.workspacesCollapsed) {
    shortcutSections.push(...workspaceSections(input, sections, pinnedGroups, workspaceGroups));
  }

  return {
    pinnedGroups,
    workspaceGroups,
    projectIconTargets,
    shortcutModel: buildSidebarShortcutSections({ sections: shortcutSections }),
    sections,
  };
}

function workspaceSections(
  input: SidebarProjectionInput,
  sections: SidebarSections,
  pinnedGroups: PinnedSidebarGroups,
  workspaceGroups: SidebarWorkspaceGroup[],
): SidebarShortcutSection[] {
  if (input.groupMode === "project") {
    const projectSections = sections.projects.map((project) => ({
      workspaces: project.workspaces,
      collapsed: input.projectsHidden || input.collapsedProjectKeys.has(project.viewKey),
    }));
    if (pinnedGroups.unpinnedUnownedWorkspaces.length === 0) {
      return projectSections;
    }
    // The No project group sits above the projects, so its rows take the first numbers.
    const noProjectSection = {
      workspaces: pinnedGroups.unpinnedUnownedWorkspaces,
      collapsed:
        input.projectsHidden || input.collapsedWorkspaceGroupKeys.has(NO_PROJECT_GROUP_KEY),
    };
    return [noProjectSection, ...projectSections];
  }
  return workspaceGroups.map((group) => ({
    workspaces: group.rows,
    // A headerless group has no control to collapse it.
    collapsed: group.leading !== null && input.collapsedWorkspaceGroupKeys.has(group.key),
  }));
}

/**
 * Project mode keeps its project headers and groups nothing; status mode groups the rows; no
 * grouping puts every row in one group that has no header.
 */
function buildWorkspaceGroups(
  input: Pick<
    SidebarProjectionInput,
    "groupMode" | "projectNamesByViewKey" | "workspaceSort" | "workspaceSortSupported" | "t"
  >,
  unpinnedWorkspaces: SidebarWorkspaceEntry[],
): SidebarWorkspaceGroup[] {
  switch (input.groupMode) {
    case "project":
      return [];
    case "status":
      return statusWorkspaceGroups(
        buildStatusGroups(unpinnedWorkspaces, input.projectNamesByViewKey, input.t),
      );
    case "none":
      return unpinnedWorkspaces.length === 0
        ? []
        : [
            {
              key: UNGROUPED_GROUP_KEY,
              label: "",
              rows: sortUngroupedWorkspaces(
                unpinnedWorkspaces,
                resolveUngroupedSortForHosts(input.workspaceSort, input.workspaceSortSupported),
                input.projectNamesByViewKey,
              ),
              leading: null,
            },
          ];
  }
}
