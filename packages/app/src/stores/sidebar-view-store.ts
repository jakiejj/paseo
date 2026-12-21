import { SIDEBAR_SORTS, type SidebarSort } from "@/components/sidebar/sidebar-sort";
import AsyncStorage from "@react-native-async-storage/async-storage";
import { create } from "zustand";
import { persist, type StateStorage } from "zustand/middleware";
import { z } from "zod";
import { workspaceLabelKey } from "@getpaseo/protocol/workspace-labels";
import { createValidatedPersistStorage } from "@/storage/validated-persist-storage";
import { DEFAULT_RECENT_WINDOW, type RecentWindow } from "@/components/sidebar/sidebar-sections";

/** "none" is one flat list with no group headers. */
export type SidebarGroupMode = "project" | "status" | "none";

const SIDEBAR_VIEW_STORAGE_KEY = "sidebar-view";
const LEGACY_SIDEBAR_GROUP_MODE_STORAGE_KEY = "sidebar-group-mode";
const SIDEBAR_VIEW_STORE_VERSION = 9;

/**
 * The key standing for "this workspace carries no labels at all".
 *
 * `normalizeWorkspaceLabelName` trims, so no real label can ever normalize to the empty string
 * and nothing in `labels` can collide with it. That is the whole reason the empty string is the
 * choice: a sentinel like `"__unlabelled__"` would be a name a person is free to type.
 */
export const SIDEBAR_UNLABELLED_LABEL_KEY = "";

/**
 * What the sidebar's Labels page currently says.
 *
 * The labels pinned to, keyed by `workspaceLabelKey`, exactly as `hostFilters` holds server ids:
 * empty means "every label", non-empty includes workspaces carrying any selected label.
 */
export interface SidebarLabelFilter {
  labels: string[];
}

export function hasActiveSidebarLabelFilter(filter: SidebarLabelFilter): boolean {
  return filter.labels.length > 0;
}

/**
 * Include/exclude toggle over an allowlist, shared by the host and project filters.
 *
 * Both filters answer the same question — "is this one of the things I pinned the sidebar to" —
 * so they share the operation. The label filter does not: its keys go through
 * `workspaceLabelKey` first, which is a different identity.
 */
function toggleFilterEntry(list: readonly string[], key: string): string[] {
  return list.includes(key) ? list.filter((entry) => entry !== key) : [...list, key];
}

interface SidebarViewStoreState {
  groupMode: SidebarGroupMode;
  workspaceSort: SidebarSort;
  showBackground: boolean;
  // Empty means "all hosts". A non-empty list pins the sidebar to those hosts.
  hostFilters: string[];
  /**
   * Empty means "all projects". A non-empty list is an allowlist over
   * `SidebarProjectEntry.viewKey` — the same key the project sections are built from.
   *
   * There is deliberately no `reconcileProjectFilters` counterpart to `reconcileHostFilters`.
   * The project list is narrowed by the host filter and is empty before any host connects, so
   * reconciling against it would silently destroy the filter on every cold start and every
   * host-filter change. Stale keys are resolved away at read time instead — see
   * `resolveActiveProjectFilters`.
   */
  projectFilters: string[];
  labelFilter: SidebarLabelFilter;
  /**
   * Projects this device starred. Only projects with a TypeScript-host placement read it; Rust
   * hosts store `favorite` on the workspace (docs/rs-accounts.md, "Favorites").
   */
  projectFavorites: string[];
  setProjectFavorites: (projectFavorites: string[]) => void;
  /** Rust hosts this device has written its local stars to; the import runs once per host. */
  favoritesImportedHosts: string[];
  /** Marks `serverId` imported and drops the stars that now live on the daemon. */
  completeFavoritesImport: (serverId: string, dropped: readonly string[]) => void;
  /** How far back the sidebar's Recent section reaches (Rust builds). */
  recentWindow: RecentWindow;
  setRecentWindow: (window: RecentWindow) => void;
  toggleBackground: () => void;
  setGroupMode: (mode: SidebarGroupMode) => void;
  setWorkspaceSort: (sort: SidebarSort) => void;
  toggleHostFilter: (serverId: string) => void;
  clearHostFilters: () => void;
  focusHost: (serverId: string) => void;
  /** Narrows the sidebar to a set of hosts, such as one cluster's members. Empty shows all. */
  focusHosts: (serverIds: readonly string[]) => void;
  toggleProjectFilter: (viewKey: string) => void;
  clearProjectFilters: () => void;
  toggleLabelFilter: (name: string) => void;
  clearLabelFilter: () => void;
  reconcileHostFilters: (serverIds: readonly string[]) => void;
}

interface SidebarViewPersistedState {
  groupMode: SidebarGroupMode;
  workspaceSort: SidebarSort;
  showBackground: boolean;
  hostFilters: string[];
  projectFilters: string[];
  labelFilter: SidebarLabelFilter;
  projectFavorites?: string[];
  favoritesImportedHosts?: string[];
  recentWindow?: RecentWindow;
}

