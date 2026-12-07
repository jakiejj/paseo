import React, { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { I18nextProvider } from "react-i18next";
import { SafeAreaProvider } from "react-native-safe-area-context";
import { PortalProvider } from "@gorhom/portal";

// Favorites, Recent and Show more are the Rust-build layout.
vi.mock("@/rust-host/adapter-build", () => ({ isRustDaemonAdapterBuild: true }));
vi.mock("expo-router", () => ({
  router: { dismissTo: vi.fn(), navigate: vi.fn(), push: vi.fn(), replace: vi.fn() },
  useLocalSearchParams: () => ({}),
  usePathname: () => "/",
}));
vi.mock("@/rust-v2/favorite", () => ({
  useWorkspaceFavoriteAction: () => null,
}));

import { SidebarModelProvider, useSidebarModel } from "@/components/sidebar/sidebar-model";
import { SidebarWorkspaceList } from "@/components/sidebar-workspace-list";
import { SidebarWorkspacesFoldMenu } from "@/components/sidebar/sidebar-fold-menu";
import { ToastProvider } from "@/contexts/toast-context";
import { FloatingPanelPortalHost } from "@/components/ui/floating-panel-portal";
import { defaultHostAppearance } from "@/hosts/appearance";
import { i18n } from "@/i18n/i18next";
import { KeyboardActionDispatcherProvider } from "@/keyboard/keyboard-action-dispatcher-context";
import { getHostRuntimeStore } from "@/runtime/host-runtime";
import { useSessionStore, type WorkspaceDescriptor } from "@/stores/session-store";
import {
  foldAllSidebarProjects,
  toggleFoldAllSidebarProjects,
  unfoldAllSidebarProjects,
} from "@/components/sidebar/sidebar-fold-all";
import { useSidebarCollapsedSectionsStore } from "@/stores/sidebar-collapsed-sections-store";
import { useSidebarLocalActivityStore } from "@/stores/sidebar-local-activity-store";
import { useSidebarOrderStore } from "@/stores/sidebar-order-store";
import { seedRuntimeWorkspaces } from "@/test/seed-session";
import type { HostProfile } from "@/types/host-connection";

vi.stubGlobal("React", React);
vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);

const SERVER_ID = "fold-host";
const HOUR = 60 * 60 * 1000;
const NOW = Date.parse("2026-12-04T12:00:00.000Z");

function byTestId(id: string): HTMLElement | null {
  return document.querySelector<HTMLElement>(`[data-testid="${CSS.escape(id)}"]`);
}

function workspace(
  id: string,
  projectId: string,
  overrides: Partial<WorkspaceDescriptor> = {},
): WorkspaceDescriptor {
  return {
    createdAt: null,
    lastUserMessageAt: null,
    id,
    projectId,
    projectDisplayName: projectId,
    projectRootPath: `/repo/${projectId}`,
    workspaceDirectory: `/repo/${projectId}/${id}`,
    projectKind: "git",
    workspaceKind: "worktree",
    name: id,
    status: "done",
    statusEnteredAt: new Date(NOW - 72 * HOUR),
    archivingAt: null,
    diffStat: null,
    scripts: [],
    ...overrides,
  };
}

/**
 * alpha: one favorite, one recent and one older workspace, so it heads a group in all three
 * sections. beta: a running workspace (Recent) and an old one (Show more). gamma: Show more only.
 */
const FIXTURE: WorkspaceDescriptor[] = [
  workspace("fav-a", "alpha", { favorite: true, statusEnteredAt: new Date(NOW - 3 * HOUR) }),
  workspace("rec-a", "alpha", { statusEnteredAt: new Date(NOW - 2 * HOUR) }),
  workspace("old-a", "alpha"),
  workspace("rec-b", "beta", { status: "running", statusEnteredAt: new Date(NOW - 50 * HOUR) }),
  workspace("old-b", "beta"),
  workspace("old-g", "gamma"),
];

function makeHost(): HostProfile {
  const at = "2026-12-01T00:00:00.000Z";
  return {
    serverId: SERVER_ID,
    label: "Fold host",
    appearance: defaultHostAppearance(),
    lifecycle: {},
    connections: [],
    preferredConnectionId: null,
    createdAt: at,
    updatedAt: at,
  };
}

