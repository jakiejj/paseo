import { useState, useEffect, useMemo } from "react";
import { useSidebarLocalActivity } from "../../use-sidebar-local-activity";
import { splitSidebarSections, recentWindowMs } from "../../sidebar-sections";
import { publishSidebarFoldTargets } from "../../sidebar-fold-all";
import { useSidebarCollapsedSectionsStore } from "@/stores/sidebar-collapsed-sections-store";
import { foldedKeysFor } from "@/stores/sidebar-collapsed-sections-store/state";
import { useSidebarViewStore } from "@/stores/sidebar-view-store";
import { useActiveWorkspaceSelection } from "@/stores/navigation-active-workspace-store";
import { isRustDaemonAdapterBuild } from "@/rust-host/adapter-build";
import { splitPinnedSidebarGroups } from "@/hooks/use-sidebar-pins";
import type { SidebarProjectionInput } from "./types";

// FORK(sidebar-sections): the visual and keyboard-only producers share this partition.
export function useProjectSections({
  projects,
  unownedWorkspaces,
  pinnedKeys,
  pinnedWorkspaceOrder,
  workspaceEntriesByKey,
  groupMode,
  workspacesCollapsed,
}: Pick<
  SidebarProjectionInput,
  | "projects"
  | "unownedWorkspaces"
  | "pinnedKeys"
  | "pinnedWorkspaceOrder"
  | "workspaceEntriesByKey"
  | "groupMode"
  | "workspacesCollapsed"
>) {
  const enabled = groupMode === "project";
  const rust = enabled && isRustDaemonAdapterBuild;
  const recentWindow = useSidebarViewStore((s) => s.recentWindow);
  const state = useSidebarCollapsedSectionsStore();
  const localActivityAtByKey = useSidebarLocalActivity(workspaceEntriesByKey, rust);
  const [now, setNow] = useState(Date.now);
  const selection = useActiveWorkspaceSelection();
  const selectedKey = selection ? `${selection.serverId}:${selection.workspaceId}` : null;
  const [recentKey, setRecentKey] = useState<string | null>(null);
  const retainedRecentWorkspaceKey = recentKey === selectedKey ? recentKey : null;
  const groups = useMemo(() => {
    if (!enabled) return null;
    const pinned = splitPinnedSidebarGroups({
      projects,
      unownedWorkspaces,
      keys: pinnedKeys,
      pinnedWorkspaceOrder,
    });
    const split = splitSidebarSections({
      projects: pinned.unpinnedProjects,
      entriesByKey: workspaceEntriesByKey,
      localActivityAtByKey,
      now,
      recentWindowMs: rust ? recentWindowMs(recentWindow) : null,
      retainedRecentWorkspaceKey,
    });
    return { ...split, pinned };
  }, [
    enabled,
    rust,
    projects,
    unownedWorkspaces,
    pinnedKeys,
    pinnedWorkspaceOrder,
    workspaceEntriesByKey,
    localActivityAtByKey,
    now,
    recentWindow,
    retainedRecentWorkspaceKey,
  ]);
  useEffect(() => {
    setRecentKey(
      selectedKey &&
        groups?.recent.some((g) => g.workspaces.some((w) => w.workspaceKey === selectedKey))
        ? selectedKey
        : null,
    );
  }, [groups, selectedKey]);
  const next = groups?.nextChangeAt;
  useEffect(() => {
    if (next == null) return;
    const timer = setTimeout(() => setNow(Date.now()), Math.max(0, next - Date.now()) + 1000);
    return () => clearTimeout(timer);
  }, [next]);
  const sections = useMemo(() => {
    if (!groups) return null;
    const byKey = new Map(projects.map((p) => [p.viewKey, p]));
    const upper = (["favorites", "recent", "fromAgents"] as const).map((kind) => {
      const collapsed = {
        favorites: state.collapsedFavorites,
        recent: state.collapsedRecent,
        fromAgents: state.collapsedFromAgents,
      }[kind];
      const expanded = {
        favorites: state.expandedFavoriteProjectKeys,
        recent: state.expandedRecentProjectKeys,
        fromAgents: state.expandedFromAgentsProjectKeys,
      }[kind];
      const items = groups[kind].map((g) => ({
        ...byKey.get(g.projectViewKey)!,
        workspaces: g.workspaces,
      }));
      return { kind, collapsed, items, folded: foldedKeysFor(expanded, items) };
    });
    return {
      rust,
      upper,
      projects: groups.projects,
      showProjects: !rust || state.showAllProjects,
      pinned: groups.pinned,
    };
  }, [groups, projects, rust, state]);
  useEffect(() => {
    if (!sections) return;
    const [favorites, recent, fromAgents] = sections.upper;
    const targets = (all: boolean) => {
      const aliases = (section: typeof favorites) =>
        !all && (section.collapsed || (rust && workspacesCollapsed))
          ? []
          : section.items.map((p) => p.aliases);
      return {
        favorites: aliases(favorites!),
        recent: aliases(recent!),
        fromAgents: aliases(fromAgents!),
        projects:
          sections.showProjects && (all || !workspacesCollapsed)
            ? sections.projects.map((p) => p.aliases)
            : [],
      };
    };
    return publishSidebarFoldTargets(targets(false), targets(true));
  }, [sections, rust, workspacesCollapsed]);
  return sections;
}
export type ProjectSections = NonNullable<ReturnType<typeof useProjectSections>>;
