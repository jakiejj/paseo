/**
 * @vitest-environment jsdom
 */
import React, { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useSessionStore } from "@/stores/session-store";
import { toDaemonServerInfo } from "@/stores/session-store";
import { parseServerInfoStatusPayload } from "@getpaseo/protocol/messages";
import { HostStatusBadges } from "./host-page";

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
  useUnistyles: () => ({ theme }),
  withUnistyles: <T,>(component: T) => component,
}));

// Not used by the badge; its ESM build does not load under vitest.
vi.mock("expo-router/react-navigation", () => ({ useFocusEffect: () => undefined }));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({ t: (key: string) => key }),
  initReactI18next: { type: "3rdParty", init: () => undefined },
  Trans: () => null,
}));

// The badge reads the cluster's member list; this test has no cluster.
vi.mock("@/rust-v2/hooks", () => ({ useClusterHosts: () => ({ data: [] }) }));
vi.mock("@/hooks/use-is-local-daemon", () => ({ useLocalDaemonServerId: () => null }));

// No live connection in this test: the badge only needs the session's server info.
vi.mock("@/runtime/host-runtime", () => ({
  useHostRuntimeSnapshot: () => null,
  useHosts: () => [],
  getHostRuntimeStore: () => ({}),
}));

describe("Hosts screen version label", () => {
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
});