function setHosts(hosts: HostProfile[]) {
  (
    getHostRuntimeStore() as unknown as { setHostsAndSync: (h: HostProfile[]) => void }
  ).setHostsAndSync(hosts);
}

let projectAliases: ReadonlyMap<string, readonly string[]> = new Map();

function ModelList() {
  const model = useSidebarModel();
  projectAliases = new Map(model.projects.map((p) => [p.projectName, p.aliases]));
  return (
    <SidebarWorkspaceList
      workspaceGroups={model.workspaceGroups}
      projectIconTargets={model.projectIconTargets}
      pinnedGroups={model.pinnedGroups}
      sections={model.sections}
      projects={model.projects}
      hasProjectsBeforeFilter={model.hasProjectsBeforeFilter}
      hasActiveProjectFilter={false}
      workspaceEntriesByKey={model.workspaceEntriesByKey}
      collapsedProjectKeys={model.collapsedProjectKeys}
      onToggleProjectCollapsed={model.toggleProjectCollapsed}
      shortcutIndexByWorkspaceKey={model.shortcutModel.shortcutIndexByWorkspaceKey}
      groupMode={model.groupMode}
    />
  );
}

type Section = "favorites" | "recent" | "projects";

/** Every project row a section renders, by project name: true when folded. */
function rowFolds(section: Section): Record<string, boolean> {
  const result: Record<string, boolean> = {};
  const nameOf = (viewKey: string) =>
    Array.from(projectAliases).find(([, aliases]) => aliases.includes(viewKey))?.[0] ?? viewKey;
  if (section === "projects") {
    // Show more's project rows are the ones outside Favorites and Recent.
    const rows = Array.from(
      document.querySelectorAll<HTMLElement>('[data-testid^="sidebar-project-row-"]'),
    ).filter(
      (row) =>
        row.closest(
          '[data-testid="sidebar-favorites-section"], [data-testid="sidebar-recent-section"]',
        ) === null,
    );
    for (const row of rows) {
      const viewKey = row.dataset.testid!.slice("sidebar-project-row-".length);
      result[nameOf(viewKey)] = byTestId(`sidebar-workspace-list-${viewKey}`) === null;
    }
    return result;
  }
  const prefix = `sidebar-${section}-section-project-`;
  for (const group of document.querySelectorAll<HTMLElement>(`[data-testid^="${prefix}"]`)) {
    const viewKey = group.dataset.testid!.slice(prefix.length);
    result[nameOf(viewKey)] =
      group.querySelector('[data-testid^="sidebar-workspace-row-"]') === null;
  }
  return result;
}

function allRowFolds() {
  return {
    favorites: rowFolds("favorites"),
    recent: rowFolds("recent"),
    projects: rowFolds("projects"),
  };
}

const MENUS = {
  favorites: "sidebar-favorites-section-fold-menu",
  recent: "sidebar-recent-section-fold-menu",
  projects: "sidebar-projects-show-more-fold-menu",
  header: "sidebar-projects-fold-menu",
} as const;
type Menu = keyof typeof MENUS;

interface ItemsState {
  fold: boolean;
  unfold: boolean;
}

function itemEnabled(id: string): boolean {
  const item = byTestId(id);
  expect(item, id).not.toBeNull();
  return item!.getAttribute("aria-disabled") !== "true";
}

async function openMenu(menu: Menu) {
  const id = MENUS[menu];
  const trigger = byTestId(id);
  expect(trigger, id).not.toBeNull();
  await act(async () => trigger!.click());
  await vi.waitFor(() => expect(byTestId(`${id}-fold`)).not.toBeNull());
}

function openItems(menu: Menu): ItemsState {
  const id = MENUS[menu];
  return { fold: itemEnabled(`${id}-fold`), unfold: itemEnabled(`${id}-unfold`) };
}

async function closeMenu(menu: Menu) {
  const id = MENUS[menu];
  await act(async () => {
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
  });
  await vi.waitFor(() => expect(byTestId(`${id}-fold`)).toBeNull());
}

/** Opens a menu, reads both items' enabled state, and closes it. */
async function readMenu(menu: Menu): Promise<ItemsState> {
  await openMenu(menu);
  const state = openItems(menu);
  await closeMenu(menu);
  return state;
}

