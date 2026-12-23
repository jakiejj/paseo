import { buildRelayWebSocketUrl } from "@getpaseo/protocol/daemon-endpoints";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  encodeConnectionOffer,
  parseConnectionOfferFromUrl,
} from "@getpaseo/protocol/connection-offer";
import { DaemonClient } from "../src/daemon-client";
import type { DaemonTransport, WebSocketLike } from "../src/transport-types";
import { FakeDaemon, until } from "./fake-server";
import {
  createWebSocketTransportFactory,
  defaultWebSocketFactory,
  nativeWebSocketFactory,
} from "../src/websocket-transport";

const TOKEN = `psk_${"a".repeat(48)}`;
const relayUrl = buildRelayWebSocketUrl({
  endpoint: "relay.example.test:443",
  useTls: true,
  serverId: "hst_1",
  role: "client",
});

const clients: DaemonClient[] = [];
afterEach(async () => {
  vi.unstubAllGlobals();
  await Promise.all(clients.splice(0).map((c) => c.close()));
});

function dialRecorder() {
  const dials: unknown[] = [];
  const factory = (url: string, options?: unknown): WebSocketLike => {
    dials.push({ url, options });
    return { readyState: 0, send: (data) => void dials.push(data), close() {} };
  };
  return { dials, factory };
}

describe("relay URLs without the encrypted transport", () => {
  it.each([
    { name: "a token", config: { password: TOKEN } },
    { name: "an invite", config: { invite: "paseo_inv_secret" } },
    {
      name: "the app's e2ee config",
      config: { password: TOKEN, e2ee: { enabled: true, daemonPublicKeyB64: "key" } },
    },
  ])("never opens a socket with $name", async ({ config }) => {
    const { dials, factory } = dialRecorder();
    const c = new DaemonClient({
      url: relayUrl,
      clientId: "test",
      webSocketFactory: factory,
      connectTimeoutMs: 50,
      reconnect: { enabled: false },
      ...config,
    });
    clients.push(c);
    await expect(c.connect()).rejects.toThrow("encrypted transport");
    expect(dials).toEqual([]);
  });

  it("refuses e2ee against any URL, since this client cannot provide it", async () => {
    const { dials, factory } = dialRecorder();
    const c = new DaemonClient({
      url: "wss://relay.example.test/ws",
      clientId: "test",
      password: TOKEN,
      webSocketFactory: factory,
      connectTimeoutMs: 50,
      reconnect: { enabled: false },
      e2ee: { enabled: true, daemonPublicKeyB64: "key" },
    });
    clients.push(c);
    await expect(c.connect()).rejects.toThrow("encrypted transport");
    expect(dials).toEqual([]);
  });

  it("refuses a relay URL in the plain WebSocket transport", () => {
    const { dials, factory } = dialRecorder();
    expect(() => createWebSocketTransportFactory(factory)({ url: relayUrl })).toThrow(
      "encrypted transport",
    );
    expect(dials).toEqual([]);
  });

  it.each([
    ["browser", defaultWebSocketFactory],
    ["native", nativeWebSocketFactory],
  ])("lets the %s socket carry routing to a relay and nothing else", (_name, factory) => {
    const opened: string[] = [];
    vi.stubGlobal(
      "WebSocket",
      vi.fn(function open(url: string) {
        opened.push(url);
      }),
    );
    expect(() => factory(`${relayUrl}&token=${TOKEN}`)).toThrow("routing only");
    expect(() => factory(relayUrl.replace("wss://", `wss://user:${TOKEN}@`))).toThrow(
      "routing only",
    );
    expect(() => factory(relayUrl, { headers: { Authorization: `Bearer ${TOKEN}` } })).toThrow(
      "routing only",
    );
    expect(() => factory(relayUrl, { protocols: [TOKEN] })).toThrow("routing only");
    expect(opened).toEqual([]);
    factory(relayUrl);
    expect(opened).toEqual([relayUrl]);
    const ipv6 = relayUrl
      .replace("relay.example.test:443", "[fd00::1]:8443")
      .replace("relay.example.test", "[fd00::1]:8443");
    factory(ipv6, { headers: { Host: "[fd00::1]:8443", Origin: "https://[fd00::1]:8443" } });
    expect(() => factory(ipv6, { headers: { Host: TOKEN } })).toThrow("routing only");
  });
});