const PersistedSidebarGroupModeSchema = z.enum(["project", "status", "none", "label"]);
const SidebarLabelFilterSchema = z.object({
  labels: z.array(z.string()),
});
// Not strict: a newer build saves fields this one does not know, and a strict schema would
// reset the whole arrangement when someone goes back a version.
const SidebarViewPersistedStateSchema = z.object({
  workspaceSort: z.enum(SIDEBAR_SORTS).optional(),
  showBackground: z.boolean().optional(),
  groupMode: PersistedSidebarGroupModeSchema.optional(),
  hostFilters: z.array(z.string()).optional(),
  hostFilter: z.string().nullable().optional(),
  projectFilters: z.array(z.string()).optional(),
  groupModeByServerId: z.record(z.string(), PersistedSidebarGroupModeSchema).optional(),
  labelFilter: SidebarLabelFilterSchema.optional(),
  // COMPAT(sidebarFold): "always" and expandedFoldProjectKeys come from the version 8 fold, read
  // so its state still validates and migrates; remove after 2027-03-01.
  projectFavorites: z.array(z.string()).optional(),
  // Optional, so state saved before the import (and by builds without it) still validates.
  favoritesImportedHosts: z.array(z.string()).optional(),
  recentWindow: z.enum(["24h", "3d", "7d", "off", "always"]).optional(),
  expandedFoldProjectKeys: z.array(z.string()).optional(),
});

type SidebarViewStorageState = z.infer<typeof SidebarViewPersistedStateSchema>;

function readLegacyGroupMode(persistedState: SidebarViewStorageState): SidebarGroupMode | null {
  const groupModeByServerId = persistedState.groupModeByServerId;
  if (!groupModeByServerId) {
    return null;
  }

  const modes = Object.values(groupModeByServerId);
  if (modes.length === 0) return null;
  return modes.includes("status") ? "status" : "project";
}

// A persisted legacy `"label"` value folds to project.
function readGroupMode(groupMode: SidebarViewStorageState["groupMode"]): SidebarGroupMode {
  return groupMode === "status" || groupMode === "none" ? groupMode : "project";
}

// Reads the host filter from any persisted shape: the current `hostFilters` array, or the
// pre-v2 single `hostFilter` string (null/absent meant "all hosts").
function readHostFilters(persistedState: SidebarViewStorageState): string[] {
  const hostFilters = persistedState.hostFilters;
  if (hostFilters) {
    return hostFilters;
  }
  // COMPAT(sidebarHostFilters): added in v0.1.102, remove after 2026-12-30 once pre-v2 persisted
  // sidebar state (a single `hostFilter` string) has aged out.
  const legacyHostFilter = persistedState.hostFilter;
  return legacyHostFilter ? [legacyHostFilter] : [];
}

// The fold's "always" kept every workspace in its project; with sections that is Recent off.
function readRecentWindow(value: SidebarViewStorageState["recentWindow"]): RecentWindow {
  if (value === "always") return "off";
  return value ?? DEFAULT_RECENT_WINDOW;
}

export function migrateSidebarViewState(persistedState: unknown): SidebarViewPersistedState {
  const result = SidebarViewPersistedStateSchema.safeParse(persistedState);
  if (!result.success) {
    return {
      showBackground: false,
      groupMode: "project",
      workspaceSort: "created",
      hostFilters: [],
      projectFilters: [],
      labelFilter: emptyLabelFilter(),
    };
  }
  const state = result.data;

  const legacyGroupMode = readLegacyGroupMode(state);
  if (legacyGroupMode) {
    return {
      showBackground: false,
      groupMode: legacyGroupMode,
      workspaceSort: "created",
      hostFilters: [],
      projectFilters: [],
      labelFilter: emptyLabelFilter(),
      ...readProjectFavorites(state),
    };
  }

  return {
    showBackground: state.showBackground ?? false,
    groupMode: readGroupMode(state.groupMode),
    workspaceSort: state.workspaceSort ?? "created",
    hostFilters: readHostFilters(state),
    projectFilters: state.projectFilters ?? [],
    labelFilter: state.labelFilter
      ? normalizeSidebarLabelFilter(state.labelFilter)
      : emptyLabelFilter(),
    recentWindow: readRecentWindow(state.recentWindow),
    ...readProjectFavorites(state),
  };
}

// Spread, not assigned: an `undefined` key would overwrite the store's current favorites when the
// migrated state is merged in, and state saved before version 9 has none to carry.
function readProjectFavorites(
  state: SidebarViewStorageState,
): Pick<SidebarViewPersistedState, "projectFavorites" | "favoritesImportedHosts"> {
  return {
    ...(state.projectFavorites ? { projectFavorites: state.projectFavorites } : {}),
    ...(state.favoritesImportedHosts
      ? { favoritesImportedHosts: state.favoritesImportedHosts }
      : {}),
  };
}

