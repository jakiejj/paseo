import React, { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { I18nextProvider } from "react-i18next";
import { SafeAreaProvider } from "react-native-safe-area-context";
import { router } from "expo-router";
import { PortalProvider } from "@gorhom/portal";

// The sections are a Rust-build layout; the TypeScript build keeps plain project groups.
vi.mock("@/rust-host/adapter-build", () => ({ isRustDaemonAdapterBuild: true }));
const activeRoute = vi.hoisted(() => ({ pathname: "/" }));
vi.mock("expo-router", () => ({
  router: { dismissTo: vi.fn(), navigate: vi.fn(), push: vi.fn(), replace: vi.fn() },
  useLocalSearchParams: () => ({}),
  usePathname: () => activeRoute.pathname,
}));

import { SidebarModelProvider, useSidebarListModel } from "@/components/sidebar/sidebar-model";
import { SidebarWorkspaceList } from "@/components/sidebar-workspace-list";
import { ToastProvider } from "@/contexts/toast-context";
import { FloatingPanelPortalHost } from "@/components/ui/floating-panel-portal";
import { defaultHostAppearance } from "@/hosts/appearance";
import { i18n } from "@/i18n/i18next";
import { CoreActionsProvider } from "@/core-actions";
import { getHostRuntimeStore } from "@/runtime/host-runtime";
import { useSessionStore, type Agent, type WorkspaceDescriptor } from "@/stores/session-store";
import { toggleFoldAllSidebarProjects } from "@/components/sidebar/sidebar-fold-all";
import { useSidebarCollapsedSectionsStore } from "@/stores/sidebar-collapsed-sections-store";
import { useSidebarLocalActivityStore } from "@/stores/sidebar-local-activity-store";
import { useSidebarCollapsedSectionsStore as useCollapsedStore } from "@/stores/sidebar-collapsed-sections-store";
import { useSidebarOrderStore } from "@/stores/sidebar-order-store";
import { useSidebarViewStore } from "@/stores/sidebar-view-store";
import { createProjectViewKey } from "@/projects/workspace-structure";
import { seedRuntimeWorkspaces } from "@/test/seed-session";
import type { HostProfile } from "@/types/host-connection";

// The star writes workspace.update to a Rust host, which these tests do not run; record the toggles.
const starToggles = vi.hoisted(() => ({ workspaceIds: [] as string[] }));
vi.mock("@/rust-v2/favorite", () => ({
  useWorkspaceFavoriteAction: (_serverId: string | undefined, workspaceId: string | undefined) =>
    workspaceId
      ? {
          isFavorite: workspaceId === "starred",
          toggle: () => {
            starToggles.workspaceIds.push(workspaceId);
          },
        }
      : null,
}));

vi.stubGlobal("React", React);
vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);

const SERVER_ID = "sections-host";
const viewKeyOf = (projectId: string) =>
  createProjectViewKey({ kind: "placement", serverId: SERVER_ID, projectId });
function byTestId(id: string): HTMLElement | null {
  return (
    Array.from(document.querySelectorAll<HTMLElement>("[data-testid]")).find(
      (el) => el.dataset.testid === id,
    ) ?? null
  );
}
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
  const model = useSidebarListModel();
  return (
    <SidebarWorkspaceList
      workspaceGroups={model.workspaceGroups}
      projectIconTargets={model.projectIconTargets}
      pinnedGroups={model.pinnedGroups}
      sections={model.sections}
      projects={model.projects}
      unownedWorkspaces={model.unownedWorkspaces}
      hasProjectsBeforeFilter={model.hasProjectsBeforeFilter}
      hasActiveProjectFilter={false}
      entriesStore={model.entriesStore}
      collapsedProjectKeys={model.collapsedProjectKeys}
      onToggleProjectCollapsed={model.toggleProjectCollapsed}
      shortcutIndexByWorkspaceKey={model.shortcutModel.shortcutIndexByWorkspaceKey}
      groupMode={model.groupMode}
    />
  );
}

/**
 * Section markers, project groups and workspace rows, in document order. A project group inside
 * a section reads as "group", so the tests say where a row sits without its project name.
 */
