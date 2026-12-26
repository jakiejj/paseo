/**
 * @vitest-environment jsdom
 */
import React, { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useSessionStore } from "@/stores/session-store";
import { toDaemonServerInfo } from "@/stores/session-store";
import { parseServerInfoStatusPayload } from "@getpaseo/protocol/messages";
import { defaultHostAppearance } from "@/hosts/appearance";
import type { HostProfile } from "@/types/host-connection";
import { ClientHostDetailPage, ClientHostsSection } from "./client-hosts-page";
import { QueryClient, QueryClientProvider, QueryObserver } from "@tanstack/react-query";
import { rustDaemonStatusQueryKey } from "@/rust-host/client";
import { HostUpdateNotices } from "@/runtime/host-update-notices";
import { ToastApiProvider } from "@/contexts/toast-context";
import { APP_SETTINGS_QUERY_KEY } from "@/hooks/use-settings/storage";
import { hostUpdates } from "@/runtime/host-updates";
import { AgentHolderUpdateCard } from "./holder-update-card";
import { HostStatusBadges, UpdateDaemonCard } from "./host-page";

const noop = () => undefined;
function testToast(show: (content: React.ReactNode) => typeof noop) {
  return { show, copied: noop, error: noop };
}
function updateHost(serverId: string): HostProfile {
  return {
    serverId,
    label: "Peer",
    appearance: defaultHostAppearance(),
    lifecycle: {},
    connections: [],
    preferredConnectionId: null,
    createdAt: "",
    updatedAt: "",
  };
}
const hiddenEnableDaemonOption = { visible: false, onPress: noop };

const hostState = vi.hoisted(() => ({
  connected: false,
  desktopStatus: null as { serverId: string; listen: string; status: string } | null,
  active: true,
  client: null as object | null,
  source: null as { call: (method: string, params: unknown) => Promise<unknown> } | null,
  notify: vi.fn(async () => true),
  open: vi.fn(),
  profiles: [] as HostProfile[],
  clusterHosts: [] as Array<{ serverId: string; label: string }>,
}));

// Styles in host-page read many theme keys at module load; only the badge's colors matter here,
// so any other key resolves to an inert object.
const { theme } = vi.hoisted(() => {
  const inert = (target: object): unknown =>
    new Proxy(target, {
      get: (obj, key, receiver) => {
        if (typeof key === "symbol") return Reflect.get(obj, key, receiver);
        if (key in obj) {
          const value = Reflect.get(obj, key, receiver);
          return typeof value === "object" && value !== null ? inert(value) : value;
        }
        return inert({});
      },
    });
  return {
    theme: inert({
      spacing: { 0.5: 2, 1: 4, 2: 8, 3: 12, 4: 16, 6: 24 },
      fontSize: { xs: 11, sm: 13, base: 15 },
      fontWeight: { medium: 500 },
      borderRadius: { md: 6, lg: 8, xl: 12 },
      borderWidth: { 1: 1 },
      opacity: { 50: 0.5 },
      colors: {
        surface0: "#000",
        surface2: "#222",
        foreground: "#fff",
        foregroundMuted: "#aaa",
        border: "#555",
        accent: "#0a84ff",
        statusDotSuccess: "#0f0",
        statusDotWarning: "#ff0",
        statusDotDanger: "#f00",
        destructive: "#f00",
        statusDotMuted: "#888",
        palette: { red: { 300: "#f87171" } },
      },
    }) as Record<string, unknown>,
  };
});

vi.mock("react-native-unistyles", () => ({
  StyleSheet: {
    create: (factory: unknown) => (typeof factory === "function" ? factory(theme) : factory),
  },
  useUnistyles: () => ({ theme, rt: { breakpoint: "lg" } }),
  withUnistyles: <T,>(component: T) => component,
}));

// Not used by the badge; its ESM build does not load under vitest.
vi.mock("expo-router/react-navigation", () => ({
  useFocusEffect: () => undefined,
  useIsFocused: () => false,
}));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, params?: { agents?: string }) =>
      params?.agents ? `${key} ${params.agents}` : key,
  }),
  initReactI18next: { type: "3rdParty", init: () => undefined },
  Trans: () => null,
}));

