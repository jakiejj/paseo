import { useState, useEffect, useMemo } from "react";
import { useSidebarLocalActivity } from "../../use-sidebar-local-activity";
import { splitSidebarSections, recentWindowMs } from "../../sidebar-sections";
import { publishSidebarFoldTargets } from "../../sidebar-fold-all";
import { useSidebarCollapsedSectionsStore } from "@/stores/sidebar-collapsed-sections-store";
import { useSidebarViewStore } from "@/stores/sidebar-view-store";
import { useActiveWorkspaceSelection } from "@/stores/navigation-active-workspace-store";
import { isRustDaemonAdapterBuild } from "@/rust-host/adapter-build";
import { splitPinnedSidebarGroups } from "@/hooks/use-sidebar-pins";
import { isRustHost } from "@/rust-v2/favorite";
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
  const projectFavorites = useSidebarViewStore((s) => s.projectFavorites);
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
      projectFavorites,
      isRustHost,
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
    projectFavorites,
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
    const upper = [
      { kind: "favorites", collapsed: state.collapsedFavorites, items: groups.favorites },
      { kind: "recent", collapsed: state.collapsedRecent, items: groups.recent },
    ] as const;
    return {
      rust,
      upper,
      projects: groups.projects,
      showProjects: !rust || state.showAllProjects,
      pinned: groups.pinned,
    };
  }, [groups, rust, state]);
  useEffect(() => {
    if (!sections) return;
    const [favorites, recent] = sections.upper;
    const targets = (all: boolean) => {
      const aliases = (section: (typeof sections.upper)[number]) =>
        !all && (section.collapsed || (rust && workspacesCollapsed))
          ? []
          : section.items.map((p) => p.aliases);
      return {
        favorites: aliases(favorites),
        recent: aliases(recent),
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
