import AsyncStorage from "@react-native-async-storage/async-storage";
import { create } from "zustand";
import { persist } from "zustand/middleware";
import { createValidatedPersistStorage } from "@/storage/validated-persist-storage";
import {
  type CollapsedProjectsState,
  type PersistedCollapsedProjects,
  mergePersistedCollapsedProjects,
  PersistedCollapsedProjectsSchema,
  serializeCollapsedProjects,
  setProjectCollapsed,
  type CollapsibleSidebarSection,
  toggleArchivedExpanded,
  togglePluginsCollapsed,
  toggleWorkspacesCollapsed,
  toggleProjectCollapsed,
  toggleSectionCollapsed,
  setSectionProjectExpanded,
  setSectionProjectsFolded,
  toggleSectionProjectFold,
  toggleShowAllProjects,
  toggleWorkspaceGroupCollapsed,
  type FoldableSidebarSection,
  type SidebarFoldSection,
} from "./state";

interface SidebarCollapsedSectionsState extends CollapsedProjectsState {
  toggleProjectCollapsed: (aliases: readonly string[]) => void;
  setProjectCollapsed: (aliases: readonly string[], collapsed: boolean) => void;
  toggleWorkspaceGroupCollapsed: (workspaceGroupKey: string) => void;
  toggleSectionCollapsed: (section: CollapsibleSidebarSection) => void;
  toggleWorkspacesCollapsed: () => void;
  togglePluginsCollapsed: () => void;
  toggleArchivedExpanded: () => void;
  toggleShowAllProjects: () => void;
  toggleSectionProjectFold: (section: FoldableSidebarSection, aliases: readonly string[]) => void;
  setSectionProjectExpanded: (
    section: SidebarFoldSection,
    projectViewKeys: readonly string[],
  ) => void;
  /** Fold (or expand) one section's given projects, each by its aliases. */
  setSectionProjectsFolded: (
    section: SidebarFoldSection,
    projects: readonly (readonly string[])[],
    folded: boolean,
  ) => void;
}

export const useSidebarCollapsedSectionsStore = create<SidebarCollapsedSectionsState>()(
  persist<SidebarCollapsedSectionsState, [], [], PersistedCollapsedProjects>(
    (set) => ({
      expandedProjectKeys: new Set(),
      collapsedWorkspaceGroupKeys: new Set(),
      collapsedPinned: false,
      collapsedFavorites: false,
      collapsedRecent: false,
      collapsedFromAgents: false,
      showAllProjects: false,
      expandedFavoriteProjectKeys: new Set(),
      expandedRecentProjectKeys: new Set(),
      expandedFromAgentsProjectKeys: new Set(),
      collapsedWorkspaces: false,
      collapsedPlugins: false,
      expandedArchived: false,
      toggleProjectCollapsed: (aliases) => set((state) => toggleProjectCollapsed(state, aliases)),
      setProjectCollapsed: (aliases, collapsed) =>
        set((state) => setProjectCollapsed(state, aliases, collapsed)),
      toggleWorkspaceGroupCollapsed: (workspaceGroupKey) =>
        set((state) => toggleWorkspaceGroupCollapsed(state, workspaceGroupKey)),
      toggleSectionCollapsed: (section) => set((state) => toggleSectionCollapsed(state, section)),
      toggleWorkspacesCollapsed: () => set((state) => toggleWorkspacesCollapsed(state)),
      togglePluginsCollapsed: () => set((state) => togglePluginsCollapsed(state)),
      toggleArchivedExpanded: () => set((state) => toggleArchivedExpanded(state)),
      toggleShowAllProjects: () => set((state) => toggleShowAllProjects(state)),
      toggleSectionProjectFold: (section, aliases) =>
        set((state) => toggleSectionProjectFold(state, section, aliases)),
      setSectionProjectExpanded: (section, projectViewKeys) =>
        set((state) => setSectionProjectExpanded(state, section, projectViewKeys)),
      setSectionProjectsFolded: (section, projects, folded) =>
        set((state) => setSectionProjectsFolded(state, section, projects, folded)),
    }),
    {
      name: "sidebar-collapsed-sections",
      storage: createValidatedPersistStorage(AsyncStorage, PersistedCollapsedProjectsSchema),
      partialize: (state) => serializeCollapsedProjects(state),
      merge: (persistedState, currentState) =>
        mergePersistedCollapsedProjects(persistedState, currentState),
    },
  ),
);
