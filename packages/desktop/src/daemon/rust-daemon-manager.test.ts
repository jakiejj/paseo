import { existsSync, mkdtempSync, rmSync, statSync, writeFileSync } from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";
import { WebSocket } from "ws";
import { isSameDaemonEndpoint } from "./rust-daemon-manager.js";

// Drives the real Rust daemon through the IPC handlers. Needs a built binary: set PASEO_RS_BIN,
// or run `npm run build:desktop:rs`, which stages it in build-rs/bin.
const desktopDir = path.resolve(__dirname, "..", "..");
const binary = process.env.PASEO_RS_BIN ?? path.join(desktopDir, "build-rs", "bin", "paseo");

vi.mock("electron", () => ({
  app: {
    isPackaged: false,
    getAppPath: () => desktopDir,
    getVersion: () => "0.0.0-test",
  },
}));
vi.mock("electron-log/main", () => ({ default: { info: vi.fn() } }));
vi.mock("../settings/desktop-settings-electron.js", () => ({
  getDesktopSettingsStore: () => ({
    get: async () => ({ daemon: { manageBuiltInDaemon: true, keepRunningAfterQuit: false } }),
  }),
}));

function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

function upgrade(port: number, token: string, origin: string): Promise<number> {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(`ws://localhost:${port}/ws?token=${encodeURIComponent(token)}`, {
      origin,
    });
    ws.once("open", () => {
      ws.close();
      resolve(101);
    });
    ws.once("unexpected-response", (_req, res) => {
      resolve(res.statusCode ?? 0);
      ws.terminate();
    });
    ws.once("error", reject);
  });
}

describe("isSameDaemonEndpoint", () => {
  it("matches the app's localhost target to a wildcard listen address", () => {
    expect(isSameDaemonEndpoint("localhost:7767", "127.0.0.1:7767")).toBe(true);
    expect(isSameDaemonEndpoint("localhost:7767", "0.0.0.0:7767")).toBe(true);
    expect(isSameDaemonEndpoint("localhost:7767", "[::]:7767")).toBe(true);
    expect(isSameDaemonEndpoint("localhost:7768", "0.0.0.0:7767")).toBe(false);
    expect(isSameDaemonEndpoint("example.com:7767", "0.0.0.0:7767")).toBe(false);
  });
});

describe.skipIf(!existsSync(binary))("rust daemon manager", () => {
  let home: string;
  let port: number;
  let handlers: Record<string, (args?: Record<string, unknown>) => unknown>;

  beforeAll(async () => {
    home = mkdtempSync(path.join(os.tmpdir(), "paseo-rs-desktop-"));
    port = await freePort();
    writeFileSync(
      path.join(home, "config.toml"),
      `[server]\nlisten = "127.0.0.1:${port}"\n[skills]\ntargets = []\n`,
    );
    process.env.PASEO_RS_HOME = home;
    process.env.PASEO_RS_BIN = binary;
    // Set for the TypeScript daemon (as `npm run dev:desktop` does); the Rust one must ignore it.
    process.env.PASEO_LISTEN = `127.0.0.1:${await freePort()}`;
    const manager = await import("./rust-daemon-manager.js");
    handlers = manager.createRustDaemonCommandHandlers();
  });

  afterAll(async () => {
    await handlers?.stop_desktop_daemon({ reason: "quit" });
    delete process.env.PASEO_LISTEN;
    rmSync(home, { recursive: true, force: true });
  });

  it("runs `Paseo RS <args>` through the bundled Rust CLI", async () => {
    const manager = await import("./rust-daemon-manager.js");
    expect(await manager.runRustCliPassthrough(["--version"])).toBe(0);
    expect(await manager.runRustCliPassthrough(["no-such-command"])).not.toBe(0);
  }, 30_000);

  it("starts the daemon, hands out its token for the listen address, and stops it", async () => {
    expect(await handlers.desktop_daemon_status()).toMatchObject({ status: "stopped" });

    const started = (await handlers.start_desktop_daemon()) as Record<string, unknown>;
    expect(started).toMatchObject({
      status: "running",
      listen: `127.0.0.1:${port}`,
      desktopManaged: true,
      ownedByDesktop: true,
      home,
    });
    expect(started.serverId).toEqual(expect.any(String));
    expect(started.serverId).not.toBe("");

    const tokenFile = path.join(home, "desktop-token");
    expect(statSync(tokenFile).mode & 0o777).toBe(0o600);

    // The app asks with the address it connects to: loopback IPs become `localhost`.
    const token = await handlers.desktop_local_credential({ listen: `localhost:${port}` });
    expect(token).toEqual(expect.stringMatching(/\S/));
    expect(await handlers.desktop_local_credential({ listen: `localhost:${port + 1}` })).toBeNull();
    expect(await handlers.desktop_local_credential({ listen: "example.com:443" })).toBeNull();

    // The daemon admits the renderer's origin with the token, and nothing else.
    expect(await upgrade(port, token as string, "paseo://app")).toBe(101);
    expect(await upgrade(port, token as string, "https://example.com")).toBe(403);
    expect(await upgrade(port, "psk_wrong", "paseo://app")).toBe(401);

    // Starting again finds the running daemon instead of launching a second one.
    const again = (await handlers.start_desktop_daemon()) as Record<string, unknown>;
    expect(again.pid).toBe(started.pid);

    // A confirmation for another daemon is refused.
    await expect(
      handlers.stop_desktop_daemon({ reason: "manual_ipc", pid: 1, startedAt: "never" }),
    ).rejects.toThrow(/changed since confirmation/);

    const stopped = (await handlers.stop_desktop_daemon({ reason: "quit" })) as Record<
      string,
      unknown
    >;
    expect(stopped.status).toBe("stopped");
    expect(await handlers.desktop_local_credential({ listen: `localhost:${port}` })).toBeNull();
  }, 60_000);
});
