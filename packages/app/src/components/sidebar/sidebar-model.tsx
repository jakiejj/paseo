import { useTranslation } from "react-i18next";
import React, {
  createContext,
  useContext,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from "react";
import {
  useSidebarWorkspacesList,
  type SidebarProjectEntry,
  type SidebarWorkspaceEntry,
  type SidebarWorkspacesListResult,
} from "@/hooks/use-sidebar-workspaces-list";
import { useSidebarWorkspaceEntries } from "@/hooks/use-sidebar-workspace-entries";
import { usePinnedSidebarKeys, type PinnedSidebarGroups } from "@/hooks/use-sidebar-pins";
import { useSidebarCollapsedSectionsStore } from "@/stores/sidebar-collapsed-sections-store";
import { foldedKeysFor } from "@/stores/sidebar-collapsed-sections-store/state";
import {
  hasActiveSidebarLabelFilter,
  useSidebarViewStore,
  type SidebarGroupMode,
} from "@/stores/sidebar-view-store";
import { useSidebarOrderStore } from "@/stores/sidebar-order-store";
import { useActiveWorkspaceSelection } from "@/stores/navigation-active-workspace-store";
import type { SidebarShortcutModel } from "@/utils/sidebar-shortcuts";
import { isRustDaemonAdapterBuild } from "@/rust-host/adapter-build";
import { buildSidebarProjection } from "./sidebar-projection";
import { recentWindowMs, type SidebarSections } from "./sidebar-sections";
import { useSidebarLocalActivity } from "./use-sidebar-local-activity";
import type { SidebarProjectIconTarget } from "@/utils/sidebar-project-row-model";
import { filterWorkspacesByLabels, type SidebarWorkspaceGroup } from "./sidebar-labels";
import { filterWorkspacesByProjects, resolveActiveProjectFilters } from "./sidebar-project-filter";
import {
  hasAuthoritativeWorkspaceLabelCatalog,
  useWorkspaceLabelProjection,
} from "@/workspace-labels";

interface SidebarModel extends SidebarWorkspacesListResult {
  workspaceEntriesByKey: ReadonlyMap<string, SidebarWorkspaceEntry>;
  /**
   * Every project the sidebar could show, before any filter narrows it.
   *
   * `projects` is the FILTERED list. A surface that offers a filter picker must read this one, or
   * narrowing the filter deletes the rows that would undo it.
   */
  allProjects: SidebarProjectEntry[];
  /** The project filter as it is actually being applied — see `resolveActiveProjectFilters`. */
  resolvedProjectFilters: readonly string[];
  hasProjectsBeforeFilter: boolean;
  groupMode: SidebarGroupMode;
  workspaceGroups: SidebarWorkspaceGroup[];
  projectIconTargets: SidebarProjectIconTarget[];
  pinnedGroups: PinnedSidebarGroups;
  collapsedProjectKeys: ReadonlySet<string>;
  toggleProjectCollapsed: (aliases: readonly string[]) => void;
  shortcutModel: SidebarShortcutModel;
  sections: SidebarSections;
}

// Fires just after the cutoff so the row is past it when the sidebar re-splits.
const SECTION_CHANGE_SLACK_MS = 1_000;

const SidebarModelContext = createContext<SidebarModel | null>(null);

export function SidebarModelProvider({
  active,
  keyboardNavigationActive = false,
  children,
}: {
  active?: boolean;
  keyboardNavigationActive?: boolean;
  children: ReactNode;
}) {
  const { t } = useTranslation();
  const modelActive = active !== false || keyboardNavigationActive;
  const list = useSidebarWorkspacesList({ enabled: modelActive });
  const showBackground = useSidebarViewStore((state) => state.showBackground);
  const groupMode = useSidebarViewStore((state) => state.groupMode);
  const workspaceSort = useSidebarViewStore((state) => state.workspaceSort);
  const labelFilter = useSidebarViewStore((state) => state.labelFilter);
  const projectFilters = useSidebarViewStore((state) => state.projectFilters);
  const reconcileLabelFilter = useSidebarViewStore((state) => state.reconcileLabelFilter);
  const { hosts: labelHosts } = useWorkspaceLabelProjection();
  const expandedProjectKeys = useSidebarCollapsedSectionsStore(
    (state) => state.expandedProjectKeys,
  );
  const expandedFavoriteProjectKeys = useSidebarCollapsedSectionsStore(
    (state) => state.expandedFavoriteProjectKeys,
  );
  const expandedRecentProjectKeys = useSidebarCollapsedSectionsStore(
    (state) => state.expandedRecentProjectKeys,
  );
  const expandedFromAgentsProjectKeys = useSidebarCollapsedSectionsStore(
    (state) => state.expandedFromAgentsProjectKeys,
  );
  const collapsedWorkspaceGroupKeys = useSidebarCollapsedSectionsStore(
    (state) => state.collapsedWorkspaceGroupKeys,
  );
  const pinnedCollapsed = useSidebarCollapsedSectionsStore((state) => state.collapsedPinned);
  const favoritesCollapsed = useSidebarCollapsedSectionsStore((state) => state.collapsedFavorites);
  const recentCollapsed = useSidebarCollapsedSectionsStore((state) => state.collapsedRecent);
  const fromAgentsCollapsed = useSidebarCollapsedSectionsStore(
    (state) => state.collapsedFromAgents,
  );
  const showAllProjects = useSidebarCollapsedSectionsStore((state) => state.showAllProjects);
  const recentWindow = useSidebarViewStore((state) => state.recentWindow);
  const workspacesCollapsed = useSidebarCollapsedSectionsStore(
    (state) => state.collapsedWorkspaces,
  );
  const pinnedWorkspaceOrder = useSidebarOrderStore((state) => state.pinnedWorkspaceOrder);
  const toggleProjectCollapsed = useSidebarCollapsedSectionsStore(
    (state) => state.toggleProjectCollapsed,
  );
  const availableLabelNames = useMemo(
    () => labelHosts.flatMap((host) => host.labels.map((label) => label.name)),
    [labelHosts],
  );
  const hasAuthoritativeLabelCatalog = hasAuthoritativeWorkspaceLabelCatalog(labelHosts);
  useEffect(() => {
    if (!hasAuthoritativeLabelCatalog) return;
    reconcileLabelFilter(availableLabelNames);
  }, [availableLabelNames, hasAuthoritativeLabelCatalog, reconcileLabelFilter]);
  const hasActiveLabelFilter = hasActiveSidebarLabelFilter(labelFilter);
  const resolvedProjectFilters = useMemo(
    () =>
      resolveActiveProjectFilters(
        projectFilters,
        new Set(list.projects.map((project) => project.viewKey)),
      ),
    [projectFilters, list.projects],
  );
  const hasActiveProjectFilter = resolvedProjectFilters.length > 0;
  // The project filter is deliberately absent from this gate. It reads `projectViewKey`, which
  // lives on the project and the placement, so it can narrow the project list without hydrating
  // anything; the label filter reads `labels`, which only exists on an entry. Hydration opens a
  // live session-store subscription over every workspace on every visible host, so widening this
  // for a filter that does not need it costs a retained-but-inactive sidebar real work.
  // Hardware keyboard navigation needs the same filtered targets while the sidebar is hidden.
  const needsWorkspaceEntries = groupMode !== "project" || hasActiveLabelFilter;
  const workspaceEntriesByKey = useSidebarWorkspaceEntries(
    list.workspacePlacements,
    modelActive || needsWorkspaceEntries,
  );
  const filteredWorkspaceEntriesByKey = useMemo(() => {
    const byProject = filterWorkspacesByProjects({
      workspaces: [...workspaceEntriesByKey.values()],
      projectFilters: resolvedProjectFilters,
    });
    const filtered = filterWorkspacesByLabels({
      workspaces: byProject.filter((workspace) => showBackground || !workspace.background),
      ...labelFilter,
    });
    return new Map(filtered.map((workspace) => [workspace.workspaceKey, workspace]));
  }, [showBackground, labelFilter, resolvedProjectFilters, workspaceEntriesByKey]);
  const visibleWorkspaceKeys = useMemo(
    () => new Set(filteredWorkspaceEntriesByKey.keys()),
    [filteredWorkspaceEntriesByKey],
  );
  // The two filters prune differently on purpose. The project filter is a membership test on the
  // project itself, so a project you filtered TO survives even with no workspaces — it still owns
  // a header row you can create your first workspace under. The label filter can only ask about
  // workspaces, so a project it empties has nothing left to show.
  const filteredProjects = useMemo(() => {
    let projects = list.projects;
    if (hasActiveProjectFilter) {
      const included = new Set(resolvedProjectFilters);
      projects = projects.filter((project) => included.has(project.viewKey));
    }
    if (hasActiveLabelFilter || !showBackground) {
      projects = projects.flatMap((project) => {
        const workspaces = project.workspaces.filter((workspace) =>
          visibleWorkspaceKeys.has(workspace.workspaceKey),
        );
        return workspaces.length > 0 || (!hasActiveLabelFilter && project.workspaces.length === 0)
          ? [workspaces.length === project.workspaces.length ? project : { ...project, workspaces }]
          : [];
      });
    }
    return projects;
  }, [
    showBackground,
    hasActiveLabelFilter,
    hasActiveProjectFilter,
    resolvedProjectFilters,
    list.projects,
    visibleWorkspaceKeys,
  ]);
  const pinnedKeys = usePinnedSidebarKeys(filteredProjects);
  // Recent is live: activity moves a row up as it happens, and `now` advances to the moment the
  // next row passes the window (the effect below), so rows age out without a reload.
  const localActivityAtByKey = useSidebarLocalActivity(
    workspaceEntriesByKey,
    modelActive && isRustDaemonAdapterBuild,
  );
  const [now, setNow] = useState(Date.now);
  const selection = useActiveWorkspaceSelection();
  const selectedKey = selection ? `${selection.serverId}:${selection.workspaceId}` : null;
  const [recentSelectionKey, setRecentSelectionKey] = useState<string | null>(null);
  const retainedRecentWorkspaceKey = recentSelectionKey === selectedKey ? recentSelectionKey : null;
  // Folded is the default: these are the projects the user has not expanded, by section.
  const collapsedProjectKeys = useMemo(
    () => foldedKeysFor(expandedProjectKeys, list.projects),
    [list.projects, expandedProjectKeys],
  );
  const foldedFavoriteProjectKeys = useMemo(
    () => foldedKeysFor(expandedFavoriteProjectKeys, list.projects),
    [list.projects, expandedFavoriteProjectKeys],
  );
  const foldedRecentProjectKeys = useMemo(
    () => foldedKeysFor(expandedRecentProjectKeys, list.projects),
    [list.projects, expandedRecentProjectKeys],
  );
  const foldedFromAgentsProjectKeys = useMemo(
    () => foldedKeysFor(expandedFromAgentsProjectKeys, list.projects),
    [list.projects, expandedFromAgentsProjectKeys],
  );
  // Rust builds put the Workspaces header above every project-mode section, so folding it folds
  // them all.
  const sectionsFolded = isRustDaemonAdapterBuild && groupMode === "project" && workspacesCollapsed;
  const projectionInput = useMemo(
    () => ({
      projects: filteredProjects,
      pinnedKeys,
      pinnedWorkspaceOrder,
      workspaceEntriesByKey: filteredWorkspaceEntriesByKey,
      projectNamesByViewKey: list.projectNamesByViewKey,
      groupMode,
      workspaceSort,
      workspaceSortSupported: list.workspaceSortSupported,
      pinnedCollapsed: pinnedCollapsed || sectionsFolded,
      favoritesCollapsed: favoritesCollapsed || sectionsFolded,
      recentCollapsed: recentCollapsed || sectionsFolded,
      fromAgentsCollapsed: fromAgentsCollapsed || sectionsFolded,
      foldedFavoriteProjectKeys,
      foldedRecentProjectKeys,
      foldedFromAgentsProjectKeys,
      projectsHidden: isRustDaemonAdapterBuild && !showAllProjects,
      now,
      localActivityAtByKey,
      // Recent is a Rust-build section; TypeScript builds keep plain project groups.
      recentWindowMs: isRustDaemonAdapterBuild ? recentWindowMs(recentWindow) : null,
      retainedRecentWorkspaceKey,
      workspacesCollapsed,
      collapsedProjectKeys,
      collapsedWorkspaceGroupKeys,
      t,
    }),
    [
      favoritesCollapsed,
      recentCollapsed,
      fromAgentsCollapsed,
      foldedFavoriteProjectKeys,
      foldedRecentProjectKeys,
      foldedFromAgentsProjectKeys,
      showAllProjects,
      recentWindow,
      retainedRecentWorkspaceKey,
      now,
      localActivityAtByKey,
      collapsedProjectKeys,
      collapsedWorkspaceGroupKeys,
      groupMode,
      workspaceSort,
      list.workspaceSortSupported,
      list.projectNamesByViewKey,
      filteredProjects,
      pinnedCollapsed,
      sectionsFolded,
      workspacesCollapsed,
      pinnedKeys,
      pinnedWorkspaceOrder,
      filteredWorkspaceEntriesByKey,
      t,
    ],
  );
  const projection = useMemo(() => buildSidebarProjection(projectionInput), [projectionInput]);
  const recentGroups = projection.sections.recent;
  useEffect(() => {
    if (!modelActive) return;
    const selectionInRecent =
      selectedKey !== null &&
      recentGroups.some((group) =>
        group.workspaces.some((workspace) => workspace.workspaceKey === selectedKey),
      );
    setRecentSelectionKey(selectionInRecent ? selectedKey : null);
  }, [modelActive, recentGroups, selectedKey]);
  const nextSectionChangeAt = projection.sections.nextChangeAt;
  useEffect(() => {
    if (nextSectionChangeAt === null) return;
    const timer = setTimeout(
      () => setNow(Date.now()),
      Math.max(0, nextSectionChangeAt - Date.now()) + SECTION_CHANGE_SLACK_MS,
    );
    return () => clearTimeout(timer);
  }, [nextSectionChangeAt]);
  const value = useMemo(
    () => ({
      ...list,
      projects: filteredProjects,
      allProjects: list.projects,
      resolvedProjectFilters,
      hasProjectsBeforeFilter: list.projects.length > 0,
      workspaceEntriesByKey: filteredWorkspaceEntriesByKey,
      groupMode,
      workspaceGroups: projection.workspaceGroups,
      projectIconTargets: projection.projectIconTargets,
      pinnedGroups: projection.pinnedGroups,
      collapsedProjectKeys,
      toggleProjectCollapsed,
      shortcutModel: projection.shortcutModel,
      sections: projection.sections,
    }),
    [
      resolvedProjectFilters,
      collapsedProjectKeys,
      groupMode,
      list,
      filteredProjects,
      projection,
      toggleProjectCollapsed,
      filteredWorkspaceEntriesByKey,
    ],
  );

  return <SidebarModelContext.Provider value={value}>{children}</SidebarModelContext.Provider>;
}

export function useSidebarModel(): SidebarModel {
  const model = useContext(SidebarModelContext);
  if (!model) throw new Error("SidebarModelProvider is required");
  return model;
}
