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
import { HostStatusBadges } from "./host-page";

const noop = () => undefined;
const hiddenEnableDaemonOption = { visible: false, onPress: noop };

const hostState = vi.hoisted(() => ({
  connected: false,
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
  useTranslation: () => ({ t: (key: string) => key }),
  initReactI18next: { type: "3rdParty", init: () => undefined },
  Trans: () => null,
}));

vi.mock("@/rust-v2/hooks", () => ({ useClusterHosts: () => ({ data: hostState.clusterHosts }) }));
vi.mock("@/hooks/use-is-local-daemon", () => ({
  useIsLocalDaemon: () => true,
  useLocalDaemonServerId: () => "srv_1",
}));

vi.mock("@/desktop/hooks/use-daemon-status", () => ({ useDaemonStatus: () => ({ data: null }) }));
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

// Settings reads the saved profile separately from the cluster's current name.
vi.mock("@/runtime/host-runtime", () => ({
  useHostRuntimeSnapshot: () => null,
  useHostRuntimeConnectionStatus: () => "offline",
  useHostRuntimeIsConnected: () => hostState.connected,
  useHostMutations: () => ({}),
  useHostProfile: (serverId: string) =>
    hostState.profiles.find((host) => host.serverId === serverId),
  useHosts: () => hostState.profiles,
  getHostRuntimeStore: () => ({}),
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
    hostState.connected = false;
    hostState.profiles = [];
    hostState.clusterHosts = [];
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
