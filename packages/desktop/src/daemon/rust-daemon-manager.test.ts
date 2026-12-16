import { execFileSync, spawn, spawnSync } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";
import { WebSocket } from "ws";
import {
  chooseRustDaemonListen,
  isSameDaemonEndpoint,
  windowsStopCommand,
} from "./rust-daemon-manager.js";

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
const settings = vi.hoisted(() => ({ manageBuiltInDaemon: true }));
vi.mock("../settings/desktop-settings-electron.js", () => ({
  getDesktopSettingsStore: () => ({
    get: async () => ({
      daemon: { manageBuiltInDaemon: settings.manageBuiltInDaemon, keepRunningAfterQuit: false },
    }),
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

function listenOn(port: number): Promise<net.Server> {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.once("error", reject);
    server.listen(port, "127.0.0.1", () => resolve(server));
  });
}

describe("chooseRustDaemonListen", () => {
  let home: string;

  beforeAll(() => {
    home = mkdtempSync(path.join(os.tmpdir(), "paseo-rs-listen-"));
  });

  afterAll(() => {
    rmSync(home, { recursive: true, force: true });
  });

  it("picks a free port when another process holds the default one, and drops it once free", async () => {
    const port = await freePort();
    const holder = await listenOn(port);
    const fallback = await chooseRustDaemonListen(home, `127.0.0.1:${port}`);
    expect(fallback).toMatch(/^127\.0\.0\.1:\d+$/);
    expect(fallback).not.toBe(`127.0.0.1:${port}`);
    expect(readFileSync(path.join(home, "desktop-listen"), "utf8").trim()).toBe(fallback);

    await new Promise<void>((resolve) => holder.close(() => resolve()));
    expect(await chooseRustDaemonListen(home, `127.0.0.1:${port}`)).toBeNull();
    expect(existsSync(path.join(home, "desktop-listen"))).toBe(false);
  });

  it("keeps a listen address config.toml sets, even when it is taken", async () => {
    const port = await freePort();
    const holder = await listenOn(port);
    writeFileSync(path.join(home, "config.toml"), `[server]\nlisten = "127.0.0.1:${port}"\n`);
    try {
      expect(await chooseRustDaemonListen(home, `127.0.0.1:${port}`)).toBeNull();
    } finally {
      rmSync(path.join(home, "config.toml"));
      await new Promise<void>((resolve) => holder.close(() => resolve()));
    }
  });
});

function isAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

async function waitUntilGone(pid: number, timeoutMs = 15_000): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (!isAlive(pid)) return true;
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  return !isAlive(pid);
}

describe("rustDaemonStopArgs", () => {
  it("ends terminals only when the app quits", async () => {
    const { rustDaemonStopArgs } = await import("./rust-daemon-manager.js");
    expect(rustDaemonStopArgs("quit")).toContain("--kill-terminals");
    for (const reason of ["restart", "app_update", "version_mismatch", "manual_ipc"] as const) {
      expect(rustDaemonStopArgs(reason)).not.toContain("--kill-terminals");
    }
  });
});

describe("windowsStopCommand", () => {
  it("ends the daemon with its agents and terminals", () => {
    expect(windowsStopCommand(1234)).toEqual({
      file: "taskkill",
      args: ["/PID", "1234", "/T", "/F"],
    });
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

    // With management off, restart reports why instead of throwing, and leaves the daemon up.
    settings.manageBuiltInDaemon = false;
    try {
      const restarted = (await handlers.restart_desktop_daemon()) as Record<string, unknown>;
      expect(restarted).toMatchObject({ status: "running", pid: started.pid });
      expect(restarted.error).toMatch(/management is disabled/);
    } finally {
      settings.manageBuiltInDaemon = true;
    }

    // A terminal lives in the pty-holder, which outlives a plain daemon stop.
    const cli = (...args: string[]): string =>
      execFileSync(binary, ["--url", `ws://127.0.0.1:${port}/ws`, "--json", ...args], {
        env: { ...process.env, PASEO_RS_HOME: home },
        encoding: "utf8",
      });
    const repo = path.join(home, "repo");
    mkdirSync(repo);
    execFileSync("git", ["init", "-q", repo]);
    execFileSync("git", [
      "-C",
      repo,
      "-c",
      "user.name=t",
      "-c",
      "user.email=t@t",
      "commit",
      "-q",
      "--allow-empty",
      "-m",
      "init",
    ]);
    const opened = JSON.parse(cli("project", "open", repo)) as { workspace: { id: string } };
    cli("terminal", "create", "--workspace", opened.workspace.id, "--", "sh", "-c", "exec cat");
    const status = JSON.parse(cli("daemon", "status")) as { pty_holders: { pid: number }[] };
    const holderPid = status.pty_holders[0].pid;
    expect(isAlive(holderPid)).toBe(true);

    // Quitting with "Keep daemon running after quit" off ends the terminals too.
    const stopped = (await handlers.stop_desktop_daemon({ reason: "quit" })) as Record<
      string,
      unknown
    >;
    expect(stopped.status).toBe("stopped");
    expect(await waitUntilGone(holderPid)).toBe(true);
    expect(await handlers.desktop_local_credential({ listen: `localhost:${port}` })).toBeNull();
  }, 60_000);
});

const hasFlock = spawnSync("flock", ["--version"]).status === 0;

describe.skipIf(!existsSync(binary) || !hasFlock)("rust daemon manager with a stuck daemon", () => {
  it("does not launch a second daemon while an unresponsive one holds the home", async () => {
    const home = mkdtempSync(path.join(os.tmpdir(), "paseo-rs-stuck-"));
    const port = await freePort();
    writeFileSync(
      path.join(home, "config.toml"),
      `[server]\nlisten = "127.0.0.1:${port}"\n[skills]\ntargets = []\n`,
    );
    // Holds daemon.pid's lock and records its pid, the way `daemon run` does, but never answers.
    const pidFile = path.join(home, "daemon.pid");
    const stuck = spawn("flock", [pidFile, "sh", "-c", `echo $$ > "${pidFile}"; exec sleep 60`], {
      stdio: "ignore",
    });
    const previousHome = process.env.PASEO_RS_HOME;
    process.env.PASEO_RS_HOME = home;
    process.env.PASEO_RS_BIN = binary;
    try {
      const recorded = () => (existsSync(pidFile) ? readFileSync(pidFile, "utf8").trim() : "");
      for (let i = 0; i < 50 && !recorded(); i++) {
        await new Promise((resolve) => setTimeout(resolve, 50));
      }
      const manager = await import("./rust-daemon-manager.js");
      const handlers = manager.createRustDaemonCommandHandlers();
      const status = (await handlers.start_desktop_daemon()) as Record<string, unknown>;
      expect(status.status).toBe("errored");
      expect(status.pid).toBe(Number(recorded()));
      expect(existsSync(path.join(home, "desktop-launch.json"))).toBe(false);
    } finally {
      stuck.kill();
      if (previousHome === undefined) delete process.env.PASEO_RS_HOME;
      else process.env.PASEO_RS_HOME = previousHome;
      rmSync(home, { recursive: true, force: true });
    }
  }, 60_000);
});

describe("RS LAN pairing", () => {
  it("accepts only peers on a directly attached Mac LAN", async () => {
    const { onLan } = await import("../features/lan.js");
    const entry = {
      address: "192.168.5.8",
      family: "IPv4" as const,
      netmask: "255.255.255.0",
      internal: false,
      mac: "",
      cidr: "192.168.5.8/24",
    };
    expect(onLan(entry.address, "192.168.5.9", { en0: [entry] })).toBe(true);
    expect(onLan(entry.address, "192.168.6.9", { en0: [entry] })).toBe(false);
    expect(onLan(entry.address, "192.168.5.9", { utun1: [entry] })).toBe(false);
    expect(onLan("127.0.0.1", "127.0.0.1", { en0: [entry] })).toBe(false);
  });

  it.skipIf(process.platform !== "darwin")(
    "binds approval to TLS and rejects unpaired or revoked devices",
    async () => {
      const { LanGateway } = await import("../features/lan.js");
      const tls = await import("node:tls");
      const dir = mkdtempSync(path.join(os.tmpdir(), "lan-"));
      const target = net.createServer((socket) => socket.pipe(socket));
      await new Promise<void>((resolve) => target.listen(0, "127.0.0.1", resolve));
      let port = 0;
      let approve = false;
      const token = "psk_" + "a".repeat(48);
      const issue = vi.fn(async () => token);
      const revoke = vi.fn(async () => {});
      let code = "";
      const actions = {
        approve: async (c: string) => {
          code = c;
          return approve;
        },
        issue,
        revoke,
        port: async () => (target.address() as net.AddressInfo).port,
        failure: () => {
          throw new Error("gateway failed");
        },
      };
      const network = {
        host: "127.0.0.1",
        accept: () => true,
        advertise: (_name: string, p: number) => {
          port = p;
          return () => {};
        },
      };
      let gateway = new LanGateway(dir, actions, network);
      let expected = "";
      const request = (line: string) =>
        new Promise<string>((resolve, reject) => {
          const socket = tls.connect({ host: "127.0.0.1", port, rejectUnauthorized: false }, () => {
            expected = socket
              .exportKeyingMaterial(4, "EXPORTER-Paseo-LAN-v1", Buffer.alloc(0))
              .toString("hex")
              .toUpperCase();
            socket.write(line + "\n");
          });
          socket.once("error", reject);
          socket.once("data", (bytes) => {
            resolve(bytes.toString());
            socket.destroy();
          });
          socket.once("close", () => resolve(""));
        });
      try {
        await gateway.start();
        expect(await request("PAIR")).toBe("");
        expect(code).toBe("");
        await gateway.start(true);
        expect(await request("PAIR")).toBe("");
        expect(issue).not.toHaveBeenCalled();
        approve = true;
        expect(await request("PAIR")).toBe(token + "\n");
        expect(code).toBe(expected);
        expect(await request("PAIR")).toBe("");
        expect(issue).toHaveBeenCalledTimes(1);
        expect(readFileSync(path.join(dir, "devices.json"), "utf8")).not.toContain(token);
        gateway.stop();
        gateway = new LanGateway(dir, actions, network);
        await gateway.start();
        expect(await request("OPEN psk_00")).toBe("");
        expect(await request("OPEN " + token)).toBe("OK\n");
        await gateway.revoke(gateway.devices[0].name);
        expect(revoke).toHaveBeenCalledOnce();
        expect(await request("OPEN " + token)).toBe("");
      } finally {
        gateway.stop(true);
        target.close();
        rmSync(dir, { recursive: true, force: true });
      }
    },
  );
});
