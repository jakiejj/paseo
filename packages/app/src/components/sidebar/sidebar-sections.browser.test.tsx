import React, { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { I18nextProvider } from "react-i18next";
import { SafeAreaProvider } from "react-native-safe-area-context";

// The sections are a Rust-build layout; the TypeScript build keeps plain project groups.
vi.mock("@/rust-host/adapter-build", () => ({ isRustDaemonAdapterBuild: true }));
vi.mock("expo-router", () => ({
  router: { dismissTo: vi.fn(), navigate: vi.fn(), push: vi.fn(), replace: vi.fn() },
  useLocalSearchParams: () => ({}),
  usePathname: () => "/",
}));

import { SidebarModelProvider, useSidebarModel } from "@/components/sidebar/sidebar-model";
import { SidebarWorkspaceList } from "@/components/sidebar-workspace-list";
import { ToastProvider } from "@/contexts/toast-context";
import { defaultHostAppearance } from "@/hosts/appearance";
import { i18n } from "@/i18n/i18next";
import { KeyboardActionDispatcherProvider } from "@/keyboard/keyboard-action-dispatcher-context";
import { getHostRuntimeStore } from "@/runtime/host-runtime";
import { useSessionStore, type WorkspaceDescriptor } from "@/stores/session-store";
import { useSidebarCollapsedSectionsStore } from "@/stores/sidebar-collapsed-sections-store";
import { useSidebarLocalActivityStore } from "@/stores/sidebar-local-activity-store";
import { useSidebarOrderStore } from "@/stores/sidebar-order-store";
import { seedRuntimeWorkspaces } from "@/test/seed-session";
import type { HostProfile } from "@/types/host-connection";

vi.stubGlobal("React", React);
vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);

const SERVER_ID = "sections-host";
const HOUR = 60 * 60 * 1000;
const NOW = Date.parse("2026-12-04T12:00:00.000Z");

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

const workspaces = new Map<string, WorkspaceDescriptor>();

function seed(next: WorkspaceDescriptor[]) {
  act(() => {
    for (const entry of next) workspaces.set(entry.id, entry);
    seedRuntimeWorkspaces(SERVER_ID, new Map(workspaces));
  });
}

/** A later host update to some workspaces. */
function update(next: WorkspaceDescriptor[]) {
  act(() => {
    // The directory owns rows it already has, so replace each one the way a delta does.
    const runtime = getHostRuntimeStore();
    for (const entry of next) {
      workspaces.set(entry.id, entry);
      runtime.removeWorkspaceSnapshot(SERVER_ID, entry.id);
    }
    runtime.acceptWorkspaceSnapshots(SERVER_ID, next);
  });
  // The sidebar coalesces store updates on a timer; the clock is fake here.
  act(() => vi.advanceTimersByTime(100));
}

