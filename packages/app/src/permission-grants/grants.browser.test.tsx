import React, { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { View } from "react-native";
import { ToastProvider } from "@/contexts/toast-context";
import { CoreRegistriesProvider } from "@/core-actions/testing";
import type { PermissionGrant } from "@/rust-host/client";
import { buildWorkspaceTabMenuEntries } from "@/screens/workspace/workspace-tab-menu";
import { MobileTabTrailingAccessory } from "@/screens/workspace/workspace-tab-trailing-accessory";
import { useSessionStore, type Agent, type DaemonServerInfo } from "@/stores/session-store";
import { useGrantPickerStore, useOpenGrantPicker } from "./hooks";
import { PermissionGrantPickerHost } from "./picker-sheet";
import { PermissionGrantsTrack } from "./track";

// App sources compile against the classic JSX runtime, which expects React on the global.
beforeEach(() => vi.stubGlobal("React", React));

const QA_DIR = (import.meta as { env?: Record<string, string | undefined> }).env
  ?.VITE_PERMISSION_GRANTS_QA_DIR;

/** Fails when `element` takes no space on the page, so a screenshot of it cannot be blank. */
function expectVisible(element: Element): void {
  const box = element.getBoundingClientRect();
  expect(box.width).toBeGreaterThan(0);
  expect(box.height).toBeGreaterThan(0);
}

async function capture(name: string): Promise<void> {
  if (!QA_DIR) return;
  await page.screenshot({ path: `${QA_DIR}/${name}.png` });
}

const HOST_A = "hst_a";
const HOST_B = "hst_b";
const HOST_OLD = "hst_old";

/** The grant calls of a Rust host client; grants live in memory. */
function fakeHostClient() {
  let grants: PermissionGrant[] = [];
  let next = 1;
  return {
    get grants() {
      return grants;
    },
    seed(list: PermissionGrant[]) {
      grants = list;
    },
    createPermissionGrant: vi.fn(async (agentId: string, targets: string[]) => {
      const grant = { id: `pgr_${next++}`, agent: `${HOST_A}/${agentId}`, targets, created_at: 1 };
      grants = [...grants, grant];
      return grant;
    }),
    listPermissionGrants: vi.fn(async (agentId: string) =>
      grants.filter((grant) => grant.agent === `${HOST_A}/${agentId}`),
    ),
    revokePermissionGrant: vi.fn(async (id: string) => {
      const gone = grants.find((grant) => grant.id === id);
      grants = grants.filter((grant) => grant.id !== id);
      return gone;
    }),
  };
}

const client = fakeHostClient();

// Hosts that serve grants answer from a fake host client; menus still gate on the session store.
vi.mock("./host-client", () => ({
  useGrantClient: (serverId: string) => (serverId === HOST_OLD ? null : client),
}));

vi.mock("@/hosts/display-name", () => ({
  useHostNames: () => (serverId: string) =>
    ({ [HOST_A]: "MacBook", [HOST_B]: "Build server", [HOST_OLD]: "Old host" })[serverId] ??
    serverId,
}));

const AT = new Date("2026-12-01T10:00:00.000Z");

function agent(serverId: string, id: string, title: string, minutesAgo: number): Agent {
  const activity = new Date(AT.getTime() - minutesAgo * 60_000);
  return {
    serverId,
    id,
    provider: "claude",
    status: "idle",
    turn: { phase: "idle", cancellationRequestId: null },
    createdAt: AT,
    updatedAt: activity,
    lastUserMessageAt: null,
    lastActivityAt: activity,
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
    lastError: null,
    title,
    cwd: "/work/app",
    workspaceId: "w1",
    model: null,
    requiresAttention: false,
    attentionReason: null,
    attentionTimestamp: null,
    archivedAt: null,
    parentAgentId: null,
    labels: {},
    projectPlacement: null,
  };
}

function seedHost(serverId: string, grants: boolean, agents: Agent[]): void {
  const store = useSessionStore.getState();
  store.initializeSession(serverId, null as unknown as DaemonClient);
  const info: DaemonServerInfo = {
    serverId,
    hostname: serverId,
    version: "0.0.0",
    features: (grants ? { permissionGrants: true } : {}) as DaemonServerInfo["features"],
  };
  store.updateSessionServerInfo(serverId, info);
  store.setAgents(serverId, new Map(agents.map((entry) => [entry.id, entry])));
}

function seed(): void {
  seedHost(HOST_A, true, [
    agent(HOST_A, "lead", "Lead the release", 1),
    agent(HOST_A, "tests", "Fix flaky tests", 3),
    agent(HOST_A, "docs", "Update the docs", 20),
  ]);
  seedHost(HOST_B, true, [agent(HOST_B, "ios", "Build the iOS app", 5)]);
  seedHost(HOST_OLD, false, [agent(HOST_OLD, "legacy", "On an old host", 2)]);
}

interface Mounted {
  root: Root;
  container: HTMLDivElement;
}

const mounted: Mounted[] = [];

function mount(node: ReactNode): HTMLDivElement {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  act(() =>
    root.render(
      <CoreRegistriesProvider>
        <QueryClientProvider client={queryClient}>
          <ToastProvider>{node}</ToastProvider>
        </QueryClientProvider>
      </CoreRegistriesProvider>,
    ),
  );
  mounted.push({ root, container });
  return container;
}

afterEach(() => {
  for (const entry of mounted.splice(0)) {
    act(() => entry.root.unmount());
    entry.container.remove();
  }
  for (const serverId of [HOST_A, HOST_B, HOST_OLD]) {
    useSessionStore.getState().clearSession(serverId);
  }
  act(() => useGrantPickerStore.getState().close());
  client.seed([]);
  vi.clearAllMocks();
});

function byTestId(testId: string): HTMLElement | null {
  return document.querySelector(`[data-testid="${testId}"]`);
}

async function waitFor<T>(read: () => T | null | undefined | false): Promise<T> {
  for (let i = 0; i < 100; i += 1) {
    const value = read();
    if (value) return value;
    await act(() => new Promise((resolve) => setTimeout(resolve, 20)));
  }
  throw new Error("timed out");
}

function click(element: Element): void {
  act(() => {
    (element as HTMLElement).click();
  });
}

const MENU_FRAME = { width: 360, alignItems: "flex-end" } as const;

/** The agent tab's menu, as the compact tab switcher renders it. */
function AgentTabMenu({ serverId }: { serverId: string }) {
  const onAnswerPermissions = useOpenGrantPicker(serverId);
  const noop = () => undefined;
  const entries = buildWorkspaceTabMenuEntries({
    surface: "mobile",
    tab: {
      key: "agent_lead",
      tabId: "agent_lead",
      kind: "agent",
      target: { kind: "agent", agentId: "lead" },
    },
    index: 0,
    tabCount: 1,
    menuTestIDBase: "tab-menu",
    onCopyResumeCommand: noop,
    onCopyAgentId: noop,
    onCopyTerminalId: noop,
    onReloadAgent: noop,
    onRenameTab: noop,
    onAnswerPermissions,
    onCloseTab: noop,
    onCloseTabsBefore: noop,
    onCloseTabsAfter: noop,
    onCloseOtherTabs: noop,
  });
  return (
    <View style={MENU_FRAME}>
      <MobileTabTrailingAccessory
        menuTestIDBase="tab-menu"
        presentationLabel="Lead the release"
        menuEntries={entries}
      />
    </View>
  );
}

describe("permission grants", () => {
  it("offers the menu item, picks agents across hosts and creates one grant", async () => {
    seed();
    mount(
      <>
        <AgentTabMenu serverId={HOST_A} />
        <PermissionGrantPickerHost />
      </>,
    );
    click(await waitFor(() => byTestId("tab-menu-trigger")));
    const item = await waitFor(() => byTestId("tab-menu-answer-permissions"));
    expect(item.textContent).toContain("Answer permissions for…");
    expectVisible(item);
    await capture("1-menu");
    click(item);

    await waitFor(() => byTestId("permission-grant-picker-submit"));
    // Hosts without grants are not offered; the agent is not offered to itself.
    await waitFor(() => byTestId(`permission-grant-candidate-${HOST_B}/ios`));
    expect(byTestId(`permission-grant-candidate-${HOST_OLD}/legacy`)).toBeNull();
    expect(byTestId(`permission-grant-candidate-${HOST_A}/lead`)).toBeNull();
    click(byTestId(`permission-grant-candidate-${HOST_A}/tests`)!);
    click(byTestId(`permission-grant-candidate-${HOST_B}/ios`)!);
    expectVisible(byTestId(`permission-grant-candidate-${HOST_B}/ios`)!);
    expectVisible(byTestId("permission-grant-picker-submit")!);
    await capture("2-picker");
    click(byTestId("permission-grant-picker-submit")!);

    await waitFor(() => client.createPermissionGrant.mock.calls.length > 0);
    expect(client.createPermissionGrant).toHaveBeenCalledWith("lead", [
      `${HOST_A}/tests`,
      `${HOST_B}/ios`,
    ]);
    await waitFor(() => useGrantPickerStore.getState().target === null);
  });

  it("leaves the menu item out when the host does not serve grants", async () => {
    seed();
    mount(<AgentTabMenu serverId={HOST_OLD} />);
    click(await waitFor(() => byTestId("tab-menu-trigger")));
    await waitFor(() => byTestId("tab-menu-rename"));
    expect(byTestId("tab-menu-answer-permissions")).toBeNull();
  });

  it("lists the agent's grants by title and revokes one", async () => {
    seed();
    client.seed([
      {
        id: "pgr_1",
        agent: `${HOST_A}/lead`,
        targets: [`${HOST_A}/tests`, `${HOST_B}/ios`],
        created_at: 1,
      },
    ]);
    mount(<PermissionGrantsTrack serverId={HOST_A} agentId="lead" />);
    const pill = await waitFor(() => byTestId("permission-grants"));
    expect(pill.textContent).toContain("Answers permissions for Fix flaky tests +1");
    click(pill);
    const row = await waitFor(() => byTestId("permission-grant-pgr_1"));
    expect(row.textContent).toBe("Fix flaky tests, Build the iOS app");
    expectVisible(row);
    expectVisible(byTestId("permission-grant-revoke-pgr_1")!);
    await capture("3-track");

    click(byTestId("permission-grant-revoke-pgr_1")!);
    await waitFor(() => client.revokePermissionGrant.mock.calls.length > 0);
    expect(client.revokePermissionGrant).toHaveBeenCalledWith("pgr_1");
    await waitFor(() => byTestId("permission-grants") === null);
  });
});