async function pick(menu: Menu, item: "fold" | "unfold") {
  await openMenu(menu);
  const id = `${MENUS[menu]}-${item}`;
  expect(itemEnabled(id), `${id} enabled`).toBe(true);
  await act(async () => byTestId(id)!.click());
  await vi.waitFor(() => expect(byTestId(id)).toBeNull());
  await settle();
}

/** Runs a state change the way a press does, then lets the list apply it. */
async function run(change: () => void) {
  await act(async () => change());
  await settle();
}

/** The list applies store changes on a timer, and the clock here is fake. */
async function settle() {
  await act(async () => {
    vi.advanceTimersByTime(100);
    await Promise.resolve();
  });
}

function store() {
  return useSidebarCollapsedSectionsStore.getState();
}

async function expandOnly(expanded: {
  favorites?: string[];
  recent?: string[];
  projects?: string[];
}) {
  const keysOf = (names: string[] | undefined) =>
    new Set((names ?? []).map((name) => projectAliases.get(name)![0]!));
  await act(async () => {
    useSidebarCollapsedSectionsStore.setState({
      expandedFavoriteProjectKeys: keysOf(expanded.favorites),
      expandedRecentProjectKeys: keysOf(expanded.recent),
      expandedProjectKeys: keysOf(expanded.projects),
    });
  });
  await settle();
}

const ALL_FOLDED = {
  favorites: { alpha: true },
  recent: { alpha: true, beta: true },
  projects: { alpha: true, beta: true, gamma: true },
};
const ALL_EXPANDED = {
  favorites: { alpha: false },
  recent: { alpha: false, beta: false },
  projects: { alpha: false, beta: false, gamma: false },
};

function Providers({ children }: { children: React.ReactNode }) {
  return (
    <QueryClientProvider client={new QueryClient()}>
      <I18nextProvider i18n={i18n}>
        <SafeAreaProvider>
          <KeyboardActionDispatcherProvider>
            <ToastProvider>
              <PortalProvider>{children}</PortalProvider>
            </ToastProvider>
          </KeyboardActionDispatcherProvider>
        </SafeAreaProvider>
      </I18nextProvider>
    </QueryClientProvider>
  );
}

let root: Root | null = null;
let container: HTMLElement | null = null;

async function mount(fixture: WorkspaceDescriptor[] = FIXTURE) {
  act(() => {
    setHosts([makeHost()]);
    useSessionStore.getState().initializeSession(SERVER_ID, null as unknown as DaemonClient);
    useSessionStore.getState().setHasHydratedWorkspaces(SERVER_ID, true);
    useSidebarOrderStore.setState({ projectOrder: [] });
    useSidebarLocalActivityStore.setState({ activityAtByKey: {} });
    seedRuntimeWorkspaces(SERVER_ID, new Map(fixture.map((entry) => [entry.id, entry])));
  });
  container = document.createElement("div");
  document.body.appendChild(container);
  const created = createRoot(container);
  root = created;
  act(() =>
    created.render(
      <Providers>
        <SidebarModelProvider active>
          <SidebarWorkspacesFoldMenu />
          <ModelList />
        </SidebarModelProvider>
        <FloatingPanelPortalHost />
      </Providers>,
    ),
  );
  await mounted();
}

/** Waits for the sidebar to show its rows. */
async function mounted() {
  await vi.waitFor(async () => {
    await settle();
    expect(byTestId(MENUS.header), document.body.innerHTML).not.toBeNull();
    expect(rowFolds("recent")).not.toEqual({});
  });
}