function layout(): string[] {
  const nodes = document.querySelectorAll<HTMLElement>(
    '[data-testid="sidebar-favorites-section"], [data-testid="sidebar-recent-section"], [data-testid="sidebar-from-agents-section"], [data-testid="sidebar-projects-show-more"], [data-testid^="sidebar-favorites-section-project-"], [data-testid^="sidebar-recent-section-project-"], [data-testid^="sidebar-from-agents-section-project-"], [data-testid^="sidebar-project-row-"], [data-testid^="sidebar-workspace-row-"]',
  );
  // A project header inside a section is that section's, not the Show more project list's.
  const inSection = (node: HTMLElement) =>
    node.closest(
      '[data-testid^="sidebar-favorites-section"], [data-testid^="sidebar-recent-section"], [data-testid^="sidebar-from-agents-section"]',
    ) !== null;
  return Array.from(nodes)
    .filter((node) => !(node.dataset.testid?.startsWith("sidebar-project-row-") && inSection(node)))
    .map((node) => {
      const id = node.dataset.testid ?? "";
      if (id.startsWith("sidebar-workspace-row-"))
        return id.slice(`sidebar-workspace-row-${SERVER_ID}:`.length);
      if (id.startsWith("sidebar-project-row-")) return "project";
      if (id.includes("-project-")) return "group";
      return id.replace("sidebar-", "");
    });
}

function click(testId: string) {
  const node = document.querySelector<HTMLElement>(`[data-testid="${testId}"]`);
  expect(node, testId).not.toBeNull();
  act(() => node!.click());
}

const SHOW_MORE = "projects-show-more";

/** A hovered row opens its hover card through a portal, so the sidebar needs the portal host. */
function SidebarUnderTest() {
  return (
    <PortalProvider>
      <SidebarModelProvider active>
        <ModelList />
      </SidebarModelProvider>
      <FloatingPanelPortalHost />
    </PortalProvider>
  );
}

let root: Root | null = null;
let container: HTMLElement | null = null;

