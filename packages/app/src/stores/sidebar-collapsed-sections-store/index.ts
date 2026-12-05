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
  toggleProjectCollapsed,
  toggleSectionCollapsed,
  setSectionProjectExpanded,
  toggleSectionProjectFold,
  toggleShowAllProjects,
  toggleWorkspaceGroupCollapsed,
  type FoldableSidebarSection,
  type SidebarFoldSection,
} from "./state";

interface SidebarCollapsedSectionsState extends CollapsedProjectsState {
  toggleProjectCollapsed: (projectKey: string) => void;
  setProjectCollapsed: (projectKey: string, collapsed: boolean) => void;
  toggleWorkspaceGroupCollapsed: (workspaceGroupKey: string) => void;
  toggleSectionCollapsed: (section: CollapsibleSidebarSection) => void;
  toggleShowAllProjects: () => void;
  toggleSectionProjectFold: (section: FoldableSidebarSection, projectViewKey: string) => void;
  setSectionProjectExpanded: (
    section: SidebarFoldSection,
    projectViewKeys: readonly string[],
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
      showAllProjects: false,
      expandedFavoriteProjectKeys: new Set(),
      expandedRecentProjectKeys: new Set(),
      toggleProjectCollapsed: (projectKey) =>
        set((state) => toggleProjectCollapsed(state, projectKey)),
      setProjectCollapsed: (projectKey, collapsed) =>
        set((state) => setProjectCollapsed(state, projectKey, collapsed)),
      toggleWorkspaceGroupCollapsed: (workspaceGroupKey) =>
        set((state) => toggleWorkspaceGroupCollapsed(state, workspaceGroupKey)),
      toggleSectionCollapsed: (section) => set((state) => toggleSectionCollapsed(state, section)),
      toggleShowAllProjects: () => set((state) => toggleShowAllProjects(state)),
      toggleSectionProjectFold: (section, projectViewKey) =>
        set((state) => toggleSectionProjectFold(state, section, projectViewKey)),
      setSectionProjectExpanded: (section, projectViewKeys) =>
        set((state) => setSectionProjectExpanded(state, section, projectViewKeys)),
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
