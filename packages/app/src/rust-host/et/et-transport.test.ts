import { connect } from "node:net";
import { type Server, createServer } from "node:http";
import { afterEach, describe, expect, it, vi } from "vitest";
import { WebSocketServer } from "ws";
import { createEtTransportFactory, type EtTransportDeps } from "./et-transport";
import { nodeByteStream } from "./node-byte-stream.testutil";

const servers: Server[] = [];
afterEach(() => {
  for (const s of servers.splice(0)) {
    s.closeAllConnections();
    s.close();
  }
});

async function daemon(validToken: string) {
  const http = createServer();
  servers.push(http);
  const wss = new WebSocketServer({ noServer: true });
  const seenTokens: string[] = [];
  http.on("upgrade", (req, socket, head) => {
    const auth = req.headers.authorization ?? "";
    seenTokens.push(auth);
    if (auth !== `Bearer ${validToken}`) {
      socket.end("HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n");
      return;
    }
    wss.handleUpgrade(req, socket, head, (ws) => {
      ws.on("message", (data) => {
        if (data.toString() === "revoke") ws.close(4003, "token revoked");
        else ws.send(`echo:${data.toString()}`);
      });
    });
  });
  const port = await new Promise<number>((resolve) =>
    http.listen(0, "127.0.0.1", () => resolve((http.address() as { port: number }).port)),
  );
  return { port, seenTokens };
}

function deps(port: number, stored: string | null, issued: string) {
  const calls = { issue: 0, forget: 0, opens: 0 };
  let token = stored;
  const d: EtTransportDeps = {
    openStream: async () => {
      calls.opens++;
      const socket = connect(port, "127.0.0.1");
      await new Promise((resolve) => socket.once("connect", resolve));
      return nodeByteStream(socket);
    },
    loadToken: async () => token,
    issueToken: async () => {
      calls.issue++;
      token = issued;
      return issued;
    },
    forgetToken: async () => {
      calls.forget++;
      token = null;
    },
  };
  return { d, calls, currentToken: () => token };
}

function drive(factory: ReturnType<typeof createEtTransportFactory>) {
  const transport = factory({
    url: "ws://127.0.0.1:7767/ws",
    headers: { Authorization: "Bearer ignored" },
  });
  const events: unknown[] = [];
  let notify: (() => void) | null = null;
  const push = (e: unknown) => {
    events.push(e);
    notify?.();
  };
  transport.onOpen(() => push("open"));
  transport.onMessage((data) => push(data));
  transport.onClose((e) => push({ close: e }));
  const waitFor = async (n: number) => {
    while (events.length < n) await new Promise<void>((resolve) => (notify = resolve));
  };
  return { transport, events, waitFor };
}

describe("createEtTransportFactory", () => {
  it("issues a token when none is stored and carries it as a Bearer header", async () => {
    const server = await daemon("good");
    const { d, calls } = deps(server.port, null, "good");
    const t = drive(createEtTransportFactory(d));
    await t.waitFor(1);
    expect(t.events[0]).toBe("open");
    await t.transport.send("hi");
    await t.waitFor(2);
    expect(t.events[1]).toBe("echo:hi");
    expect(calls.issue).toBe(1);
    expect(server.seenTokens).toEqual(["Bearer good"]);
    t.transport.close(1000);
  });

  it("re-issues once on a 401 with a stored token, on a new tunnel", async () => {
    const server = await daemon("fresh");
    const { d, calls } = deps(server.port, "stale", "fresh");
    const t = drive(createEtTransportFactory(d));
    await t.waitFor(1);
    expect(t.events[0]).toBe("open");
    expect(calls).toMatchObject({ issue: 1, opens: 2 });
    expect(server.seenTokens).toEqual(["Bearer stale", "Bearer fresh"]);
    t.transport.close();
  });

  it("closes as revoked when a fresh token is rejected", async () => {
    const server = await daemon("other");
    const { d, calls } = deps(server.port, null, "fresh");
    const t = drive(createEtTransportFactory(d));
    await t.waitFor(1);
    expect(t.events[0]).toMatchObject({ close: { code: 4003 } });
    expect(calls.issue).toBe(1);
  });

  it("forgets the token when the daemon revokes it", async () => {
    const server = await daemon("good");
    const { d, calls, currentToken } = deps(server.port, "good", "unused");
    const t = drive(createEtTransportFactory(d));
    await t.waitFor(1);
    await t.transport.send("revoke");
    await t.waitFor(2);
    expect(t.events[1]).toMatchObject({ close: { code: 4003 } });
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(calls.forget).toBe(1);
    expect(currentToken()).toBeNull();
  });

  it("reports a close requested before the tunnel opens once", async () => {
    const server = await daemon("good");
    const { d } = deps(server.port, "good", "good");
    const t = drive(createEtTransportFactory(d));
    t.transport.close(1000, "connect timeout");
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(t.events).toEqual([{ close: { code: 1000, reason: "connect timeout" } }]);
  });
});