describe("sidebar sections", () => {
  beforeEach(() => {
    activeRoute.pathname = "/";
    vi.useFakeTimers({ toFake: ["Date", "setTimeout", "clearTimeout"], now: NOW });
    workspaces.clear();
    // Projects default to folded: expand them so the layout under test is the one the fixture describes.
    useCollapsedStore.setState({
      expandedProjectKeys: new Set([viewKeyOf("alpha"), viewKeyOf("beta")]),
      expandedFavoriteProjectKeys: new Set([viewKeyOf("alpha")]),
      expandedRecentProjectKeys: new Set([viewKeyOf("alpha"), viewKeyOf("beta")]),
    });
    act(() => {
      setHosts([makeHost()]);
      useSessionStore.getState().initializeSession(SERVER_ID, null as unknown as DaemonClient);
      useSessionStore.getState().setHasHydratedWorkspaces(SERVER_ID, true);
      useSidebarOrderStore.setState({ projectOrder: [] });
      useSidebarViewStore.setState({ workspaceSort: "created", recentWindow: "24h" });
      useSidebarCollapsedSectionsStore.setState({ showAllProjects: false });
      useSidebarLocalActivityStore.setState({ activityAtByKey: {} });
    });
    seed([
      workspace("starred", "alpha", { favorite: true, statusEnteredAt: new Date(NOW - 3 * HOUR) }),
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
              <CoreActionsProvider>
                <ToastProvider>
                  <SidebarUnderTest />
                </ToastProvider>
              </CoreActionsProvider>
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
      "group",
      "starred",
      "recent-section",
      "group",
      "busy",
      "group",
      "touched",
      SHOW_MORE,
    ]);

    click("sidebar-projects-show-more");
    expect(layout().slice(9)).toEqual(["project", "old-a", "project", "old-b"]);
  });

  it("moves a row up when it gets busy and back under Show more once the window passes", async () => {
    click("sidebar-projects-show-more");
    update([
      workspace("old-b", "beta", { status: "running", statusEnteredAt: new Date(NOW - 72 * HOUR) }),
    ]);
    await vi.waitFor(() =>
      expect(layout().indexOf("old-b")).toBeLessThan(layout().indexOf(SHOW_MORE)),
    );

    // Idle again: going idle stamps it, so it stays in Recent.
    update([workspace("old-b", "beta")]);
    await vi.waitFor(() =>
      expect(layout().indexOf("old-b")).toBeLessThan(layout().indexOf(SHOW_MORE)),
    );

    // 23 hours on, "touched" (2h old then) has aged out; "old-b", stamped just now, has not.
    act(() => vi.advanceTimersByTime(23 * HOUR));
    await vi.waitFor(() =>
      expect(layout().slice(0, 8)).toEqual([
        "favorites-section",
        "group",
        "starred",
        "recent-section",
        "group",
        "busy",
        "old-b",
        SHOW_MORE,
      ]),
    );
    // "touched" aged out back into its project; the order inside that project is not the point.
    expect(
      layout()
        .slice(8)
        .filter((item) => item !== "project")
        .sort(),
    ).toEqual(["old-a", "touched"]);

    act(() => vi.advanceTimersByTime(2 * HOUR));
    // Aged out: "old-b" is back in its project, below Show more.
    await vi.waitFor(() =>
      expect(layout().indexOf("old-b")).toBeGreaterThan(layout().indexOf(SHOW_MORE)),
    );
  });

  it("keeps a selected row in Recent after its cutoff until another workspace is selected", async () => {
    click("sidebar-projects-show-more");
    activeRoute.pathname = `/h/${SERVER_ID}/workspace/touched`;
    update([
      workspace("touched", "alpha", {
        title: "Selected workspace",
        statusEnteredAt: new Date(NOW - 2 * HOUR),
      }),
    ]);
    await vi.waitFor(() =>
      expect(layout().indexOf("touched")).toBeLessThan(layout().indexOf(SHOW_MORE)),
    );

    act(() => vi.advanceTimersByTime(23 * HOUR));
    expect(layout().indexOf("touched")).toBeLessThan(layout().indexOf(SHOW_MORE));

    activeRoute.pathname = `/h/${SERVER_ID}/workspace/old-a`;
    update([workspace("old-a", "alpha", { title: "Another workspace" })]);
    await vi.waitFor(() =>
      expect(layout().indexOf("touched")).toBeGreaterThan(layout().indexOf(SHOW_MORE)),
    );
    expect(layout().indexOf("old-a")).toBeGreaterThan(layout().indexOf(SHOW_MORE));
  });

  it("orders project rows by the timestamp shown for Last prompt and Last turn", async () => {
    click("sidebar-projects-show-more");
    // A block body: a persisted store's setState returns its write, and act would await it.
    act(() => {
      useSidebarViewStore.setState({ workspaceSort: "lastPrompt", recentWindow: "off" });
    });
    update([
      workspace("touched", "alpha", {
        lastUserMessageAt: new Date(NOW - 7 * HOUR),
        statusEnteredAt: new Date(NOW - 2 * HOUR),
      }),
      workspace("old-a", "alpha", {
        lastUserMessageAt: new Date(NOW - 5 * HOUR),
        statusEnteredAt: new Date(NOW - 4 * HOUR),
      }),
    ]);
    const time = (id: string) =>
      byTestId(`sidebar-workspace-row-${SERVER_ID}:${id}`)?.querySelector(
        '[data-testid="sidebar-workspace-timestamp"]',
      )?.textContent;
    await vi.waitFor(() => {
      expect(layout().indexOf("old-a")).toBeLessThan(layout().indexOf("touched"));
      expect(time("old-a")).toBe("5h");
      expect(time("touched")).toBe("7h");
    });
    act(() => {
      useSidebarViewStore.getState().setWorkspaceSort("lastTurn");
    });
    await vi.waitFor(() => {
      expect(layout().indexOf("touched")).toBeLessThan(layout().indexOf("old-a"));
      expect(time("touched")).toBe("2h");
      expect(time("old-a")).toBe("4h");
    });
  });

  it("moves a row to Favorites when starred and back by its activity when unstarred", async () => {
    update([workspace("old-a", "alpha", { favorite: true })]);
    await vi.waitFor(() =>
      expect(layout().slice(0, 4)).toEqual(["favorites-section", "group", "starred", "old-a"]),
    );

    // Its last activity is days old, so unstarring drops it under Show more.
    update([workspace("old-a", "alpha")]);
    await vi.waitFor(() => expect(layout()).not.toContain("old-a"));

    // Active just now, so unstarring drops "starred" to Recent, into its project's group.
    update([
      workspace("starred", "alpha", { favorite: false, statusEnteredAt: new Date(Date.now()) }),
    ]);
    await vi.waitFor(() =>
      expect(layout()).toEqual([
        "recent-section",
        "group",
        "busy",
        "group",
        "starred",
        "touched",
        SHOW_MORE,
      ]),
    );
  });

  it("lists agent-made workspaces in From agents, after Recent, naming the agent that made them", async () => {
    const maker: Agent = {
      serverId: SERVER_ID,
      id: "agt_maker",
      workspaceId: "touched",
      provider: "claude",
      status: "running",
      createdAt: new Date(NOW - 5 * HOUR),
      updatedAt: new Date(NOW - HOUR),
      lastUserMessageAt: null,
      lastActivityAt: new Date(NOW - HOUR),
      capabilities: {
        supportsStreaming: true,
        supportsSessionPersistence: true,
        supportsDynamicModes: true,
        supportsMcpServers: true,
        supportsReasoningStream: true,
        supportsToolInvocations: true,
      },
      currentModeId: null,
      availableModes: [],
      pendingPermissions: [],
      persistence: null,
      title: "Plan the release",
      cwd: "/repo/alpha",
      model: null,
      parentAgentId: null,
      labels: {},
      archivedAt: null,
      turn: { phase: "idle", cancellationRequestId: null },
    };
    act(() => {
      useSessionStore.getState().setAgents(SERVER_ID, new Map([[maker.id, maker]]));
    });
    await act(async () => {
      useCollapsedStore.getState().setSectionProjectExpanded("fromAgents", [viewKeyOf("beta")]);
    });
    update([
      // Busy, so it would be in Recent if no agent had made it.
      workspace("made", "beta", {
        status: "running",
        statusEnteredAt: new Date(NOW - HOUR),
        origin: { kind: "agent", sourceId: `${SERVER_ID}/agt_maker` },
      }),
      // Made by an agent this client does not know: listed, with no agent line.
      workspace("orphan", "beta", { origin: { kind: "agent", sourceId: `${SERVER_ID}/agt_gone` } }),
    ]);
    await vi.waitFor(() =>
      expect(layout()).toEqual([
        "favorites-section",
        "group",
        "starred",
        "recent-section",
        "group",
        "busy",
        "group",
        "touched",
        "from-agents-section",
        "group",
        "made",
        "orphan",
        SHOW_MORE,
      ]),
    );
    const originLine = (id: string) =>
      byTestId(`sidebar-workspace-row-${SERVER_ID}:${id}`)?.querySelector(
        '[data-testid="sidebar-workspace-origin-agent"]',
      ) ?? null;
    expect(originLine("made")?.textContent).toBe("Plan the release");
    expect(originLine("orphan")).toBeNull();
    expect(originLine("busy")).toBeNull();

    // Starring moves it to Favorites.
    await act(async () => {
      useCollapsedStore
        .getState()
        .setSectionProjectExpanded("favorites", [viewKeyOf("alpha"), viewKeyOf("beta")]);
    });
    update([
      workspace("made", "beta", {
        favorite: true,
        status: "running",
        statusEnteredAt: new Date(NOW - HOUR),
        origin: { kind: "agent", sourceId: `${SERVER_ID}/agt_maker` },
      }),
    ]);
    await vi.waitFor(() =>
      expect(layout()).toEqual([
        "favorites-section",
        "group",
        "starred",
        "group",
        "made",
        "recent-section",
        "group",
        "busy",
        "group",
        "touched",
        "from-agents-section",
        "group",
        "orphan",
        SHOW_MORE,
      ]),
    );
  });

  it("gives every row a star that reports its state and toggles that workspace", () => {
    const starOf = (id: string) =>
      document.querySelector<HTMLElement>(
        `[data-testid="sidebar-workspace-favorite-button-${SERVER_ID}:${id}"]`,
      );
    expect(starOf("busy")).not.toBeNull();
    expect(starOf("starred")?.getAttribute("aria-label")).toBe("Remove from favorites");
    expect(starOf("busy")?.getAttribute("aria-label")).toBe("Add to favorites");

    act(() => starOf("busy")!.click());
    expect(starToggles.workspaceIds).toEqual(["busy"]);
  });

  it("shows a hovered row's star beside its archive button, neither covering the other", () => {
    const key = `${SERVER_ID}:touched`;
    const row = byTestId(`sidebar-workspace-row-${key}`);
    act(() => {
      row!.dispatchEvent(new PointerEvent("pointerover", { bubbles: true, pointerType: "mouse" }));
    });
    const star = byTestId(`sidebar-workspace-favorite-button-${key}`);
    const archive = byTestId(`sidebar-workspace-archive-button-${key}`);
    const scrim = row!.querySelector<HTMLElement>(
      '[data-testid="sidebar-workspace-trailing-scrim"]',
    );
    expect(star).not.toBeNull();
    expect(archive).not.toBeNull();
    expect(scrim, "hovering shows the scrim").toBeTruthy();
    // The scrim ignores the pointer, so hit testing skips it; let it take hits to see what paints on top.
    for (const node of [scrim!, ...scrim!.querySelectorAll<HTMLElement>("*")]) {
      node.style.pointerEvents = "auto";
    }
    // The row's own topmost layer at a control's centre; the hover card, a portal, may cover the row.
    const topmostInRow = (control: HTMLElement) => {
      const box = control.getBoundingClientRect();
      return document
        .elementsFromPoint(box.left + box.width / 2, box.top + box.height / 2)
        .find((node) => row!.contains(node));
    };
    for (const control of [star!, archive!]) {
      const hit = topmostInRow(control);
      expect(
        control.contains(hit ?? null),
        `${control.dataset.testid}: ${hit?.outerHTML.slice(0, 80)}`,
      ).toBe(true);
    }
    act(() => {
      row!.dispatchEvent(new PointerEvent("pointerout", { bubbles: true, pointerType: "mouse" }));
    });
  });

  it("a folded project header shows its host's status while the host is not online", async () => {
    const groups = document.querySelectorAll<HTMLElement>(
      '[data-testid^="sidebar-favorites-section-project-"]',
    );
    expect(groups.length).toBeGreaterThan(0);
    const viewKey = groups[0]!.dataset.testid!.slice("sidebar-favorites-section-project-".length);
    const hostId = `sidebar-project-host-${viewKey}`;
    // The fixture hosts are not connected, so their workspaces show the host's dot, not the
    // workspace's own idle dot.
    await act(async () => {
      useCollapsedStore.getState().setSectionProjectExpanded("favorites", []);
    });
    await vi.waitFor(() => expect(byTestId(hostId)).not.toBeNull());
    expect(byTestId(hostId)?.getAttribute("aria-label")).toBe("Offline");
    expect(byTestId(`sidebar-project-idle-${viewKey}`)).toBeNull();
    // Expanded rows show the offline status, so the header clears its dot.
    await act(async () => {
      useCollapsedStore.getState().setSectionProjectExpanded("favorites", [viewKey]);
    });
    await vi.waitFor(() => expect(byTestId(hostId)).toBeNull());
  });

  it("enables Fold all and Unfold all once the menu opens over listed projects", async () => {
    const menu = "sidebar-favorites-section-fold-menu";
    await act(async () => {
      useCollapsedStore.getState().setSectionProjectExpanded("favorites", []);
    });
    await act(async () => {
      byTestId(menu)!.click();
    });
    await vi.waitFor(() => expect(byTestId(`${menu}-unfold`)).not.toBeNull());
    expect(byTestId(`${menu}-unfold`)?.getAttribute("aria-disabled")).not.toBe("true");
    expect(byTestId(`${menu}-fold`)?.getAttribute("aria-disabled")).toBe("true");
  });

  // Opens a section's fold menu and picks one of its items; the items carry the menu's testID as a prefix.
  async function pickFoldItem(menu: string, item: "fold" | "unfold") {
    await act(async () => {
      click(menu);
    });
    await vi.waitFor(() => expect(byTestId(`${menu}-${item}`)).not.toBeNull());
    await act(async () => {
      click(`${menu}-${item}`);
    });
  }

  it("Favorites' fold menu folds every favorites row and unfolds them all", async () => {
    const menu = "sidebar-favorites-section-fold-menu";
    expect(layout()).toContain("starred");
    await pickFoldItem(menu, "fold");
    await vi.waitFor(() => expect(layout()).not.toContain("starred"));
    expect(layout()).toContain("busy");
    await pickFoldItem(menu, "unfold");
    await vi.waitFor(() => expect(layout()).toContain("starred"));
  });

  it("Recent's fold menu folds every recent row and unfolds them all", async () => {
    const menu = "sidebar-recent-section-fold-menu";
    expect(layout()).toContain("busy");
    await pickFoldItem(menu, "fold");
    await vi.waitFor(() => expect(layout()).not.toContain("busy"));
    expect(layout()).not.toContain("touched");
    expect(layout()).toContain("starred");
    await pickFoldItem(menu, "unfold");
    await vi.waitFor(() => expect(layout()).toContain("touched"));
  });

  it("Show more's fold menu folds and unfolds the projects behind it", async () => {
    const menu = "sidebar-projects-show-more-fold-menu";
    click("sidebar-projects-show-more");
    await vi.waitFor(() => expect(layout().slice(9)).toContain("old-a"));
    await pickFoldItem(menu, "fold");
    await vi.waitFor(() => expect(layout().slice(9)).not.toContain("old-a"));
    expect(layout().slice(9)).toEqual(["project", "project"]);
    await pickFoldItem(menu, "unfold");
    await vi.waitFor(() => expect(layout().slice(9)).toContain("old-b"));
  });

  it("the global fold toggle (Command Center and keyboard) folds every section, then unfolds it", async () => {
    act(() => toggleFoldAllSidebarProjects());
    await vi.waitFor(() => expect(layout()).not.toContain("starred"));
    for (const row of ["busy", "touched", "old-a", "old-b"]) expect(layout()).not.toContain(row);
    act(() => toggleFoldAllSidebarProjects());
    await vi.waitFor(() => expect(layout()).toContain("starred"));
    for (const row of ["busy", "touched"]) expect(layout()).toContain(row);
  });

  it("a project's header shows each section's own status: running in Recent, idle in Show more", async () => {
    // The fixture host has no connection snapshot; mark it online so the header shows the sections'
    // statuses rather than the host's own dot.
    const runtime = getHostRuntimeStore();
    const realSnapshot = runtime.getSnapshot.bind(runtime);
    const online = vi
      .spyOn(runtime, "getSnapshot")
      .mockImplementation(
        (serverId: string) => ({ ...realSnapshot(serverId), connectionStatus: "online" }) as never,
      );
    // alpha's touched workspace is running and in Recent; its old-a workspace is idle and in Show more.
    update([
      workspace("starred", "alpha", { favorite: true, statusEnteredAt: new Date(NOW - 3 * HOUR) }),
      workspace("touched", "alpha", {
        status: "running",
        statusEnteredAt: new Date(NOW - 2 * HOUR),
      }),
      workspace("busy", "beta", { status: "running", statusEnteredAt: new Date(NOW - 50 * HOUR) }),
      workspace("old-a", "alpha", { statusEnteredAt: null }),
      workspace("old-b", "beta"),
    ]);
    // Headers show their status only while folded; fold Recent and Show more to read them.
    await act(async () => {
      useCollapsedStore.getState().setSectionProjectExpanded("recent", []);
      useCollapsedStore.getState().setSectionProjectExpanded("projects", []);
    });
    click("sidebar-projects-show-more");
    // This fixture's view keys are the plain project ids, as the rendered test ids show.
    const alpha = "alpha";
    const idleIn = (scope: Element | null) =>
      Array.from(
        scope?.querySelectorAll<HTMLElement>('[data-testid^="sidebar-project-idle-"]') ?? [],
      ).filter((el) => el.dataset.testid === `sidebar-project-idle-${alpha}`);
    await vi.waitFor(() =>
      expect(byTestId(`sidebar-recent-section-project-${alpha}`)).not.toBeNull(),
    );
    const recentHeader = byTestId(`sidebar-recent-section-project-${alpha}`);
    // The badge sits in the header's right-hand slot, after the title.
    const badge = recentHeader?.querySelector<HTMLElement>(
      `[data-testid="sidebar-project-badge-${alpha}"]`,
    );
    expect(badge).not.toBeNull();
    const headerBox = recentHeader!.getBoundingClientRect();
    expect(badge!.getBoundingClientRect().left).toBeGreaterThan(
      headerBox.left + headerBox.width / 2,
    );
    expect(idleIn(recentHeader)).toHaveLength(0);
    // old-a has no activity yet: Show more's header has no status, so no dot of any kind.
    const outsideSections = (el: HTMLElement) =>
      !el.closest('[data-testid^="sidebar-recent-section-"]') &&
      !el.closest('[data-testid^="sidebar-favorites-section-"]');
    const showMoreDots = Array.from(
      document.querySelectorAll<HTMLElement>(
        `[data-testid^="sidebar-project-idle-"], [data-testid^="sidebar-project-badge-"], [data-testid^="sidebar-project-host-"]`,
      ),
    ).filter((el) => outsideSections(el) && el.dataset.testid?.endsWith(alpha));
    expect(showMoreDots).toHaveLength(0);
    online.mockRestore();
  });

  it("a project header shows its status dot only while folded, in every section", async () => {
    // Every section lists alpha with activity: starred (Favorites), touched (Recent), old-a (Show more).
    update([
      workspace("starred", "alpha", { favorite: true, statusEnteredAt: new Date(NOW - 3 * HOUR) }),
      workspace("touched", "alpha", { statusEnteredAt: new Date(NOW - 2 * HOUR) }),
      workspace("busy", "beta", { status: "running", statusEnteredAt: new Date(NOW - 50 * HOUR) }),
      workspace("old-a", "alpha"),
      workspace("old-b", "beta"),
    ]);
    click("sidebar-projects-show-more");
    const alpha = "alpha";
    // Each section's header for alpha, scoped by its own container.
    const containers = {
      favorites: `sidebar-favorites-section-project-${alpha}`,
      recent: `sidebar-recent-section-project-${alpha}`,
    };
    const dotsIn = (scope: HTMLElement) =>
      Array.from(scope.querySelectorAll<HTMLElement>('[data-testid^="sidebar-project-"]')).filter(
        (el) => /sidebar-project-(idle|badge|host)-/.test(el.dataset.testid ?? ""),
      );
    const setFolded = async (section: "favorites" | "recent" | "projects", folded: boolean) => {
      await act(async () => {
        useCollapsedStore.getState().setSectionProjectExpanded(section, folded ? [] : [alpha]);
      });
    };
    for (const [section, sectionContainer] of [
      ["favorites", containers.favorites],
      ["recent", containers.recent],
    ] as const) {
      await setFolded(section, true);
      await vi.waitFor(() => expect(byTestId(sectionContainer)).not.toBeNull());
      await vi.waitFor(() => expect(dotsIn(byTestId(sectionContainer)!).length).toBeGreaterThan(0));
      await setFolded(section, false);
      await vi.waitFor(() => expect(dotsIn(byTestId(sectionContainer)!)).toHaveLength(0));
      await setFolded(section, true);
      await vi.waitFor(() => expect(dotsIn(byTestId(sectionContainer)!).length).toBeGreaterThan(0));
    }
    // Show more: alpha's block in the list behind the toggle, scoped by its list entry.
    const showMore = () =>
      Array.from(document.querySelectorAll<HTMLElement>('[data-testid^="sidebar-project-"]'))
        .filter(
          (el) =>
            !el.closest('[data-testid^="sidebar-recent-section-"]') &&
            !el.closest('[data-testid^="sidebar-favorites-section-"]'),
        )
        .filter((el) => /sidebar-project-(idle|badge|host)-alpha$/.test(el.dataset.testid ?? ""));
    await setFolded("projects", true);
    await vi.waitFor(() => expect(showMore().length).toBeGreaterThan(0));
    await setFolded("projects", false);
    await vi.waitFor(() => expect(showMore()).toHaveLength(0));
  });

  it("a host that goes offline turns its rows and its folded headers offline, in every section", async () => {
    const runtime = getHostRuntimeStore();
    const realSnapshot = runtime.getSnapshot.bind(runtime);
    let status = "online";
    const spy = vi
      .spyOn(runtime, "getSnapshot")
      .mockImplementation(
        (serverId: string) => ({ ...realSnapshot(serverId), connectionStatus: status }) as never,
      );
    const current = (): WorkspaceDescriptor[] => [
      workspace("starred", "alpha", { favorite: true, statusEnteredAt: new Date(NOW - 3 * HOUR) }),
      workspace("touched", "alpha", {
        status: "running",
        statusEnteredAt: new Date(NOW - 2 * HOUR),
      }),
      workspace("busy", "beta", { status: "running", statusEnteredAt: new Date(NOW - 4 * HOUR) }),
      workspace("old-a", "alpha"),
      workspace("old-b", "beta"),
    ];
    update(current());
    click("sidebar-projects-show-more");
    await act(async () => {
      useCollapsedStore.getState().setSectionProjectExpanded("favorites", []);
      useCollapsedStore.getState().setSectionProjectExpanded("recent", [viewKeyOf("beta")]);
      useCollapsedStore.getState().setSectionProjectExpanded("projects", [viewKeyOf("beta")]);
    });
    // Online: running workspaces show their own status, not the host's offline dot.
    await vi.waitFor(() =>
      expect(
        document.querySelector('[data-testid="workspace-status-indicator-running"]'),
      ).not.toBeNull(),
    );
    expect(document.querySelector('[data-testid^="workspace-status-indicator-host-"]')).toBeNull();

    status = "offline";
    update(current());
    await vi.waitFor(() =>
      expect(
        document.querySelector('[data-testid="workspace-status-indicator-host-offline"]'),
      ).not.toBeNull(),
    );
    // The visible beta rows show the offline state in both sections.
    expect(document.querySelector('[data-testid="workspace-status-indicator-running"]')).toBeNull();
    expect(
      document.querySelectorAll('[data-testid="workspace-status-indicator-host-offline"]').length,
    ).toBeGreaterThan(1);
    // Each folded section header for alpha shows the host's offline dot, not its workspace status.
    for (const sectionContainer of [
      `sidebar-favorites-section-project-alpha`,
      `sidebar-recent-section-project-alpha`,
    ]) {
      const scope = byTestId(sectionContainer);
      expect(scope?.querySelector('[data-testid^="sidebar-project-host-"]')).not.toBeNull();
    }
    spy.mockRestore();
  });

  // A pointer reaches the project menu by right-click; the kebab is for touch screens only.
  it("every section header opens the project menu, as Show more's headers do", () => {
    const groups = document.querySelectorAll<HTMLElement>(
      '[data-testid^="sidebar-favorites-section-header-project-"]',
    );
    expect(groups.length).toBeGreaterThan(0);
    for (const header of Array.from(groups)) {
      const viewKey = header.dataset.testid!.slice(
        "sidebar-favorites-section-header-project-".length,
      );
      const row = header.querySelector<HTMLElement>(
        `[data-testid="sidebar-project-row-${viewKey}"]`,
      );
      expect(row).not.toBeNull();
      act(() => {
        row!.dispatchEvent(
          new MouseEvent("contextmenu", { bubbles: true, cancelable: true, button: 2 }),
        );
      });
      expect(byTestId(`sidebar-project-context-menu-${viewKey}`)).not.toBeNull();
    }
  });
});

