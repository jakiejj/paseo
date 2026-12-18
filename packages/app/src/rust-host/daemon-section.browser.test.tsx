import React, { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import { I18nextProvider } from "react-i18next";
import type { PluginListItem } from "@getpaseo/protocol/messages";
import { SettingsCard } from "@/components/settings";
import { i18n } from "@/i18n/i18next";
import type { RustHostClient } from "./client";
import { NativePluginRow } from "./daemon-section";

let root: Root | null = null;
let container: HTMLDivElement | null = null;

const clientSpy = {
  getPluginLogs: vi.fn(async () => [
    {
      sequence: 1,
      timestamp: "2026-12-18T00:00:00.000Z",
      stream: "stderr" as const,
      message: "plugin ready",
    },
  ]),
} as unknown as RustHostClient;
const manageSpy = vi.fn(async () => {});

afterEach(() => {
  act(() => root?.unmount());
  container?.remove();
  root = null;
  container = null;
  vi.clearAllMocks();
});

function mount(plugin: PluginListItem) {
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
  act(() => {
    root?.render(
      <I18nextProvider i18n={i18n}>
        <SettingsCard>
          <NativePluginRow plugin={plugin} busy={false} onManage={manageSpy} client={clientSpy} />
        </SettingsCard>
      </I18nextProvider>,
    );
  });
  return { client: clientSpy, onManage: manageSpy };
}

function button(label: string): HTMLButtonElement {
  const candidate = Array.from(document.querySelectorAll("button")).find((item) =>
    item.textContent?.includes(label),
  );
  if (!(candidate instanceof HTMLButtonElement)) throw new Error(`Missing button: ${label}`);
  return candidate;
}

function hasButton(label: string): boolean {
  return Array.from(document.querySelectorAll("button")).some((item) =>
    item.textContent?.includes(label),
  );
}

const externalPlugin: PluginListItem = {
  id: "quota-native",
  name: "Quota native",
  path: "",
  enabled: false,
  status: "disabled",
  nativeStatus: "stopped",
  builtin: false,
};

describe("native plugin settings row", () => {
  it("shows populated state, performs lifecycle actions, and renders fetched logs", async () => {
    const { client, onManage } = mount(externalPlugin);
    expect(container?.textContent).toContain("Quota native");
    expect(container?.textContent).toContain("stopped");

    await act(async () => button("Enable").click());
    expect(onManage).toHaveBeenCalledWith("quota-native", "enable");

    await act(async () => button("Logs").click());
    expect(client.getPluginLogs).toHaveBeenCalledWith("quota-native");
    expect(container?.textContent).toContain("plugin ready");
  });

  it("hides external-only actions for built-ins and older payloads without builtin", () => {
    mount({ ...externalPlugin, builtin: true });
    expect(hasButton("Enable")).toBe(true);
    expect(hasButton("Reload")).toBe(false);
    expect(hasButton("Logs")).toBe(false);

    act(() => root?.unmount());
    container?.remove();
    root = null;
    container = null;

    const { builtin: _builtin, ...legacyPlugin } = externalPlugin;
    const { onManage } = mount(legacyPlugin);
    expect(hasButton("Enable")).toBe(true);
    expect(hasButton("Reload")).toBe(false);
    expect(hasButton("Logs")).toBe(false);
    expect(onManage).not.toHaveBeenCalled();
  });
});