describe("sidebar Fold all / Unfold all", () => {
  beforeEach(() => {
    vi.useFakeTimers({ toFake: ["Date", "setTimeout", "clearTimeout"], now: NOW });
    useSidebarCollapsedSectionsStore.setState({
      expandedProjectKeys: new Set(),
      expandedFavoriteProjectKeys: new Set(),
      expandedRecentProjectKeys: new Set(),
      collapsedFavorites: false,
      collapsedRecent: false,
      collapsedPinned: false,
      showAllProjects: true,
    });
  });

  afterEach(() => {
    act(() => {
      root?.unmount();
      useSessionStore.getState().clearSession(SERVER_ID);
      setHosts([]);
    });
    container?.remove();
    root = null;
    container = null;
    vi.useRealTimers();
  });

  it("renders alpha in all three sections, beta in two, gamma in Show more, all folded", async () => {
    await mount();
    expect(allRowFolds()).toEqual(ALL_FOLDED);
  });

  for (const section of ["favorites", "recent", "projects"] as const) {
    it(`${section}'s menu folds and unfolds only its own rows, and its items follow`, async () => {
      await mount();
      expect(await readMenu(section)).toEqual({ fold: false, unfold: true });
      await pick(section, "unfold");
      expect(allRowFolds()).toEqual({ ...ALL_FOLDED, [section]: ALL_EXPANDED[section] });
      expect(await readMenu(section)).toEqual({ fold: true, unfold: false });
      await pick(section, "fold");
      expect(allRowFolds()).toEqual(ALL_FOLDED);
      expect(await readMenu(section)).toEqual({ fold: false, unfold: true });
    });
  }

  it("a section menu with some rows folded and some expanded enables both", async () => {
    await mount();
    await expandOnly({ recent: ["alpha"] });
    expect(rowFolds("recent")).toEqual({ alpha: false, beta: true });
    expect(await readMenu("recent")).toEqual({ fold: true, unfold: true });
  });

  it("the same project folds separately in each section", async () => {
    await mount();
    await expandOnly({ favorites: ["alpha"] });
    expect(allRowFolds()).toEqual({ ...ALL_FOLDED, favorites: { alpha: false } });
    expect(await readMenu("recent")).toEqual({ fold: false, unfold: true });
    expect(await readMenu("projects")).toEqual({ fold: false, unfold: true });
    expect(await readMenu("favorites")).toEqual({ fold: true, unfold: false });
  });

  it("the Workspaces header menu covers every section", async () => {
    await mount();
    expect(await readMenu("header")).toEqual({ fold: true, unfold: true });
    // Only a Recent row is expanded: the header's Fold all has something to do.
    await expandOnly({ recent: ["beta"] });
    expect(await readMenu("header")).toEqual({ fold: true, unfold: true });
    await pick("header", "unfold");
    expect(allRowFolds()).toEqual(ALL_EXPANDED);
    expect(await readMenu("header")).toEqual({ fold: true, unfold: false });
    for (const section of ["favorites", "recent", "projects"] as const) {
      expect(await readMenu(section)).toEqual({ fold: true, unfold: false });
    }
    await pick("header", "fold");
    expect(store()).toMatchObject({ collapsedFavorites: true, collapsedRecent: true });
    expect(allRowFolds()).toEqual({ favorites: {}, recent: {}, projects: ALL_FOLDED.projects });
    expect(await readMenu("header")).toEqual({ fold: false, unfold: true });
    await pick("header", "unfold");
    expect(store()).toMatchObject({ collapsedFavorites: false, collapsedRecent: false });
    expect(allRowFolds()).toEqual(ALL_EXPANDED);
  });

  it("an open menu's items follow the rows while it stays open", async () => {
    await mount();
    await openMenu("header");
    expect(openItems("header")).toEqual({ fold: true, unfold: true });
    await run(() => store().toggleSectionProjectFold("favorites", projectAliases.get("alpha")!));
    expect(rowFolds("favorites")).toEqual({ alpha: false });
    expect(openItems("header")).toEqual({ fold: true, unfold: true });
    await closeMenu("header");

    await openMenu("recent");
    expect(openItems("recent")).toEqual({ fold: false, unfold: true });
    await expandOnly({ recent: ["alpha", "beta"] });
    await settle();
    expect(openItems("recent")).toEqual({ fold: true, unfold: false });
    await closeMenu("recent");
  });

  it("the global toggle unfolds every section while any row is folded, then folds them", async () => {
    await mount();
    await expandOnly({ favorites: ["alpha"], recent: ["alpha", "beta"] });
    await run(toggleFoldAllSidebarProjects);
    expect(allRowFolds()).toEqual(ALL_EXPANDED);
    expect(store()).toMatchObject({ collapsedFavorites: false, collapsedRecent: false });
    expect(await readMenu("header")).toEqual({ fold: true, unfold: false });
    await run(toggleFoldAllSidebarProjects);
    expect(store()).toMatchObject({ collapsedFavorites: true, collapsedRecent: true });
    expect(allRowFolds()).toEqual({ favorites: {}, recent: {}, projects: ALL_FOLDED.projects });
    expect(await readMenu("header")).toEqual({ fold: false, unfold: true });
  });

  it("the Command Center's Fold all and Unfold all act on every section", async () => {
    await mount();
    await run(unfoldAllSidebarProjects);
    expect(allRowFolds()).toEqual(ALL_EXPANDED);
    expect(store()).toMatchObject({ collapsedFavorites: false, collapsedRecent: false });
    expect(await readMenu("header")).toEqual({ fold: true, unfold: false });
    await run(foldAllSidebarProjects);
    expect(store()).toMatchObject({ collapsedFavorites: true, collapsedRecent: true });
    expect(allRowFolds()).toEqual({ favorites: {}, recent: {}, projects: ALL_FOLDED.projects });
    expect(await readMenu("header")).toEqual({ fold: false, unfold: true });
  });

  it("a project expanded under another of its aliases reads as expanded everywhere", async () => {
    await mount();
    const aliases = projectAliases.get("alpha")!;
    expect(aliases.length).toBeGreaterThan(1);
    const other = aliases[aliases.length - 1]!;
    await run(() =>
      useSidebarCollapsedSectionsStore.setState({
        expandedFavoriteProjectKeys: new Set([other]),
        expandedRecentProjectKeys: new Set([other]),
        expandedProjectKeys: new Set([other]),
      }),
    );
    expect(allRowFolds()).toEqual({
      favorites: { alpha: false },
      recent: { alpha: false, beta: true },
      projects: { alpha: false, beta: true, gamma: true },
    });
    expect(await readMenu("favorites")).toEqual({ fold: true, unfold: false });
    expect(await readMenu("recent")).toEqual({ fold: true, unfold: true });
    await pick("header", "fold");
    expect(allRowFolds()).toEqual({ ...ALL_FOLDED, favorites: {}, recent: {} });
    expect(await readMenu("header")).toEqual({ fold: false, unfold: true });
  });

  it("a section collapsed by its own header is reopened by global Unfold all", async () => {
    await mount();
    await expandOnly({ favorites: ["alpha"] });
    await run(() => store().toggleSectionCollapsed("favorites"));
    expect(rowFolds("favorites")).toEqual({});
    expect(await readMenu("favorites")).toEqual({ fold: false, unfold: false });
    // The global menu still sees the remembered group row and can unfold the collapsed header.
    expect(await readMenu("header")).toEqual({ fold: true, unfold: true });
    await pick("header", "unfold");
    expect(store()).toMatchObject({ collapsedFavorites: false, collapsedRecent: false });
    expect(allRowFolds()).toEqual(ALL_EXPANDED);
    expect(await readMenu("header")).toEqual({ fold: true, unfold: false });
  });

  it("Show more's projects count as nothing while Show more is closed", async () => {
    await mount();
    await run(() => store().toggleShowAllProjects());
    expect(rowFolds("projects")).toEqual({});
    expect(await readMenu("projects")).toEqual({ fold: false, unfold: false });
    await expandOnly({ favorites: ["alpha"], recent: ["alpha", "beta"] });
    // Every row on screen is expanded: nothing for the header or the toggle to unfold.
    expect(await readMenu("header")).toEqual({ fold: true, unfold: false });
    await run(toggleFoldAllSidebarProjects);
    expect(allRowFolds()).toEqual({ ...ALL_FOLDED, favorites: {}, recent: {}, projects: {} });
    expect(await readMenu("header")).toEqual({ fold: false, unfold: true });
  });

  it("the header and the toggle ignore an empty section", async () => {
    // No favorite: Favorites renders nothing.
    await mount(FIXTURE.filter((entry) => entry.id !== "fav-a"));
    expect(byTestId(MENUS.favorites)).toBeNull();
    expect(rowFolds("favorites")).toEqual({});
    expect(await readMenu("header")).toEqual({ fold: true, unfold: true });
    await pick("header", "unfold");
    expect(allRowFolds()).toEqual({ ...ALL_EXPANDED, favorites: {} });
    expect(await readMenu("header")).toEqual({ fold: true, unfold: false });
    await run(toggleFoldAllSidebarProjects);
    expect(allRowFolds()).toEqual({ ...ALL_FOLDED, favorites: {}, recent: {} });
  });
});
