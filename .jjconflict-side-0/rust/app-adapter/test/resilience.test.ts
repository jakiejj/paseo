// Subscriptions and calls across a closed connection, an auth failure and
// reconnect attempts; and where the token travels. Reopening a closed topic is
// the app subscription store's (packages/app/src/subscriptions/store.ts).

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Connection } from "../src/connection";
import type { DaemonTransport, DaemonTransportFactory } from "../src/transport-types";
import {
  createWebSocketTransportFactory,
  defaultWebSocketFactory,
} from "../src/websocket-transport";
import { FakeDaemon, until } from "./fake-server";

let daemon: FakeDaemon;
const conns: Connection[] = [];

function connection(transportFactory?: DaemonTransportFactory): Connection {
  const c = new Connection({
    url: daemon.url,
    token: daemon.token,
    transportFactory: transportFactory ?? createWebSocketTransportFactory(defaultWebSocketFactory),
    reconnect: { baseDelayMs: 10, maxDelayMs: 20 },
    liveness: false,
  });
  conns.push(c);
  return c;
}

/** A socket that never opens and closes on the next tick, as a refused connect does. */
function refusedTransport(): DaemonTransport {
  let onClose: ((e?: unknown) => void) | null = null;
  setTimeout(() => onClose?.({ code: 1006, reason: "refused" }), 1);
  return {
    send: () => {},
    close: () => {},
    onOpen: () => () => {},
    onMessage: () => () => {},
    onError: () => () => {},
    onClose: (h) => {
      onClose = h;
      return () => {
        onClose = null;
      };
    },
  };
}

async function settlesWithin<T>(
  p: Promise<T>,
  ms: number,
): Promise<"resolved" | "rejected" | "pending"> {
  return Promise.race([
    p.then(
      () => "resolved" as const,
      () => "rejected" as const,
    ),
    new Promise<"pending">((r) => setTimeout(() => r("pending"), ms)),
  ]);
}

beforeEach(async () => {
  daemon = new FakeDaemon();
  await daemon.start();
  daemon.methods.set("host.info", () => ({
    id: "host-a",
    name: "laptop",
    version: "0.0.0-test",
    protocol: 1,
    capabilities: [],
  }));
});

afterEach(async () => {
  vi.unstubAllGlobals();
  for (const c of conns.splice(0)) c.close();
  await daemon.stop();
});

/** A subscription that records whether the connection closed or stalled it. */
function watched(conn: Connection, topic: string) {
  const seen = { closed: false, stalled: null as Error | null };
  conn.subscribe(
    topic,
    {},
    {
      snapshot: () => {},
      delta: () => {},
      closed: () => {
        seen.closed = true;
      },
      stalled: (error) => {
        seen.stalled = error;
      },
    },
  );
  return seen;
}

describe("client close", () => {
  it("closes a held subscription when the connection closes, and a subscribe after it", async () => {
    // Unreachable daemon: the snapshot never comes while it retries.
    const conn = connection(() => refusedTransport());
    const held = watched(conn, "agents");
    conn.close();
    expect(held.closed).toBe(true);
    const after = watched(conn, "agents");
    await until(() => after.closed);
  });
});

describe("no reconnect coming", () => {
  function rejectedToken(): Connection {
    const c = new Connection({
      url: daemon.url,
      token: "wrong",
      transportFactory: createWebSocketTransportFactory(defaultWebSocketFactory),
      reconnect: { baseDelayMs: 10, maxDelayMs: 20 },
      liveness: false,
    });
    conns.push(c);
    return c;
  }

  it("fails calls and snapshot waits at once with the auth error", async () => {
    const conn = rejectedToken();
    const held = watched(conn, "agents");
    await expect(conn.connect()).rejects.toThrow("Incorrect password");
    await until(() => held.stalled !== null);
    expect(held.stalled?.message).toContain("Incorrect password");
    const call = conn.call("host.info", {}, { timeoutMs: 5000 });
    expect(await settlesWithin(call, 300)).toBe("rejected");
    await expect(call).rejects.toThrow("Incorrect password");
    const after = watched(conn, "projects");
    await until(() => after.stalled !== null);
  });
});

describe("calls during reconnect", () => {
  it("keeps a call waiting through failed reconnect attempts", async () => {
    const real = createWebSocketTransportFactory(defaultWebSocketFactory);
    let refuse = 0;
    let attempts = 0;
    const conn = connection((o) => {
      attempts += 1;
      if (refuse > 0) {
        refuse -= 1;
        return refusedTransport();
      }
      return real(o);
    });
    await conn.connect();
    refuse = 3;
    const before = attempts;
    daemon.dropClients();
    await until(() => conn.getState().status !== "connected");
    const info = conn.call<{ id: string }>("host.info", {}, { timeoutMs: 5000 });
    await until(() => attempts >= before + 4, 3000);
    await expect(info).resolves.toMatchObject({ id: "host-a" });
  });

  it("honors an abort while waiting for the connection", async () => {
    const real = createWebSocketTransportFactory(defaultWebSocketFactory);
    let refuse = false;
    const conn = connection((o) => (refuse ? refusedTransport() : real(o)));
    await conn.connect();
    refuse = true;
    daemon.dropClients();
    await until(() => conn.getState().status !== "connected");
    const abort = new AbortController();
    const call = conn.call("host.info", {}, { timeoutMs: 60_000, signal: abort.signal });
    abort.abort(new Error("user cancelled"));
    expect(await settlesWithin(call, 300)).toBe("rejected");
    await expect(call).rejects.toThrow("user cancelled");
    refuse = false;
    await until(() => conn.getState().status === "connected");
    await new Promise((r) => setTimeout(r, 50));
    expect(daemon.received.filter((m) => m.call === "host.info")).toEqual([]);
  });
});

describe("token transport", () => {
  function captured(): {
    factory: DaemonTransportFactory;
    opened: { url: string; headers?: Record<string, string> }[];
  } {
    const opened: { url: string; headers?: Record<string, string> }[] = [];
    return {
      opened,
      factory: (o) => {
        opened.push({ url: o.url, headers: o.headers });
        return refusedTransport();
      },
    };
  }

  it("sends only the Authorization header on React Native", () => {
    vi.stubGlobal("navigator", { product: "ReactNative" });
    const { factory, opened } = captured();
    const conn = connection(factory);
    conn.connect().catch(() => undefined);
    expect(new URL(opened[0].url).searchParams.get("token")).toBeNull();
    expect(opened[0].headers?.Authorization).toBe(`Bearer ${daemon.token}`);
  });

  it("keeps ?token= for a browser WebSocket, which cannot set headers", () => {
    const { factory, opened } = captured();
    const conn = connection(factory);
    conn.connect().catch(() => undefined);
    expect(new URL(opened[0].url).searchParams.get("token")).toBe(daemon.token);
  });

  it("honors a transport factory that declares header auth", () => {
    const { factory, opened } = captured();
    const conn = connection(Object.assign(factory, { headerAuth: true }));
    conn.connect().catch(() => undefined);
    expect(new URL(opened[0].url).searchParams.get("token")).toBeNull();
    expect(opened[0].headers?.Authorization).toBe(`Bearer ${daemon.token}`);
  });
});