/** What the app's encrypted transport looks like to this client: a marked factory over any socket. */
function relayedFactory(daemon: FakeDaemon) {
  const requests: { url: string; headers?: Record<string, string> }[] = [];
  const closes: ((event: { code: number; reason: string }) => void)[] = [];
  const direct = createWebSocketTransportFactory(defaultWebSocketFactory);
  const factory = Object.assign(
    (options: { url: string; headers?: Record<string, string> }): DaemonTransport => {
      requests.push(options);
      const token = options.headers?.Authorization?.slice("Bearer ".length) ?? "";
      const inner = direct({ url: `${daemon.url}?token=${token}` });
      return {
        ...inner,
        onClose: (handler) => {
          closes.push(handler);
          return inner.onClose(handler);
        },
      };
    },
    { relayed: true },
  );
  return { factory, requests, closes };
}

describe("a connection through the encrypted transport", () => {
  const daemons: FakeDaemon[] = [];
  afterEach(async () => {
    await Promise.all(daemons.splice(0).map((d) => d.stop()));
  });

  async function connected(capabilities: string[] = []) {
    const daemon = new FakeDaemon();
    daemons.push(daemon);
    await daemon.start();
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities,
    }));
    const relay = relayedFactory(daemon);
    const c = new DaemonClient({
      url: "ws://127.0.0.1/ws",
      clientId: "test",
      password: daemon.token,
      transportFactory: relay.factory,
      reconnect: { baseDelayMs: 5, maxDelayMs: 5 },
    });
    clients.push(c);
    await c.connect();
    return { daemon, c, relay };
  }

  it("keeps the token out of the URL and reports the protected floor", async () => {
    const { daemon, c, relay } = await connected();
    expect(relay.requests).toEqual([
      { url: "ws://127.0.0.1/ws", headers: { Authorization: `Bearer ${daemon.token}` } },
    ]);
    expect(c.relaySecurityFloor).toBe("protected");
    const hello = daemon.received.find((m) => m.hello)?.hello as { codecs: string[] };
    expect(hello.codecs.length).toBeGreaterThan(0);
  });

  it("stops reconnecting when endpoint security fails, and tries again when asked", async () => {
    const { c, relay } = await connected();
    relay.closes[0]({ code: 4002, reason: "daemon key mismatch" });
    await new Promise((resolve) => setTimeout(resolve, 40));
    expect(relay.requests).toHaveLength(1);
    expect(c.lastError).toBe("daemon key mismatch");
    expect(c.authFailureReason).toBeNull();
    c.ensureConnected();
    await until(() => c.isConnected);
    expect(relay.requests).toHaveLength(2);
  });

  it("offers the relay to the app: status, switch, and a pairing link without its login", async () => {
    const { daemon, c } = await connected(["relay"]);
    expect(c.getLastServerInfoMessage()?.features).toMatchObject({
      relay: true,
      relayConfig: true,
    });
    let enabled = false;
    const status = () => ({ enabled, endpoint: "relay.example.test:443", state: "connected" });
    daemon.methods.set("relay.status.get", status);
    daemon.methods.set("relay.enabled.set", (p) => {
      enabled = p.enabled === true;
      return status();
    });
    const offer = {
      v: 2 as const,
      serverId: "host-a",
      daemonPublicKeyB64: "key",
      relay: { endpoint: "relay.example.test:443", useTls: true },
      minimumSecurityMode: "protected" as const,
      runtime: "rs",
    };
    daemon.methods.set("relay.offer.create", () => ({
      url: `paseo-rs://pair#offer=${encodeConnectionOffer({ ...offer, invite: "paseo_inv_1" })}`,
      expiresAt: 1,
    }));
    expect(await c.getDaemonPairingOffer()).toMatchObject({ relayEnabled: false, url: "" });
    expect(await c.setRelayEnabled(true)).toMatchObject({ enabled: true });
    const { url, relayEnabled } = await c.getDaemonPairingOffer();
    expect(relayEnabled).toBe(true);
    expect(url.startsWith("paseo-rs://pair#offer=")).toBe(true);
    expect(parseConnectionOfferFromUrl(url)).toEqual(offer);
  });
});