describe("sidebar project group across placements", () => {
  const LOCAL_ID = "sections-host";
  const REMOTE_ID = "sections-remote";

  function hostFor(serverId: string, label: string): HostProfile {
    return { ...makeHost(), serverId, label };
  }

  function titleOf(serverId: string, workspaceId: string): string | null {
    return byTestId(`sidebar-workspace-title-${serverId}:${workspaceId}`)?.textContent ?? null;
  }

  let placementRoot: Root | null = null;
  let placementContainer: HTMLElement | null = null;

  beforeEach(() => {
    vi.useFakeTimers({ toFake: ["Date", "setTimeout", "clearTimeout"], now: NOW });
    useCollapsedStore.setState({ showAllProjects: true, expandedProjectKeys: new Set(["shared"]) });
    act(() => {
      setHosts([hostFor(LOCAL_ID, "Sections host"), hostFor(REMOTE_ID, "Remote host")]);
      for (const serverId of [LOCAL_ID, REMOTE_ID]) {
        useSessionStore.getState().initializeSession(serverId, null as unknown as DaemonClient);
        useSessionStore.getState().setHasHydratedWorkspaces(serverId, true);
      }
      useSidebarOrderStore.setState({ projectOrder: [] });
      useSidebarLocalActivityStore.setState({ activityAtByKey: {} });
    });
    act(() => {
      seedRuntimeWorkspaces(
        LOCAL_ID,
        new Map([
          ["ws-a", workspace("ws-a", "shared", { statusEnteredAt: new Date(NOW - 80 * HOUR) })],
        ]),
      );
      seedRuntimeWorkspaces(
        REMOTE_ID,
        new Map([
          ["ws-b", workspace("ws-b", "shared", { statusEnteredAt: new Date(NOW - 80 * HOUR) })],
        ]),
      );
    });
    placementContainer = document.createElement("div");
    document.body.appendChild(placementContainer);
    const created = createRoot(placementContainer);
    placementRoot = created;
    act(() =>
      created.render(
        <QueryClientProvider client={new QueryClient()}>
          <I18nextProvider i18n={i18n}>
            <SafeAreaProvider>
              <CoreActionsProvider>
                <ToastProvider>
                  <SidebarModelProvider active>
                    <ModelList />
                  </SidebarModelProvider>
                </ToastProvider>
              </CoreActionsProvider>
            </SafeAreaProvider>
          </I18nextProvider>
        </QueryClientProvider>,
      ),
    );
  });

  afterEach(() => {
    act(() => {
      placementRoot?.unmount();
      useSessionStore.getState().clearSession(LOCAL_ID);
      useSessionStore.getState().clearSession(REMOTE_ID);
      setHosts([]);
    });
    placementContainer?.remove();
    placementRoot = null;
    placementContainer = null;
    vi.useRealTimers();
  });

  it("titles each row by its workspace when one project spans two hosts; the host is the tag", () => {
    expect(titleOf(LOCAL_ID, "ws-a")).toBe("ws-a");
    expect(titleOf(REMOTE_ID, "ws-b")).toBe("ws-b");
  });

  it("offers a host and folder target per placement from the + of a spanning group", () => {
    click("sidebar-project-new-worktree-shared");
    expect(byTestId(`sidebar-project-new-workspace-target-${LOCAL_ID}`)?.textContent).toBe(
      "Sections host · shared",
    );
    act(() => byTestId(`sidebar-project-new-workspace-target-${REMOTE_ID}`)!.click());
    expect(String(vi.mocked(router.navigate).mock.lastCall?.[0])).toContain(REMOTE_ID);
  });
});
