import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { z } from "zod";
import { collectionTopic } from "./collection";
import { valueTopic } from "./value";
import type { TopicHandlers, TopicSource } from "./source";
import { REOPEN_BASE_MS, SubscriptionStore, TopicReleasedError, type TopicState } from "./store";

interface Item {
  id: string;
  name: string;
}

const items = collectionTopic<Item>("items", z.object({ id: z.string(), name: z.string() }));

interface OpenSub {
  topic: string;
  params: unknown;
  handlers: TopicHandlers;
  closed: boolean;
}

function createSource() {
  const subs: OpenSub[] = [];
  const source: TopicSource = {
    subscribe(topic, params, handlers) {
      const sub: OpenSub = { topic, params, handlers, closed: false };
      subs.push(sub);
      return {
        close: () => {
          sub.closed = true;
        },
      };
    },
    call: () => Promise.resolve(null),
  };
  const open = () => subs.filter((s) => !s.closed);
  return { source, subs, open };
}

function value<State>(state: TopicState<State>): State | null {
  return state.status === "loading" ? null : state.value;
}

describe("SubscriptionStore", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("builds state from a snapshot and the deltas after it", () => {
    const store = new SubscriptionStore();
    const { source, open } = createSource();
    store.setSource("h1", source);
    store.acquire("h1", items, {});

    expect(store.read("h1", items, {})).toEqual({ status: "loading", error: null });
    const [sub] = open();
    sub.handlers.snapshot([{ id: "a", name: "A" }], { resumed: false });
    sub.handlers.delta({ op: "upsert", item: { id: "b", name: "B" } });
    sub.handlers.delta({ op: "upsert", item: { id: "a", name: "A2" } });
    sub.handlers.delta({ op: "remove", id: "b" });

    expect(store.read("h1", items, {})).toEqual({
      status: "live",
      value: new Map([["a", { id: "a", name: "A2" }]]),
    });
  });

  it("shares one subscription per (host, topic, params) and closes it on the last release", () => {
    const store = new SubscriptionStore();
    const { source, subs, open } = createSource();
    store.setSource("h1", source);
    const first = store.acquire("h1", items, { a: 1, b: 2 });
    const second = store.acquire("h1", items, { b: 2, a: 1 });
    const other = store.acquire("h1", items, { a: 2 });

    expect(subs.map((s) => s.params)).toEqual([{ a: 1, b: 2 }, { a: 2 }]);
    first();
    expect(open()).toHaveLength(2);
    second();
    expect(open().map((s) => s.params)).toEqual([{ a: 2 }]);
    other();
    expect(open()).toEqual([]);
  });

  it("fans one live snapshot and each following delta out to all holders", () => {
    const store = new SubscriptionStore();
    const { source, subs, open } = createSource();
    store.setSource("h1", source);
    const releaseA = store.acquire("h1", items, { workspace: "w1" });
    const releaseB = store.acquire("h1", items, { workspace: "w1" });
    const seenA: string[][] = [];
    const seenB: string[][] = [];
    const stopA = store.subscribe(() => {
      seenA.push([...(value(store.read("h1", items, { workspace: "w1" }))?.keys() ?? [])]);
    });
    const stopB = store.subscribe(() => {
      seenB.push([...(value(store.read("h1", items, { workspace: "w1" }))?.keys() ?? [])]);
    });

    expect(subs).toHaveLength(1);
    open()[0]!.handlers.snapshot([{ id: "a", name: "A" }], { resumed: false });
    open()[0]!.handlers.delta({ op: "upsert", item: { id: "b", name: "B" } });
    open()[0]!.handlers.delta({ op: "remove", id: "a" });

    expect(seenA).toEqual([["a"], ["a", "b"], ["b"]]);
    expect(seenB).toEqual(seenA);
    stopA();
    releaseA();
    open()[0]!.handlers.delta({ op: "remove", id: "b" });
    expect(seenA.at(-1)).toEqual(["b"]);
    expect(seenB.at(-1)).toEqual([]);
    stopB();
    releaseB();
    expect(open()).toHaveLength(0);
  });

  it("keys entries by host, each on its own source", () => {
    const store = new SubscriptionStore();
    const one = createSource();
    const two = createSource();
    store.setSource("h1", one.source);
    store.setSource("h2", two.source);
    const release = store.acquire("h1", items, {});
    store.acquire("h2", items, {});

    one.open()[0].handlers.snapshot([{ id: "a", name: "on h1" }], { resumed: false });
    two.open()[0].handlers.snapshot([{ id: "a", name: "on h2" }], { resumed: false });

    expect(value(store.read("h1", items, {}))?.get("a")?.name).toBe("on h1");
    const late = one.open()[0].handlers;
    release();
    late.delta({ op: "remove", id: "a" });
    late.snapshot([{ id: "a", name: "late" }], { resumed: false });
    expect(value(store.read("h2", items, {}))?.get("a")?.name).toBe("on h2");
  });

  it("keeps its state when the connection resumes from the last seq", () => {
    const store = new SubscriptionStore();
    const { source, open } = createSource();
    store.setSource("h1", source);
    store.acquire("h1", items, {});
    const [sub] = open();
    sub.handlers.snapshot([{ id: "a", name: "A" }], { resumed: false });

    sub.handlers.snapshot(undefined, { resumed: true });
    sub.handlers.delta({ op: "upsert", item: { id: "b", name: "B" } });

    expect([...(value(store.read("h1", items, {}))?.keys() ?? [])]).toEqual(["a", "b"]);
  });

  it("replaces its state when the daemon answers a resume with a fresh snapshot", () => {
    const store = new SubscriptionStore();
    const { source, open } = createSource();
    store.setSource("h1", source);
    store.acquire("h1", items, {});
    const [sub] = open();
    sub.handlers.snapshot([{ id: "a", name: "A" }], { resumed: false });

    sub.handlers.snapshot([{ id: "c", name: "C" }], { resumed: false });

    expect([...(value(store.read("h1", items, {}))?.keys() ?? [])]).toEqual(["c"]);
  });

  it("keeps the last value as stale while offline and reopens on the host's new source", () => {
    const store = new SubscriptionStore();
    const first = createSource();
    store.setSource("h1", first.source);
    store.acquire("h1", items, {});
    first.open()[0].handlers.snapshot([{ id: "a", name: "A" }], { resumed: false });

    store.setSource("h1", null);
    expect(store.read("h1", items, {})).toEqual({
      status: "stale",
      value: new Map([["a", { id: "a", name: "A" }]]),
      error: null,
    });
    expect(first.open()).toEqual([]);

    const second = createSource();
    store.setSource("h1", second.source);
    const [reopened] = second.open();
    expect(reopened.topic).toBe("items");
    reopened.handlers.snapshot([{ id: "b", name: "B" }], { resumed: false });
    expect([...(value(store.read("h1", items, {}))?.keys() ?? [])]).toEqual(["b"]);
  });

  it("reopens a held subscription the daemon closed, with backoff", () => {
    const store = new SubscriptionStore();
    const { source, subs, open } = createSource();
    store.setSource("h1", source);
    store.acquire("h1", items, {});
    open()[0].handlers.snapshot([{ id: "a", name: "A" }], { resumed: false });

    const error = new Error("host unreachable");
    subs[0].handlers.closed(error);
    subs[0].closed = true;
    expect(store.read("h1", items, {})).toEqual({
      status: "stale",
      value: new Map([["a", { id: "a", name: "A" }]]),
      error,
    });
    expect(open()).toEqual([]);

    vi.advanceTimersByTime(REOPEN_BASE_MS);
    expect(open()).toHaveLength(1);
    open()[0].handlers.closed(error);
    subs[1].closed = true;
    vi.advanceTimersByTime(REOPEN_BASE_MS);
    expect(open()).toEqual([]);
    vi.advanceTimersByTime(REOPEN_BASE_MS);
    expect(open()).toHaveLength(1);
  });

  it("reopens a failed subscription at once when its connection comes back", () => {
    const store = new SubscriptionStore();
    const { source, subs, open } = createSource();
    const reconnected = new Set<() => void>();
    source.onConnected = (listener) => {
      reconnected.add(listener);
      return () => reconnected.delete(listener);
    };
    store.setSource("h1", source);
    store.acquire("h1", items, {});
    // Each reopen during the outage fails, so the backoff grows past the outage.
    const error = new Error("Connection closed");
    for (let failure = 0; failure < 8; failure += 1) {
      const [sub] = open();
      sub!.handlers.closed(error);
      sub!.closed = true;
      vi.advanceTimersByTime(REOPEN_BASE_MS * 2 ** failure);
    }
    open()[0]!.handlers.closed(error);
    subs.at(-1)!.closed = true;
    expect(store.read("h1", items, {})).toEqual({ status: "loading", error });

    for (const listener of reconnected) listener();
    const [reopened] = open();
    expect(reopened?.topic).toBe("items");
    reopened!.handlers.snapshot([{ id: "a", name: "A" }], { resumed: false });
    expect(store.read("h1", items, {}).status).toBe("live");

    // A live subscription is left alone; the connection resubscribes it itself.
    for (const listener of reconnected) listener();
    expect(open()).toEqual([reopened]);

    store.setSource("h1", null);
    expect(reconnected.size).toBe(0);
  });

  it("drops a subscription that sends a malformed delta and starts it fresh", () => {
    const store = new SubscriptionStore();
    const { source, subs, open } = createSource();
    store.setSource("h1", source);
    store.acquire("h1", items, {});
    subs[0].handlers.snapshot([{ id: "a", name: "A" }], { resumed: false });

    subs[0].handlers.delta({ op: "upsert", item: { id: "b" } });

    expect(subs[0].closed).toBe(true);
    expect(store.read("h1", items, {}).status).toBe("stale");
    vi.advanceTimersByTime(REOPEN_BASE_MS);
    expect(open()).toHaveLength(1);
  });

  it("ignores callbacks from a subscription it already replaced", () => {
    const store = new SubscriptionStore();
    const first = createSource();
    const second = createSource();
    store.setSource("h1", first.source);
    store.acquire("h1", items, {});
    store.setSource("h1", second.source);

    first.subs[0].handlers.snapshot([{ id: "old", name: "old" }], { resumed: false });

    expect(store.read("h1", items, {})).toEqual({ status: "loading", error: null });
  });

  it("settles whenLive on the snapshot, and rejects it on release", async () => {
    const store = new SubscriptionStore();
    const { source, open } = createSource();
    store.setSource("h1", source);
    const release = store.acquire("h1", items, {});
    const live = store.whenLive("h1", items, {});
    open()[0].handlers.snapshot([], { resumed: false });
    await expect(live).resolves.toBeUndefined();

    const other = store.acquire("h1", items, { x: 1 });
    const pending = store.whenLive("h1", items, { x: 1 });
    other();
    await expect(pending).rejects.toBeInstanceOf(TopicReleasedError);
    release();
  });

  it("notifies listeners on every change", () => {
    const store = new SubscriptionStore();
    const { source, open } = createSource();
    const listener = vi.fn();
    store.subscribe(listener);
    store.setSource("h1", source);
    store.acquire("h1", items, {});
    open()[0].handlers.snapshot([], { resumed: false });
    open()[0].handlers.delta({ op: "upsert", item: { id: "a", name: "A" } });

    expect(listener).toHaveBeenCalledTimes(2);
  });

  it("reads an answer without a snapshot as a null snapshot when it is not a resume", () => {
    // A cluster route drops `"snapshot": null` (`workspace.setup` before any run) on the way, so
    // the answer arrives with no snapshot at all.
    const nullable = valueTopic("nullable", z.object({ step: z.string() }).nullable());
    const store = new SubscriptionStore();
    const { source, open } = createSource();
    store.setSource("h1", source);
    store.acquire("h1", nullable, {});
    open()[0].handlers.snapshot(undefined, { resumed: false });

    expect(store.read("h1", nullable, {})).toEqual({ status: "live", value: null });
    expect(open()).toHaveLength(1);
  });

  it("retries a resume load that rejects with something other than an Error", async () => {
    let loads = 0;
    const loaded = {
      topic: "loaded",
      snapshot: (answer: unknown) => answer,
      delta: (_state: unknown, answer: unknown) => answer,
      resume: {
        load: () => {
          loads += 1;
          // oxlint-disable-next-line prefer-promise-reject-errors -- what a transport may throw
          return loads === 1 ? Promise.reject("socket gone") : Promise.resolve("value");
        },
        params: (params: unknown) => params,
        snapshot: (_state: unknown, answer: unknown) => answer,
      },
    };
    const store = new SubscriptionStore();
    const { source, open } = createSource();
    store.setSource("h1", source);
    store.acquire("h1", loaded, {});
    await vi.advanceTimersByTimeAsync(REOPEN_BASE_MS);

    expect(loads).toBe(2);
    expect(open()).toHaveLength(1);
    expect(store.read("h1", loaded, {})).toMatchObject({ status: "stale", value: "value" });
  });
});