it("keeps paired LAN identities stable through direct host normalization", async () => {
  const { lanService } = await import("../lan-address");
  const { normalizeDirectEndpoint } = await import("@/types/host-connection");
  const name = "macbook-" + "b".repeat(32);
  const endpoint = name + ".paseo.invalid:443";
  expect(lanService(normalizeDirectEndpoint(endpoint))).toBe(name);
  expect(lanService(endpoint + ".example.com")).toBeNull();
  expect(lanService("mac.paseo.invalid:443")).toBeNull();
  expect(lanService("mac.local:7767")).toBeNull();
});

it("only saves the LAN token to Keychain after the phone confirms the matching code", async () => {
  const pin = "a".repeat(32);
  const name = "studio-" + pin;
  const token = "psk_" + "b".repeat(48);
  const bridge = {
    browseLan: async () => [name, "bogus"],
    openLan: async () => ({ id: 1, code: "1234ABCD" }),
    secretSet: vi.fn(),
    close: vi.fn(),
    read: async () => new TextEncoder().encode(token + "\n"),
    write: vi.fn(),
  };
  vi.doMock("../adapter-build", () => ({ isRustDaemonAdapterBuild: true }));
  vi.doMock("expo-modules-core", () => ({ requireOptionalNativeModule: () => bridge }));
  try {
    const { nearbyMacs, pairMac } = await import("../lan");
    expect(await nearbyMacs()).toEqual([name]);
    const display = vi.fn();
    await expect(pairMac(name, display, async () => false)).rejects.toThrow("cancelled");
    expect(bridge.secretSet).not.toHaveBeenCalled();
    expect(display).toHaveBeenCalledWith("1234ABCD");
    expect(await pairMac(name, display, async (code) => code === "1234ABCD")).toBe(
      name + ".paseo.invalid:443",
    );
    expect(bridge.secretSet).toHaveBeenCalledWith("lan." + pin, token);
    expect(bridge.close).toHaveBeenCalledTimes(2);
  } finally {
    vi.doUnmock("expo-modules-core");
    vi.doUnmock("../adapter-build");
  }
});

it("does not retry native LAN admission failures through the legacy gateway", async () => {
  const name = "studio-" + "c".repeat(32);
  const bridge = {
    browseLan: vi.fn(),
    openLan: vi.fn(),
    openPairedLan: vi.fn(),
    openAuthenticatedLan: vi.fn().mockRejectedValue(new Error("LAN admission refused")),
    secretGet: vi.fn().mockResolvedValue("psk_" + "d".repeat(48)),
  };
  vi.resetModules();
  vi.doMock("../adapter-build", () => ({ isRustDaemonAdapterBuild: true }));
  vi.doMock("expo-modules-core", () => ({ requireOptionalNativeModule: () => bridge }));
  try {
    const { lanClientConfig } = await import("../lan");
    const config = lanClientConfig(name + ".paseo.invalid:443");
    if (!config) throw new Error("LAN transport missing");
    const t = drive(config.transportFactory);
    await t.waitFor(1);
    expect(t.events[0]).toHaveProperty("close");
    expect(bridge.openAuthenticatedLan).toHaveBeenCalledWith(name);
    expect(bridge.openPairedLan).not.toHaveBeenCalled();
    expect(bridge.openLan).not.toHaveBeenCalled();
  } finally {
    vi.doUnmock("expo-modules-core");
    vi.doUnmock("../adapter-build");
    vi.resetModules();
  }
});
