import { EventEmitter } from "node:events";
import { expect, it, vi } from "vitest";
import { registerNotificationHandlers } from "./notifications.js";

const desktop = vi.hoisted(() => ({
  handle: vi.fn(),
  shown: vi.fn(),
  window: {
    isDestroyed: () => false,
    isMinimized: () => true,
    restore: vi.fn(),
    show: vi.fn(),
    focus: vi.fn(),
    webContents: { send: vi.fn() },
  },
}));

vi.mock("electron", async () => ({
  ipcMain: { handle: desktop.handle },
  BrowserWindow: { fromWebContents: () => desktop.window },
  nativeImage: { createFromPath: () => ({ isEmpty: () => true }) },
  Notification: class extends (await import("node:events")).EventEmitter {
    static isSupported() {
      return true;
    }
    show() {
      desktop.shown(this);
    }
    close = vi.fn();
  },
}));

vi.mock("../settings/desktop-settings-electron.js", () => ({
  getDesktopSettingsStore: () => ({ get: async () => ({ notifications: { playSound: false } }) }),
}));

it("replaces progress only for the updated host and restores its sender on click", async () => {
  registerNotificationHandlers();
  const send = desktop.handle.mock.calls.find(([name]) => name === "paseo:notification:send")?.[1];
  const update = { kind: "host-update", serverId: "peer" };
  const show = async (
    title: string,
    data: Record<string, string>,
  ): Promise<EventEmitter & { close: () => void }> => {
    await send({ sender: {} }, { title, data });
    return desktop.shown.mock.lastCall?.[0];
  };
  const first = await show("Updating", update);
  const other = await show("Updating", { ...update, serverId: "other" });
  const agent = await show("Done", { serverId: "peer", agentId: "a" });
  const done = await show("Updated", update);
  expect(first.close).toHaveBeenCalledOnce();
  expect(other.close).not.toHaveBeenCalled();
  expect(agent.close).not.toHaveBeenCalled();
  first.emit("close");
  first.emit("click");
  done.emit("click");
  expect(desktop.window.restore).toHaveBeenCalledOnce();
  expect(desktop.window.focus).toHaveBeenCalledOnce();
  expect(desktop.window.webContents.send).toHaveBeenCalledExactlyOnceWith(
    "paseo:event:notification-click",
    { data: update },
  );
});