vi.mock("@/utils/app-version", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@/utils/app-version")>()),
  resolveAppVersion: () => "1.0.0",
}));
vi.mock("@/rust-v2/source", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@/rust-v2/source")>()),
  useRustSource: () => hostState.source,
}));
vi.mock("@/rust-v2/hooks", () => ({ useClusterHosts: () => ({ data: hostState.clusterHosts }) }));
vi.mock("@/hooks/use-is-local-daemon", () => ({
  useIsLocalDaemon: () => true,
  useIsConfirmedNotLocalDaemon: () => false,
  useLocalDaemonServerIdState: () => ({ status: "resolved", serverId: "direct-ts" }),
  useLocalDaemonServerId: () => "srv_1",
}));

vi.mock("@/desktop/hooks/use-daemon-status", () => ({
  useDaemonStatus: () => ({ data: { status: hostState.desktopStatus } }),
}));
vi.mock(import("@/desktop/settings/desktop-settings"), async (importOriginal) => {
  const actual = await importOriginal();
  return {
    ...actual,
    useDesktopSettings: () => ({
      settings: actual.DEFAULT_DESKTOP_SETTINGS,
      isLoading: false,
      isSaving: false,
      error: null,
      updateSettings: async () => undefined,
    }),
  };
});
vi.mock("./host-appearance-section", () => ({ HostAppearanceSection: () => null }));

vi.mock("@/hooks/use-app-visible", () => ({ useAppVisible: () => hostState.active }));
vi.mock("@/utils/app-visibility", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@/utils/app-visibility")>()),
  getIsAppActivelyVisible: () => hostState.active,
}));
vi.mock("@/utils/os-notifications", () => ({ sendOsNotification: hostState.notify }));
vi.mock("@/navigation/settings-navigation", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@/navigation/settings-navigation")>()),
  openHostOverview: hostState.open,
}));

// Settings reads the saved profile separately from the cluster's current name.
vi.mock("@/runtime/host-runtime", () => ({
  useHostRuntimeSnapshot: () =>
    hostState.client && {
      client: hostState.client,
      connectionStatus: "online",
      connectionEpoch: 1,
    },
  useHostRuntimeClient: () => null,
  useHostRuntimeConnectionStatus: () => "offline",
  useHostRuntimeIsConnected: () => hostState.connected,
  useHostMutations: () => ({}),
  useHostRemovalRevokesAccess: () => false,
  useHostProfile: (serverId: string) =>
    hostState.profiles.find((host) => host.serverId === serverId),
  useHosts: () => hostState.profiles,
  getHostRuntimeStore: () => ({}),
  useHostRuntimeStore: () => ({}),
}));