/**
 * Re-keys a persisted filter through `workspaceLabelKey`, so the invariant on `labels` holds for
 * state that was written by an older build of this page rather than by the current one.
 */
function normalizeSidebarLabelFilter(filter: SidebarLabelFilter): SidebarLabelFilter {
  const labels = new Set(filter.labels.map(workspaceLabelKey));
  return { labels: [...labels] };
}

export function createSidebarViewStorage(
  backingStorage: StateStorage = AsyncStorage,
): StateStorage {
  return {
    getItem: async (name) => {
      const value = await backingStorage.getItem(name);
      if (value !== null || name !== SIDEBAR_VIEW_STORAGE_KEY) {
        return value;
      }
      return backingStorage.getItem(LEGACY_SIDEBAR_GROUP_MODE_STORAGE_KEY);
    },
    setItem: (name, value) => backingStorage.setItem(name, value),
    removeItem: (name) => backingStorage.removeItem(name),
  };
}

export const useSidebarViewStore = create<SidebarViewStoreState>()(
  persist(
    (set) => ({
      showBackground: false,
      groupMode: "project",
      workspaceSort: "created",
      hostFilters: [],
      projectFilters: [],
      labelFilter: emptyLabelFilter(),
      projectFavorites: [],
      setProjectFavorites: (projectFavorites) => set({ projectFavorites }),
      favoritesImportedHosts: [],
      completeFavoritesImport: (serverId, dropped) =>
        set((state) => {
          const drop = new Set(dropped);
          return {
            projectFavorites: state.projectFavorites.filter((alias) => !drop.has(alias)),
            favoritesImportedHosts: state.favoritesImportedHosts.includes(serverId)
              ? state.favoritesImportedHosts
              : [...state.favoritesImportedHosts, serverId],
          };
        }),
      recentWindow: DEFAULT_RECENT_WINDOW,
      setRecentWindow: (recentWindow) => set({ recentWindow }),
      toggleBackground: () => set((state) => ({ showBackground: !state.showBackground })),
      setGroupMode: (mode) => set({ groupMode: mode }),
      setWorkspaceSort: (workspaceSort) => set({ workspaceSort }),
      toggleHostFilter: (serverId) =>
        set((state) => ({ hostFilters: toggleFilterEntry(state.hostFilters, serverId) })),
      clearHostFilters: () => set({ hostFilters: [] }),
      // An explicit navigation target must not be hidden by another host's facets.
      focusHost: (serverId) =>
        set({ hostFilters: [serverId], projectFilters: [], labelFilter: emptyLabelFilter() }),
      focusHosts: (serverIds) =>
        set({ hostFilters: [...serverIds], projectFilters: [], labelFilter: emptyLabelFilter() }),
      toggleProjectFilter: (viewKey) =>
        set((state) => ({ projectFilters: toggleFilterEntry(state.projectFilters, viewKey) })),
      clearProjectFilters: () => set({ projectFilters: [] }),
      toggleLabelFilter: (name) =>
        set((state) => {
          const key = workspaceLabelKey(name);
          const labels = state.labelFilter.labels.includes(key)
            ? state.labelFilter.labels.filter((label) => label !== key)
            : [...state.labelFilter.labels, key];
          return { labelFilter: { ...state.labelFilter, labels } };
        }),
      clearLabelFilter: () => set({ labelFilter: emptyLabelFilter() }),
      reconcileHostFilters: (serverIds) =>
        set((state) => {
          if (state.hostFilters.length === 0) {
            return state;
          }
          const allowed = new Set(serverIds);
          const next = state.hostFilters.filter((id) => allowed.has(id));
          if (next.length === state.hostFilters.length) {
            return state;
          }
          return { hostFilters: next };
        }),
    }),
    {
      name: SIDEBAR_VIEW_STORAGE_KEY,
      version: SIDEBAR_VIEW_STORE_VERSION,
      storage: createValidatedPersistStorage(
        createSidebarViewStorage(),
        SidebarViewPersistedStateSchema,
      ),
      partialize: (state) => ({
        showBackground: state.showBackground ?? false,
        groupMode: state.groupMode,
        workspaceSort: state.workspaceSort,
        hostFilters: state.hostFilters,
        projectFilters: state.projectFilters,
        labelFilter: state.labelFilter,
        projectFavorites: state.projectFavorites,
        favoritesImportedHosts: state.favoritesImportedHosts,
        recentWindow: state.recentWindow,
      }),
      migrate: migrateSidebarViewState,
    },
  ),
);

function emptyLabelFilter(): SidebarLabelFilter {
  return { labels: [] };
}
