import { type Server, createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { exportPublicKey, generateKeyPair } from "@getpaseo/relay/e2ee";
import type { WebSocketFactory } from "@getpaseo/client/internal/daemon-client-transport-types";
import { afterEach, describe, expect, it } from "vitest";
import { WebSocket, WebSocketServer } from "ws";
import { type FakeRelay, startFakeRelay } from "./fake-relay.testutil";
import { createRelayTransportFactory } from "./relay-transport";

const TOKEN = "psk_relay-test-token";
const cleanups: (() => void)[] = [];
afterEach(() => {
  for (const cleanup of cleanups.splice(0)) cleanup();
});

const webSocketFactory = ((url: string) => new WebSocket(url)) as unknown as WebSocketFactory;

/** The daemon's `/ws`: 401 without the token, then an echo with a few commands. */
async function startDaemon(options?: { answerUpgrade?: boolean }) {
  const http: Server = createServer();
  const wss = new WebSocketServer({ noServer: true });
  const upgrades: { url?: string; host?: string; authorization?: string; origin?: string }[] = [];
  http.on("upgrade", (req, socket, head) => {
    const { host, authorization, origin } = req.headers;
    upgrades.push({ url: req.url, host, authorization, origin });
    if (options?.answerUpgrade === false) return;
    if (authorization !== `Bearer ${TOKEN}`) {
      socket.end("HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n");
      return;
    }
    wss.handleUpgrade(req, socket, head, (ws) => {
      ws.on("message", (data: Buffer, isBinary) => {
        if (!isBinary && data.toString() === "revoke") ws.close(4003, "token revoked");
        else ws.send(data, { binary: isBinary });
      });
    });
  });
  const port = await new Promise<number>((resolve) =>
    http.listen(0, "127.0.0.1", () => resolve((http.address() as AddressInfo).port)),
  );
  cleanups.push(() => {
    http.closeAllConnections();
    http.close();
  });
  return { port, upgrades };
}

function drive(relay: FakeRelay, overrides?: { key?: string; token?: string }) {
  const transport = createRelayTransportFactory({
    route: { endpoint: relay.endpoint, useTls: false, serverId: "hst_test" },
    daemonPublicKeyB64: overrides?.key ?? relay.daemonPublicKeyB64,
    webSocketFactory,
  })({
    // A query token would be the mistake this transport must not pass on.
    url: `ws://127.0.0.1/ws?token=${TOKEN}`,
    headers: { Authorization: `Bearer ${overrides?.token ?? TOKEN}`, Origin: "http://localhost" },
  });
  const events: unknown[] = [];
  transport.onOpen(() => void events.push("open"));
  transport.onMessage((data) => void events.push(data));
  transport.onClose((event) => void events.push({ close: event }));
  return { transport, events };
}

async function until(done: () => boolean): Promise<void> {
  await expect.poll(done, { timeout: 5_000, interval: 5 }).toBe(true);
}

async function start(options?: {
  recordBytes?: number;
  answerUpgrade?: boolean;
  daemonOnline?: boolean;
}) {
  const daemon = await startDaemon(options);
  const relay = await startFakeRelay({ daemonPort: daemon.port, ...options });
  cleanups.push(() => relay.close());
  return { daemon, relay };
}

describe("createRelayTransportFactory", () => {
  it("runs the daemon's WebSocket inside the pipe and shows the relay routing only", async () => {
    const { daemon, relay } = await start();
    const { transport, events } = drive(relay);
    await until(() => events.length === 1);
    await transport.send("secret prompt");
    await until(() => events.length === 2);
    expect(events).toEqual(["open", "secret prompt"]);
    expect(daemon.upgrades).toEqual([
      { url: "/ws", host: "127.0.0.1", authorization: `Bearer ${TOKEN}`, origin: undefined },
    ]);

    expect(relay.seen).toHaveLength(1);
    const url = new URL(relay.seen[0].url, "ws://relay");
    expect(Object.fromEntries(url.searchParams)).toMatchObject({
      role: "client",
      serverId: "hst_test",
    });
    expect(relay.seen[0].headers.authorization).toBeUndefined();
    const visible = JSON.stringify(relay.seen) + Buffer.concat(relay.frames).toString("latin1");
    for (const secret of [TOKEN, "Bearer", "secret prompt", "GET /ws"]) {
      expect(visible).not.toContain(secret);
    }
    transport.close();
    await until(() => relay.sockets[0].readyState === WebSocket.CLOSED);
  });

  it("joins one-byte records and splits large messages", async () => {
    const small = await start({ recordBytes: 1 });
    const first = drive(small.relay);
    await until(() => first.events.length === 1);
    await first.transport.send("héllo");
    await until(() => first.events.length === 2);
    expect(first.events[1]).toBe("héllo");

    const large = await start();
    const second = drive(large.relay);
    await until(() => second.events.length === 1);
    const payload = new Uint8Array(3_000_000).map((_, index) => index % 251);
    await second.transport.send(payload);
    await until(() => second.events.length === 2);
    expect(Buffer.from(second.events[1] as Uint8Array).equals(Buffer.from(payload))).toBe(true);
  });

  it("reports a rejected token and a revoked one as a direct connection does", async () => {
    const { relay } = await start();
    const rejected = drive(relay, { token: "wrong" });
    await until(() => rejected.events.length === 1);
    expect(rejected.events[0]).toMatchObject({ close: { code: 4003 } });

    const revoked = drive(relay);
    await until(() => revoked.events.length === 1);
    await revoked.transport.send("revoke");
    await until(() => revoked.events.length === 2);
    expect(revoked.events[1]).toEqual({ close: { code: 4003, reason: "token revoked" } });
  });

  it("closes with 4002 when the records do not verify, and sends no token to a wrong key", async () => {
    const { daemon, relay } = await start();
    const wrongKey = drive(relay, { key: exportPublicKey(generateKeyPair().publicKey) });
    await until(() => wrongKey.events.length === 1);
    expect(wrongKey.events[0]).toHaveProperty("close");
    expect(daemon.upgrades).toEqual([]);

    const tampered = drive(relay);
    await until(() => tampered.events.length === 1);
    relay.sockets.at(-1)?.send(Buffer.alloc(64, 7));
    await until(() => tampered.events.length === 2);
    expect(tampered.events[1]).toMatchObject({ close: { code: 4002 } });
  });

  it("closes with 4002 on a text record", async () => {
    const { relay } = await start();
    const { events } = drive(relay);
    await until(() => events.length === 1);
    await relay.channels[0].send("text");
    await until(() => events.length === 2);
    expect(events[1]).toMatchObject({ close: { code: 4002 } });
  });

  it("treats every close the relay picks as retryable", async () => {
    const { relay } = await start();
    for (const code of [1001, 4002, 4003]) {
      const { events } = drive(relay);
      await until(() => events.length === 1);
      relay.sockets.at(-1)?.close(code, "relay says so");
      await until(() => events.length === 2);
      expect(events[1]).toMatchObject({ close: { code: 1006 } });
    }
  });

  it("cancels at each connecting stage and leaves no socket", async () => {
    const dialing = await start();
    const first = drive(dialing.relay);
    first.transport.close(1000, "gone");
    expect(first.events).toEqual([{ close: { code: 1000, reason: "gone" } }]);

    const handshaking = await start({ daemonOnline: false });
    const second = drive(handshaking.relay);
    await until(() => handshaking.relay.frames.length > 0);
    second.transport.close();
    await until(() => handshaking.relay.sockets[0].readyState === WebSocket.CLOSED);
    expect(second.events).toHaveLength(1);

    const upgrading = await start({ answerUpgrade: false });
    const third = drive(upgrading.relay);
    await until(() => upgrading.daemon.upgrades.length === 1);
    third.transport.close();
    await until(() => upgrading.relay.sockets[0].readyState === WebSocket.CLOSED);
    expect(third.events).toHaveLength(1);
  });

  it("marks itself for the Rust adapter", async () => {
    const { relay } = await start();
    const factory = createRelayTransportFactory({
      route: { endpoint: relay.endpoint, useTls: false, serverId: "hst_test" },
      daemonPublicKeyB64: relay.daemonPublicKeyB64,
      webSocketFactory,
    });
    expect(factory.relayed).toBe(true);
    expect(factory.headerAuth).toBe(true);
  });
});
