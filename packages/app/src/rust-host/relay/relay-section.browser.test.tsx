import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import React, { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { I18nextProvider } from "react-i18next";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { SettingsCard } from "@/components/settings";
import { i18n } from "@/i18n/i18next";
import type { RelayStatus, RustHostClient } from "../client";
import { RelayRows } from "./relay-section";

const HOST = "hst_relay";
const OFFER_URL = "paseo-rs://pair#offer=secret-offer";
const runtime = vi.hoisted(() => ({
  connections: [] as { type: string }[],
  active: "directTcp",
  addRelayRoute: vi.fn(async () => undefined),
}));
const confirmDialog = vi.hoisted(() => vi.fn(async () => false));

vi.mock("@/runtime/host-runtime", () => ({
  useHostRuntimeClient: () => null,
  useHostRuntimeIsConnected: vi.fn(),
  isHostRuntimeConnected: vi.fn(),
  useHostRuntimeConnectionStatus: vi.fn(),
  getHostRuntimeStore: vi.fn(),
  useHosts: () => [{ serverId: HOST, connections: runtime.connections }],
  useHostMutations: () => ({ addRelayRoute: runtime.addRelayRoute }),
  useHostRuntimeSnapshot: () => ({ activeConnection: { type: runtime.active } }),
}));
vi.mock("@/utils/confirm-dialog", () => ({ confirmDialog }));

let root: Root | null = null;
let container: HTMLDivElement | null = null;

beforeEach(() => vi.stubGlobal("React", React));
afterEach(() => {
  act(() => root?.unmount());
  container?.remove();
  runtime.connections = [{ type: "directTcp" }];
  runtime.active = "directTcp";
  vi.clearAllMocks();
});

function mount(initial: RelayStatus) {
  let status = initial;
  const calls = {
    getRelayStatus: vi.fn(async () => status),
    setRelayEnabled: vi.fn(async (enabled: boolean) => {
      status = { ...status, enabled, state: enabled ? "connected" : "disconnected" };
      return status;
    }),
    createRelayOffer: vi.fn(async () => ({ url: OFFER_URL })),
  };
  const client = calls as unknown as RustHostClient;
  const queryClient = new QueryClient();
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
  act(() => {
    root?.render(
      <I18nextProvider i18n={i18n}>
        <QueryClientProvider client={queryClient}>
          <SettingsCard>
            <RelayRows serverId={HOST} client={client} />
          </SettingsCard>
        </QueryClientProvider>
      </I18nextProvider>,
    );
  });
  return calls;
}

const text = () => container?.textContent ?? "";
const off: RelayStatus = { enabled: false, endpoint: "relay.test:443", state: "disconnected" };
const on: RelayStatus = { ...off, enabled: true, state: "connected" };

describe("relay settings", () => {
  it("turns the relay on, then adds a route for this device without showing the offer", async () => {
    const client = mount(off);
    const toggle = page.getByRole("switch");
    await expect.element(toggle).toBeEnabled();

    await toggle.click();
    expect(client.setRelayEnabled).toHaveBeenCalledWith(true);
    await expect.poll(text).toContain("Connected to relay.test:443");

    await page.getByTestId("rust-host-relay-use-here").click();
    await expect.poll(() => runtime.addRelayRoute.mock.calls).toEqual([[HOST, OFFER_URL]]);
    expect(text()).not.toContain("secret-offer");
  });

  it("turns the relay on and adds the route with one tap", async () => {
    const client = mount(off);
    await expect.poll(text).toContain("Turns the relay on");
    await page.getByTestId("rust-host-relay-use-here").click();
    await expect.poll(() => runtime.addRelayRoute.mock.calls).toEqual([[HOST, OFFER_URL]]);
    expect(client.setRelayEnabled.mock.calls).toEqual([[true]]);
    await expect.poll(text).toContain("Connected to relay.test:443");
  });

  it("shows why adding the route failed", async () => {
    runtime.addRelayRoute.mockRejectedValueOnce(new Error("Connection timed out"));
    mount(on);
    await page.getByTestId("rust-host-relay-use-here").click();
    await expect.poll(text).toContain("Connection timed out");
  });

  it("asks before cutting the relay this device is using", async () => {
    runtime.connections = [{ type: "relay" }];
    runtime.active = "relay";
    const client = mount(on);
    await expect.poll(text).toContain("This device can connect through the relay.");
    await page.getByRole("switch").click();
    await expect.poll(() => confirmDialog.mock.calls.length).toBe(1);
    expect(client.setRelayEnabled).not.toHaveBeenCalled();

    confirmDialog.mockResolvedValueOnce(true);
    await page.getByRole("switch").click();
    await expect.poll(() => client.setRelayEnabled.mock.calls).toEqual([[false]]);
  });
});