function makeHost(): HostProfile {
  const at = "2026-12-01T00:00:00.000Z";
  return {
    serverId: SERVER_ID,
    label: "Sections host",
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

function ModelList() {
  const model = useSidebarModel();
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

/** Section markers and workspace rows, in document order. */
function layout(): string[] {
  const nodes = document.querySelectorAll<HTMLElement>(
    '[data-testid="sidebar-favorites-section"], [data-testid="sidebar-recent-section"], [data-testid="sidebar-projects-show-more"], [data-testid^="sidebar-project-row-"], [data-testid^="sidebar-workspace-row-"]',
  );
  return Array.from(nodes, (node) => {
    const id = node.dataset.testid ?? "";
    if (id.startsWith("sidebar-workspace-row-"))
      return id.slice(`sidebar-workspace-row-${SERVER_ID}:`.length);
    if (id.startsWith("sidebar-project-row-")) return "project";
    return id.replace("sidebar-", "");
  });
}

function click(testId: string) {
  const node = document.querySelector<HTMLElement>(`[data-testid="${testId}"]`);
  expect(node, testId).not.toBeNull();
  act(() => node!.click());
}

const SHOW_MORE = "projects-show-more";
// Rows above Recent's own rows once "touched" has been seeded: the favorite and the busy row.
const ABOVE = ["favorites-section", "starred", "recent-section", "busy"];

let root: Root | null = null;
let container: HTMLElement | null = null;

describe("sidebar sections", () => {
  beforeEach(() => {
    vi.useFakeTimers({ toFake: ["Date", "setTimeout", "clearTimeout"], now: NOW });
    workspaces.clear();
    act(() => {
      setHosts([makeHost()]);
      useSessionStore.getState().initializeSession(SERVER_ID, null as unknown as DaemonClient);
      useSessionStore.getState().setHasHydratedWorkspaces(SERVER_ID, true);
      useSidebarOrderStore.setState({ projectOrder: [] });
      useSidebarCollapsedSectionsStore.setState({ showAllProjects: false });
      useSidebarLocalActivityStore.setState({ activityAtByKey: {} });
    });
    seed([
      workspace("starred", "alpha", { favorite: true }),
      workspace("touched", "alpha", { statusEnteredAt: new Date(NOW - 2 * HOUR) }),
      workspace("busy", "beta", { status: "running", statusEnteredAt: new Date(NOW - 50 * HOUR) }),
      workspace("old-a", "alpha"),
      workspace("old-b", "beta"),
    ]);
    container = document.createElement("div");
    document.body.appendChild(container);
    const created = createRoot(container);
    root = created;
    act(() =>
      created.render(
        <QueryClientProvider client={new QueryClient()}>
          <I18nextProvider i18n={i18n}>
            <SafeAreaProvider>
              <KeyboardActionDispatcherProvider>
                <ToastProvider>
                  <SidebarModelProvider active>
                    <ModelList />
                  </SidebarModelProvider>
                </ToastProvider>
              </KeyboardActionDispatcherProvider>
            </SafeAreaProvider>
          </I18nextProvider>
        </QueryClientProvider>,
      ),
    );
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

  it("renders Favorites, then Recent, then the project groups behind Show more", () => {
    expect(layout()).toEqual([
      "favorites-section",
      "starred",
      "recent-section",
      "busy",
      "touched",
      "projects-show-more",
    ]);

    click("sidebar-projects-show-more");
    expect(layout()).toEqual([
      "favorites-section",
      "starred",
      "recent-section",
      "busy",
      "touched",
      "projects-show-more",
      "project",
      "old-a",
      "project",
      "old-b",
    ]);
  });

  it("moves a row up when it gets busy and back under Show more once the window passes", async () => {
    update([
      workspace("old-b", "beta", { status: "running", statusEnteredAt: new Date(NOW - 72 * HOUR) }),
    ]);
    await vi.waitFor(() => expect(layout()).toEqual([...ABOVE, "old-b", "touched", SHOW_MORE]));

    // Idle again: going idle stamps it, so it stays in Recent.
    update([workspace("old-b", "beta")]);
    await vi.waitFor(() => expect(layout()).toEqual([...ABOVE, "old-b", "touched", SHOW_MORE]));

    // 23 hours on, "touched" (2h old then) has aged out; "old-b", stamped just now, has not.
    act(() => vi.advanceTimersByTime(23 * HOUR));
    await vi.waitFor(() => expect(layout()).toEqual([...ABOVE, "old-b", SHOW_MORE]));

    act(() => vi.advanceTimersByTime(2 * HOUR));
    await vi.waitFor(() => expect(layout()).toEqual([...ABOVE, SHOW_MORE]));
  });

  it("moves a row to Favorites when starred and back by its activity when unstarred", async () => {
    update([workspace("old-a", "alpha", { favorite: true })]);
    await vi.waitFor(() =>
      expect(layout()).toEqual([
        "favorites-section",
        "old-a",
        "starred",
        "recent-section",
        "busy",
        "touched",
        SHOW_MORE,
      ]),
    );

    // Its last activity is days old, so it drops under Show more.
    update([workspace("old-a", "alpha")]);
    await vi.waitFor(() => expect(layout()).toEqual([...ABOVE, "touched", SHOW_MORE]));

    // Active just now, so it drops to Recent.
    update([
      workspace("starred", "alpha", { favorite: false, statusEnteredAt: new Date(Date.now()) }),
    ]);
    await vi.waitFor(() =>
      expect(layout()).toEqual(["recent-section", "busy", "starred", "touched", SHOW_MORE]),
    );
  });
});
