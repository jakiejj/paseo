// Subscriptions, timelines and calls that must survive closed topics, failed
// opens and reconnect attempts; and where the token travels.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Connection } from "../src/connection";
import { DaemonClient } from "../src/daemon-client";
import { Collection } from "../src/mirror";
import { IDLE_EVICT_MS, TimelineProjector } from "../src/timeline";
import type { DaemonTransport, DaemonTransportFactory } from "../src/transport-types";
import {
  createWebSocketTransportFactory,
  defaultWebSocketFactory,
} from "../src/websocket-transport";
import type { Attention, Project, TimelineItem, Workspace } from "../src/wire";
import { FakeCollection, FakeDaemon, FakeError, type Json, until } from "./fake-server";

const project: Project = { id: "p1", path: "/repo", name: "repo", git: true, created_at: 1 };
const workspace: Workspace = {
  id: "w1",
  project_id: "p1",
  kind: "main",
  path: "/repo",
  title: "repo",
  branch: "main",
  archived: false,
  created_by_daemon: false,
  created_at: 1,
};

let daemon: FakeDaemon;
let attention: FakeCollection<Attention>;
const clients: DaemonClient[] = [];
const conns: Connection[] = [];

function client(): DaemonClient {
  const c = new DaemonClient({
    url: daemon.url,
    clientId: "test",
    password: daemon.token,
    reconnect: { baseDelayMs: 10, maxDelayMs: 20 },
  });
  clients.push(c);
  return c;
}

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

function subs(topic: string): Json[] {
  return daemon.received.filter((m) => m.sub === topic);
}

function timelineItem(id: string, text: string, rev?: number): TimelineItem {
  return {
    id,
    agent_id: "a1",
    index: 0,
    kind: "assistant_message",
    data: { text },
    done: false,
    created_at: 5,
    ...(rev !== undefined ? { rev } : {}),
  };
}

function never<T>(): Promise<T> {
  return new Promise<T>(() => {});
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
  daemon.methods.set("workspace.list", () => [workspace]);
  daemon.methods.set("project.list", () => [project]);
  daemon.methods.set("agent.permissions", () => []);
  new FakeCollection<Project>(daemon, "projects").upsert(project, { skipSend: true });
  new FakeCollection<Workspace>(daemon, "workspaces").upsert(workspace, { skipSend: true });
  attention = new FakeCollection<Attention>(daemon, "attention");
  serve("agents");
  serve("terminals");
  serve("workspace.setups");
});

/** Serves a topic the daemon answers but the test never writes to. */
function serve<T extends { id: string }>(topic: string, params?: Json): FakeCollection<T> {
  return new FakeCollection<T>(daemon, topic, params);
}

afterEach(async () => {
  vi.unstubAllGlobals();
  for (const c of clients.splice(0)) await c.close();
  for (const c of conns.splice(0)) c.close();
  await daemon.stop();
});

describe("collections", () => {
  it("resubscribes a topic the daemon closed while observers still hold it", async () => {
    const c = client();
    await c.connect();
    const seen: { path: string }[][] = [];
    const off = c.observeUntrustedProjects((p) => seen.push(p));
    await until(() => subs("attention").length === 1);
    daemon.close("attention", {}, "unavailable", "peer gone");
    await until(() => subs("attention").length === 2);
    attention.upsert({
      id: "x1",
      kind: "project_untrusted",
      target: "/repo",
      workspace_id: "w1",
      title: "t",
      created_at: 1,
    } as Attention);
    const hasRepo = (p: { path: string }[]) => p.some((e) => e.path === "/repo");
    await until(() => seen.some(hasRepo));
    off();
  });

  it("rejects first-sync waits when the last holder releases before the snapshot", async () => {
    // The daemon is unreachable, so the snapshot cannot come.
    const conn = connection(() => refusedTransport());
    const slow = new Collection(conn, "attention");
    const release = slow.acquire();
    const synced = slow.whenSynced();
    release();
    expect(await settlesWithin(synced, 500)).toBe("rejected");
  });
});