describe("Host settings labels", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    useSessionStore.setState({ sessions: {} });
    hostState.desktopStatus = null;
    hostState.connected = false;
    hostState.active = true;
    hostState.client = null;
    hostState.source = null;
    vi.unstubAllGlobals();
    hostState.profiles = [];
    hostState.clusterHosts = [];
  });

  it.each(["direct-ts", "standalone-rs"])(
    "offers a verified newer release for %s once per target",
    async (serverId) => {
      const host = updateHost(serverId);
      const query = new QueryClient();
      const show = vi.fn(() => noop);
      const api = testToast(show);
      const info = toDaemonServerInfo(
        parseServerInfoStatusPayload({
          status: "server_info",
          serverId,
          hostname: "host",
          version: "1.0.0",
          features: { daemonSelfUpdate: true },
        })!,
      );
      useSessionStore.getState().initializeSession(serverId, null);
      useSessionStore.getState().updateSessionServerInfo(serverId, info);
      const release = vi.fn(async () => ({ ok: true, json: async () => ({ version: "1.0.1" }) }));
      vi.stubGlobal("fetch", release);
      const call = vi.fn(async (method: string) =>
        method === "daemon.status"
          ? { host_id: serverId, pid: 10, version: "1.0.0" }
          : { current: "1.0.0", latest: "1.0.1", available: true, can_apply: true },
      );
      hostState.client = serverId === "direct-ts" ? {} : { rustTopicSource: () => ({ call }) };
      await act(async () =>
        root.render(
          <QueryClientProvider client={query}>
            <ToastApiProvider api={api}>
              <HostUpdateNotices host={host} />
            </ToastApiProvider>
          </QueryClientProvider>,
        ),
      );
      const updates = hostUpdates(serverId);
      await vi.waitFor(() => expect(show).toHaveBeenCalledTimes(1));
      expect(updates.store.getState().offer).toBe("1.0.1");
      updates.invalidate();
      await vi.waitFor(() => {
        if (serverId === "direct-ts") expect(release).toHaveBeenCalledTimes(2);
        else
          expect(call.mock.calls).toEqual([
            ["daemon.status", {}],
            ["daemon.update.check", {}],
            ["daemon.status", {}],
            ["daemon.update.check", {}],
          ]);
      });
      expect(show).toHaveBeenCalledTimes(1);
      query.clear();
    },
  );

  it.each(["pass", "fail"])(
    "reconciles an external trial ending in %s without a host marker",
    async (outcome) => {
      vi.useFakeTimers();
      const host = updateHost("external-" + outcome);
      const updates = hostUpdates(host.serverId);
      const query = new QueryClient();
      const show = vi.fn(() => noop);
      const api = testToast(show);
      const from = { sha256: "old" };
      const to = { sha256: "new" };
      const trial = { attempt: "1", started_at: 1, from, to, outcome: "trial" };
      const status = { host_id: host.serverId, pid: 10, version: "1", build: to };
      const call = vi
        .fn()
        .mockResolvedValueOnce({ ...status, last_upgrade: trial })
        .mockRejectedValueOnce(new Error("transient disconnect"))
        .mockResolvedValueOnce({
          ...status,
          build: undefined,
          last_upgrade: { ...trial, outcome: outcome === "pass" ? "pass" : "trial" },
        })
        .mockResolvedValueOnce({
          ...status,
          build: outcome === "pass" ? to : from,
          last_upgrade: { ...trial, outcome },
        })
        .mockResolvedValue({ current: "1", available: false });
      hostState.client = { rustTopicSource: () => ({ call }) };
      const render = () =>
        act(async () =>
          root.render(
            <QueryClientProvider client={query}>
              <ToastApiProvider api={api}>
                <HostUpdateNotices host={host} />
              </ToastApiProvider>
            </QueryClientProvider>,
          ),
        );
      try {
        hostState.active = false;
        await render();
        expect(updates.store.getState().state.status).toBe("updating");
        hostState.active = true;
        await render();
        expect(call).toHaveBeenCalledTimes(2);
        await vi.advanceTimersByTimeAsync(5000);
        expect(updates.store.getState().state.status).not.toBe("complete");
        expect(show).not.toHaveBeenCalled();
        await vi.advanceTimersByTimeAsync(5000);
        expect(updates.store.getState().state).toMatchObject(
          outcome === "pass" ? { status: "complete" } : { status: "failed", title: "Rolled back" },
        );
        await vi.advanceTimersByTimeAsync(30000);
        expect(call.mock.calls.map(([method]) => method)).toEqual([
          "daemon.status",
          "daemon.status",
          "daemon.status",
          "daemon.status",
          "daemon.update.check",
        ]);
        expect(show).toHaveBeenCalledTimes(1);
      } finally {
        query.clear();
        vi.useRealTimers();
      }
    },
  );

  it.each([
    [{ state: "current" }, ["current"]],
    [{ state: "pending", since: 1 }, ["pendingSince", "waiting Fix the build"]],
    [{ state: "kept", since: 1 }, ["kept"]],
    [undefined, []],
  ])("shows the agent holder's update state %o", async (update, expected) => {
    hostState.connected = true;
    const call = vi.fn(async () => ({
      host_id: "holder",
      pid: 7,
      busy_agents: [{ id: "agt_1", title: "Fix the build", status: "running" }],
      update,
    }));
    hostState.source = { call };
    const query = new QueryClient();
    try {
      await act(async () =>
        root.render(
          <QueryClientProvider client={query}>
            <AgentHolderUpdateCard serverId="holder" />
          </QueryClientProvider>,
        ),
      );
      // One turn for the reply, one for React Query to tell the row.
      await act(async () => new Promise((resolve) => setTimeout(resolve, 20)));
      expect(call).toHaveBeenCalled();
      for (const key of expected)
        expect(container.textContent).toContain(`settings.host.daemon.holderUpdate.${key}`);
      if (!expected.length) expect(container.textContent).toBe("");
    } finally {
      query.clear();
    }
  });

  it("refreshes the open daemon Version row only for the updated host", async () => {
    const host = updateHost("version-row");
    const query = new QueryClient();
    const queryKey = rustDaemonStatusQueryKey(host.serverId);
    const other = rustDaemonStatusQueryKey("other");
    query.setQueryData(queryKey, { version: "0.0.9" });
    query.setQueryData(other, { version: "0.0.9" });
    const observer = new QueryObserver(query, {
      queryKey,
      queryFn: async () => ({ version: "0.1.0" }),
      staleTime: 30_000,
    });
    const stop = observer.subscribe(noop);
    const api = testToast(() => noop);
    try {
      await act(async () =>
        root.render(
          <QueryClientProvider client={query}>
            <ToastApiProvider api={api}>
              <HostUpdateNotices host={host} />
            </ToastApiProvider>
          </QueryClientProvider>,
        ),
      );
      const updates = hostUpdates(host.serverId);
      updates.set({ status: "updating", phase: "Starting" });
      expect(query.getQueryData(queryKey)).toEqual({ version: "0.0.9" });
      updates.set({ status: "complete", workerVersion: "0.1.0" });
      await vi.waitFor(() => expect(query.getQueryData(queryKey)).toEqual({ version: "0.1.0" }));
      expect(query.getQueryState(other)?.isInvalidated).toBe(false);
    } finally {
      stop();
      query.clear();
    }
  });

  it("updates one notice in place and routes background results to the same destination", async () => {
    const host = updateHost("notice-peer");
    const updates = hostUpdates(host.serverId);
    const query = new QueryClient();
    const show = vi.fn((_content: React.ReactNode) => noop);
    const api = testToast(show);
    const render = (content?: React.ReactNode) =>
      act(async () =>
        root.render(
          <QueryClientProvider client={query}>
            <ToastApiProvider api={api}>
              <HostUpdateNotices host={host} />
              {content}
            </ToastApiProvider>
          </QueryClientProvider>,
        ),
      );
    await render();
    updates.store.setState({ from: "1", target: "2" });
    updates.set({ status: "updating", phase: "Starting" });
    expect(show).toHaveBeenCalledTimes(1);
    await render(show.mock.calls[0][0]);
    await act(async () => updates.set({ status: "updating", phase: "Installing" }));
    expect(container.textContent).toContain("Installing");
    expect(container.textContent).toContain("Peer");
    expect(container.textContent).toContain("1 → 2");
    expect(show).toHaveBeenCalledTimes(1);
    const viewHost = Array.from(container.querySelectorAll("*")).find(
      (element) => element.childElementCount === 0 && element.textContent === "View host",
    );
    expect(viewHost).toBeTruthy();
    await act(async () => {
      viewHost?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    });
    expect(hostState.open).toHaveBeenCalledWith(host.serverId);
    hostState.active = false;
    await act(async () => updates.set({ status: "complete", workerVersion: "2" }));
    expect(hostState.notify).toHaveBeenCalledWith(
      expect.objectContaining({ data: { kind: "host-update", serverId: "notice-peer" } }),
    );
    query.setQueryData(APP_SETTINGS_QUERY_KEY, { notifications: { enabled: false } });
    await act(async () => updates.set({ status: "updating", phase: "Restarting" }));
    await act(async () =>
      updates.set({ status: "failed", title: "Offline", message: "Reconnect failed" }),
    );
    expect(hostState.notify).toHaveBeenCalledTimes(1);
    expect(updates.store.getState().state.status).toBe("failed");
    query.clear();
  });

  it("retains the update card across navigation and keeps desktop management separate", async () => {
    const host = updateHost("remote-update");
    const info = toDaemonServerInfo(
      parseServerInfoStatusPayload({
        status: "server_info",
        serverId: host.serverId,
        hostname: "host",
        version: "0.0.1",
        desktopManaged: true,
      })!,
    );
    useSessionStore.getState().initializeSession(host.serverId, null);
    useSessionStore.getState().updateSessionServerInfo(host.serverId, info);
    await act(async () => root.render(<UpdateDaemonCard host={host} />));
    expect(container.textContent).toContain("settings.host.daemon.update.desktopManagedHint");
    await act(async () => root.render(null));
    const updates = hostUpdates(host.serverId);
    updates.set({ status: "updating", phase: "Downloading" });
    await act(async () => root.render(<UpdateDaemonCard host={host} />));
    expect(container.textContent).toContain("Downloading");
    await act(async () => root.render(null));
    updates.set({ status: "failed", title: "Update failed", message: "Host disconnected" });
    await act(async () => root.render(<UpdateDaemonCard host={host} />));
    expect(container.textContent).toContain("Host disconnected");
  });

  it("shows the label the daemon reported in host.info, not the plain version", async () => {
    // The shape the rust app adapter maps host.info into (rust/app-adapter daemon-client.ts).
    const payload = parseServerInfoStatusPayload({
      status: "server_info",
      serverId: "srv_1",
      hostname: "bakery",
      version: "0.1.0",
      versionLabel: "0.1.0-8ca0ae2b8",
    });
    expect(payload).not.toBeNull();
    const info = toDaemonServerInfo(payload!);
    useSessionStore.setState({
      sessions: { srv_1: { serverInfo: info } } as never,
    });

    await act(async () => {
      root.render(<HostStatusBadges serverId="srv_1" />);
    });

    expect(container.textContent).toContain("0.1.0-8ca0ae2b8");
    expect(container.textContent).not.toMatch(/(^|[^-\w])0\.1\.0(?!-)/);
  });

  it("shows the saved port and the local daemon listener while disconnected", async () => {
    hostState.profiles = [
      {
        ...updateHost("srv_1"),
        connections: [
          {
            id: "direct:localhost:7767",
            type: "directTcp",
            endpoint: "localhost:7767",
            useTls: false,
          },
        ],
      },
    ];
    hostState.desktopStatus = { serverId: "srv_1", status: "running", listen: "127.0.0.1:6866" };
    await act(async () => {
      root.render(<ClientHostDetailPage serverId="srv_1" onBack={noop} onAddHost={noop} />);
    });
    expect(container.textContent).toContain("localhost:7767");
    expect(container.textContent).toContain("127.0.0.1:6866");
  });

  it("shows the local daemon name in Hosts and host details while connected", async () => {
    const serverId = "srv_1";
    const localProfile: HostProfile = {
      serverId,
      label: "Host",
      appearance: defaultHostAppearance(),
      lifecycle: {},
      connections: [],
      preferredConnectionId: null,
      createdAt: "",
      updatedAt: "",
    };
    hostState.profiles = [
      localProfile,
      { ...localProfile, serverId: "remote", label: "Saved remote" },
      { ...localProfile, serverId: "routed", label: "Old cluster name" },
    ];
    hostState.clusterHosts = [{ serverId: "routed", label: "Current cluster name" }];
    useSessionStore.setState({
      sessions: {
        [serverId]: { serverInfo: { serverId, hostname: "m1pro", version: null } },
        remote: { serverInfo: { serverId: "remote", hostname: "Remote live name", version: null } },
      } as never,
    });

    const render = async () => {
      await act(async () => {
        root.render(
          <>
            <ClientHostsSection
              onSelectHost={noop}
              onAddHost={noop}
              enableBuiltInDaemonOption={hiddenEnableDaemonOption}
            />
            <ClientHostDetailPage serverId={serverId} onBack={noop} onAddHost={noop} />
          </>,
        );
      });
    };
    const label = (testId: string) =>
      container.querySelector(`[data-testid="${testId}"]`)?.textContent;

    await render();
    expect(label("client-host-row-srv_1")).toBe("Host");
    expect(label("client-host-detail-title")).toBe("Host");

    hostState.connected = true;
    await render();
    expect(label("client-host-row-srv_1")).toBe("m1pro");
    expect(label("client-host-detail-title")).toBe("m1pro");
    expect(label("client-host-row-remote")).toBe("Saved remote");
    expect(label("client-host-row-routed")).toBe("Current cluster name");
  });
});
