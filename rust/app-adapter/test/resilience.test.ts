// Subscriptions and calls across a closed connection, an auth failure and
// reconnect attempts; and where the token travels. Reopening a closed topic is
// the app subscription store's (packages/app/src/subscriptions/store.ts).

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { z } from "zod";
import { SubscriptionStore } from "../../../packages/app/src/subscriptions/store";
import { collectionTopic } from "../../../packages/app/src/subscriptions/collection";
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

describe("subscription delta ordering", () => {
  it("keeps the shared view through resume and never resurrects a deleted item on late delivery", async () => {
    const item = { id: "a1", name: "first" };
    let snapshot = [item];
    daemon.topics.set("agents", { snapshot: () => snapshot });
    const conn = connection();
    await conn.connect();
    const store = new SubscriptionStore();
    const topic = collectionTopic("agents", z.object({ id: z.string(), name: z.string() }));
    store.setSource("host", {
      subscribe: (name, params, handlers) => conn.subscribe(name, params, handlers),
      call: () => Promise.resolve(null),
    });
    const read = () => store.read("host", topic, {});
    const changes: string[] = [];
    const stop = store.subscribe(() => {
      const state = read();
      if (state.status !== "loading")
        changes.push(state.status + ":" + (state.value.get("a1")?.name ?? "empty"));
    });
    const release = store.acquire("host", topic, {});
    expect(read().status).toBe("loading");
    await store.whenLive("host", topic, {});
    daemon.dropClients();
    await until(() => changes.includes("stale:first"));
    daemon.publish("agents", {}, { op: "upsert", item: { ...item, name: "new" } });
    await until(() => changes.includes("live:new"));
    expect(daemon.received.some((m) => m.sub === "agents" && m.from === 0)).toBe(true);
    const after = changes.length;
    // Other topics advance the global log too. The next seq need not be consecutive.
    snapshot = [];
    daemon.publishAt("agents", {}, 7, { op: "remove", id: "a1" });
    daemon.publishAt("agents", {}, 7, { op: "upsert", item });
    daemon.publishAt("agents", {}, 6, { op: "upsert", item });
    await until(() => changes.length >= after + 2);
    expect(changes.slice(after)).toEqual(["live:empty", "live:empty"]);
    expect(daemon.received.findLast((m) => m.sub === "agents")?.from).toBeUndefined();
    stop();

    // Once the host refuses reconnection, reads awaiting the next snapshot must settle.
    const waiting = new Promise<void>((resolve, reject) => {
      const unsubscribe = store.subscribe(() => {
        if (read().status !== "stale") return;
        unsubscribe();
        store.whenLive("host", topic, {}).then(resolve, reject);
      });
    });
    conn.setReconnect(false);
    daemon.dropClients();
    await expect(waiting).rejects.toBeInstanceOf(Error);
    expect(read()).toMatchObject({ status: "stale", error: expect.any(Error) });
    release();
    await until(() => daemon.subscribers("agents") === 0);
  });

  it("takes a lower fresh snapshot seq as the new baseline after a reset", async () => {
    daemon.topics.set("agents", { snapshot: () => [{ id: "a1" }] });
    const conn = connection();
    await conn.connect();
    const deltas: unknown[] = [];
    const sub = conn.subscribe(
      "agents",
      {},
      { snapshot: () => {}, delta: (delta) => deltas.push(delta) },
      { from: 5 },
    );
    await until(() => daemon.subscribers("agents") === 1);

    const delta = { op: "upsert", item: { id: "a2" } };
    daemon.publish("agents", {}, delta);
    await until(() => deltas.length === 1);
    expect(deltas).toEqual([delta]);
    sub.close();
  });

  it("drops duplicate and delayed change-log deltas without regressing the resume cursor", async () => {
    daemon.topics.set("agents", { snapshot: () => [{ id: "a1" }] });
    const conn = connection();
    await conn.connect();
    const deltas: unknown[] = [];
    let snapshots = 0;
    const sub = conn.subscribe(
      "agents",
      {},
      { snapshot: () => (snapshots += 1), delta: (delta) => deltas.push(delta) },
    );
    await until(() => daemon.subscribers("agents") === 1);

    const first = { op: "upsert", item: { id: "a2" } };
    daemon.publish("agents", {}, first);
    await until(() => deltas.length === 1);
    daemon.publishAt("agents", {}, 1, { op: "remove", id: "a2" });
    daemon.publishAt("agents", {}, 0, { op: "remove", id: "a1" });
    await until(() => snapshots === 2);
    expect(deltas).toEqual([first]);

    daemon.dropClients();
    await until(() => conn.getState().status !== "connected");
    daemon.publish("agents", {}, { op: "upsert", item: { id: "a3" } }, { skipSend: true });
    await until(() => conn.getState().status === "connected");
    await until(() => deltas.length === 2);
    const subscribeMessages = daemon.received.filter(
      (message) => message.sub === "agents" && message.from !== undefined,
    );
    expect(subscribeMessages.at(-1)?.from).toBe(1);
    expect(deltas[1]).toMatchObject({ op: "upsert", item: { id: "a3" } });
    sub.close();
  });

  it("keeps repeated and gapped timeline seq values because timeline resumes by revision", async () => {
    daemon.topics.set("agent.timeline", { snapshot: () => [] });
    const conn = connection();
    await conn.connect();
    const deltas: unknown[] = [];
    const sub = conn.subscribe(
      "agent.timeline",
      { id: "a1" },
      { snapshot: () => {}, delta: (delta) => deltas.push(delta) },
      { resume: false },
    );
    await until(() => daemon.subscribers("agent.timeline") === 1);

    const first = { op: "upsert", item: { id: "item-1", rev: 1 } };
    const second = { op: "upsert", item: { id: "item-2", rev: 2 } };
    daemon.publishAt("agent.timeline", { id: "a1" }, 5, first);
    daemon.publishAt("agent.timeline", { id: "a1" }, 3, second);
    await until(() => deltas.length === 2);

    expect(deltas).toEqual([first, second]);
    sub.close();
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