describe("agent timeline", () => {
  it("resumes after a reconnect with since_rev = the largest rev applied, never `from`", async () => {
    daemon.methods.set("agent.timeline.page", () => ({
      items: [timelineItem("m0", "hi", 2)],
      has_more: false,
    }));
    serve<TimelineItem>("agent.timeline", { id: "a1", since_rev: 2 });
    const c = client();
    await c.connect();
    const texts: string[] = [];
    c.on("agent_stream", (m) => {
      const event = (m as unknown as { payload: { event: { type: string; item?: Json } } }).payload
        .event;
      if (event.type === "timeline") texts.push(String(event.item?.text));
    });
    const sub = c.observeTimeline(["a1"]);
    await sub.ready;
    expect(subs("agent.timeline").at(-1)?.params).toEqual({ id: "a1", since_rev: 2 });
    daemon.publish(
      "agent.timeline",
      { id: "a1", since_rev: 2 },
      { op: "upsert", item: timelineItem("m1", "a", 9) },
    );
    await until(() => texts.includes("a"));
    daemon.dropClients();
    await until(() => subs("agent.timeline").length >= 2, 3000);
    const resub = subs("agent.timeline").at(-1)!;
    expect(resub.params).toEqual({ id: "a1", since_rev: 9 });
    expect(resub.from).toBeUndefined();
    await sub.release();
  });

  it("reopens a held timeline after the daemon closes it", async () => {
    daemon.methods.set("agent.timeline.page", () => ({ items: [], has_more: false }));
    serve<TimelineItem>("agent.timeline", { id: "a1" });
    const c = client();
    await c.connect();
    const texts: string[] = [];
    c.on("agent_stream", (m) => {
      const event = (m as unknown as { payload: { event: { type: string; item?: Json } } }).payload
        .event;
      if (event.type === "timeline") texts.push(String(event.item?.text));
    });
    const sub = c.observeTimeline(["a1"]);
    await sub.ready;
    daemon.close("agent.timeline", { id: "a1" }, "unavailable", "restarting");
    await until(() => subs("agent.timeline").length === 2);
    await until(() => daemon.subscribers("agent.timeline") === 1);
    daemon.publish(
      "agent.timeline",
      { id: "a1" },
      { op: "upsert", item: timelineItem("m1", "back") },
    );
    await until(() => texts.includes("back"));
    await sub.release();
  });

  it("reopens a held timeline after its first page fails", async () => {
    let pageCalls = 0;
    daemon.methods.set("agent.timeline.page", () => {
      pageCalls += 1;
      if (pageCalls === 1) throw new FakeError("unavailable", "busy");
      return { items: [timelineItem("m0", "hello")], has_more: false };
    });
    serve<TimelineItem>("agent.timeline", { id: "a1" });
    const c = client();
    await c.connect();
    const sub = c.observeTimeline(["a1"]);
    await expect(sub.ready).rejects.toThrow("busy");
    await until(() => pageCalls === 2 && subs("agent.timeline").length === 1);
    const page = await c.fetchAgentTimeline("a1", { direction: "tail", limit: 50 });
    expect(page.entries.map((e) => (e.item as { text: string }).text)).toEqual(["hello"]);
    await sub.release();
  });

  it("does not graft a suffix of a rewritten text onto the old text", async () => {
    const timeline = new FakeCollection<TimelineItem>(daemon, "agent.timeline", { id: "a1" });
    timeline.upsert(timelineItem("m1", "hello world"), { skipSend: true });
    daemon.methods.set("agent.timeline.page", () => ({
      items: [...timeline.items.values()],
      has_more: false,
    }));
    const c = client();
    await c.connect();
    const texts: string[] = [];
    c.on("agent_stream", (m) => {
      const event = (m as unknown as { payload: { event: { type: string; item?: Json } } }).payload
        .event;
      if (event.type === "timeline") texts.push(String(event.item?.text));
    });
    const sub = c.observeTimeline(["a1"]);
    await sub.ready;
    timeline.upsert(timelineItem("m1", "goodbye cruel world"));
    timeline.upsert(timelineItem("m1", "goodbye cruel world!"));
    await until(() => texts.includes("!"));
    expect(texts).toEqual(["hello world", "!"]);
    const page = await c.fetchAgentTimeline("a1", { direction: "tail", limit: 50 });
    expect(page.entries.map((e) => (e.item as { text: string }).text)).toEqual([
      "goodbye cruel world!",
    ]);
    await sub.release();
  });

  it("re-stamps a cancelled turn's last tool call at turn_end so the live duration runs to the end", async () => {
    const timeline = new FakeCollection<TimelineItem>(daemon, "agent.timeline", { id: "a1" });
    daemon.methods.set("agent.timeline.page", () => ({ items: [], has_more: false }));
    const c = client();
    await c.connect();
    const rows: { type: string; callId?: string; seq?: number; at: number }[] = [];
    c.on("agent_stream", (m) => {
      const p = (m as unknown as { payload: { event: Json; seq?: number; timestamp: string } })
        .payload;
      const item = p.event.item as { type?: string; callId?: string } | undefined;
      rows.push({
        type: item?.type ?? String(p.event.type),
        callId: item?.callId,
        seq: p.seq,
        at: Date.parse(p.timestamp),
      });
    });
    const sub = c.observeTimeline(["a1"]);
    await sub.ready;
    const prompt = Date.parse("2026-01-01T00:00:06.874Z");
    const ended = Date.parse("2026-01-01T00:00:14.658Z");
    const base = { agent_id: "a1", done: true };
    timeline.upsert({
      ...base,
      id: "u1",
      index: 0,
      kind: "user_message",
      data: { text: "go" },
      created_at: prompt,
    });
    timeline.upsert({
      ...base,
      id: "t1",
      index: 1,
      kind: "tool_call",
      data: { tool_call_id: "call-1", title: "sleep 30", status: "in_progress" },
      done: false,
      created_at: prompt + 900,
    });
    timeline.upsert({
      ...base,
      id: "e1",
      index: 2,
      kind: "turn_end",
      data: { reason: "cancelled", cancelled_by: "phone" },
      created_at: ended,
    });
    const isCancel = (r: { type: string }) => r.type === "turn_canceled";
    await until(() => rows.some(isCancel));
    const calls = rows.filter((r) => r.callId === "call-1");
    expect(calls).toHaveLength(2);
    expect(calls[1].seq).toBeGreaterThan(calls[0].seq!);
    // The app's "Worked for" is the last stream item's time minus the prompt's: about 8s.
    expect(calls[1].at - prompt).toBe(ended - prompt);
    const page = await c.fetchAgentTimeline("a1", { direction: "tail", limit: 50 });
    expect(Date.parse(page.entries.at(-1)!.timestamp)).toBe(ended);
    await sub.release();
  });

  it("rejects first-sync waits on release and reports the projector idle later", async () => {
    vi.useFakeTimers();
    try {
      const idle: string[] = [];
      const conn = {
        call: () => never(),
        subscribe: () => ({ close: () => {} }),
        getState: () => ({ status: "connected" }),
        deadError: () => null,
      } as unknown as Connection;
      const projector = new TimelineProjector("a1", conn, undefined, () => "claude", {
        stream: () => {},
        permissionChanged: () => {},
        idle: (id) => idle.push(id),
      });
      const release = projector.acquire();
      const synced = projector.whenSynced();
      const outcome = synced.then(
        () => "resolved",
        () => "rejected",
      );
      release();
      expect(await outcome).toBe("rejected");
      await vi.advanceTimersByTimeAsync(IDLE_EVICT_MS - 1);
      expect(idle).toEqual([]);
      // Held again before the deadline: not idle.
      const again = projector.acquire();
      await vi.advanceTimersByTimeAsync(IDLE_EVICT_MS);
      expect(idle).toEqual([]);
      again();
      await vi.advanceTimersByTimeAsync(IDLE_EVICT_MS);
      expect(idle).toEqual(["a1"]);
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("client close", () => {
  it("settles a pending snapshot wait when the connection closes, and a subscribe after it", async () => {
    // Unreachable daemon: the snapshot never comes while it retries.
    const conn = connection(() => refusedTransport());
    const agents = new Collection(conn, "agents");
    const pending = agents.read((items) => items.size);
    conn.close();
    expect(await settlesWithin(pending, 300)).toBe("rejected");
    expect(
      await settlesWithin(
        agents.read((items) => items.size),
        300,
      ),
    ).toBe("rejected");
  });

  it("stops reopening a held timeline once the connection is closed", async () => {
    daemon.methods.set("agent.timeline.page", () => never());
    const conn = connection();
    await conn.connect();
    const projector = new TimelineProjector("a1", conn, undefined, () => "claude", {
      stream: () => {},
      permissionChanged: () => {},
    });
    const call = vi.spyOn(conn, "call");
    const release = projector.acquire();
    const pageCalled = (m: Json) => m.call === "agent.timeline.page";
    await until(() => daemon.received.some(pageCalled));
    conn.close();
    await new Promise((r) => setTimeout(r, 1000));
    expect(call).toHaveBeenCalledTimes(1);
    release();
  });

  it("clears released timelines' idle timers on close", async () => {
    daemon.methods.set("agent.timeline.page", () => ({ items: [], has_more: false }));
    serve<TimelineItem>("agent.timeline", { id: "a1" });
    const c = client();
    await c.connect();
    const sub = c.observeTimeline(["a1"]);
    await sub.ready;
    const projector = (
      c as unknown as { projectors: Map<string, TimelineProjector> }
    ).projectors.get("a1")!;
    await sub.release();
    const idleTimer = () => (projector as unknown as { idleTimer: unknown }).idleTimer;
    expect(idleTimer()).not.toBeNull();
    await c.close();
    expect(idleTimer()).toBeNull();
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
    const held = new Collection(conn, "agents");
    held.acquire();
    const synced = held.whenSynced();
    await expect(conn.connect()).rejects.toThrow("Incorrect password");
    expect(await settlesWithin(synced, 300)).toBe("rejected");
    const call = conn.call("host.info", {}, { timeoutMs: 5000 });
    expect(await settlesWithin(call, 300)).toBe("rejected");
    await expect(call).rejects.toThrow("Incorrect password");
    const read = new Collection(conn, "projects").read((items) => items.size);
    expect(await settlesWithin(read, 300)).toBe("rejected");
  });
});

describe("timeline history", () => {
  it("keeps the latest user message time when an older page loads", async () => {
    const user = (id: string, index: number, at: number): TimelineItem => ({
      id,
      agent_id: "a1",
      index,
      kind: "user_message",
      data: { text: id },
      done: true,
      created_at: at,
    });
    const pages = [
      { items: [user("new", 5, 100)], has_more: true },
      { items: [user("old", 1, 50)], has_more: false },
    ];
    const conn = {
      call: async () => pages.shift(),
      subscribe: (_t: string, _p: unknown, h: { snapshot(v: unknown): void }) => {
        queueMicrotask(() => h.snapshot(undefined));
        return { close: () => {} };
      },
      getState: () => ({ status: "connected" }),
      deadError: () => null,
    } as unknown as Connection;
    const projector = new TimelineProjector("a1", conn, undefined, () => "claude", {
      stream: () => {},
      permissionChanged: () => {},
    });
    const release = projector.acquire();
    await projector.whenSynced();
    expect(projector.lastUserMessageAt).toBe(100);
    await projector.loadBefore(projector.rows[0].seq, 10);
    expect(projector.rows).toHaveLength(2);
    expect(projector.lastUserMessageAt).toBe(100);
    release();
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
