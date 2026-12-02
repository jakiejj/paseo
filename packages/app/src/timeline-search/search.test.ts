import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { TopicSource } from "@/subscriptions/source";
import type { WireTimelineSearchHit } from "./model";
import { TimelineSearch, type TimelineSearchHost } from "./search";

interface Deferred {
  params: unknown;
  resolve(value: unknown): void;
  reject(error: Error): void;
}

function fakeHost(serverId: string, clusterName: string | null = null) {
  const calls: Deferred[] = [];
  const source: TopicSource = {
    subscribe: () => ({ close: () => undefined }),
    call: (method, params) => {
      expect(method).toBe("agent.search");
      return new Promise((resolve, reject) => calls.push({ params, resolve, reject }));
    },
  };
  const host: TimelineSearchHost = { serverId, hostLabel: serverId, clusterName, source };
  return { host, calls };
}

function hit(itemId: string, rank: number): WireTimelineSearchHit {
  return {
    agent_id: "agent",
    workspace_id: "ws",
    title: "Agent",
    archived: false,
    item_id: itemId,
    index: 0,
    kind: "user_message",
    rev: 1,
    snippet: `[${itemId}]`,
    rank,
    created_at: 0,
  };
}

const DEBOUNCE = 10;

describe("TimelineSearch", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  it("asks every host after the debounce and merges answers as they arrive", async () => {
    const a = fakeHost("a", "Home");
    const b = fakeHost("b", "Work");
    const search = new TimelineSearch({ debounceMs: DEBOUNCE, limit: 3 });
    search.search(" build ", [a.host, b.host]);
    expect(search.getState()).toMatchObject({ query: "build", pending: ["a", "b"], hits: [] });
    expect(a.calls).toHaveLength(0);

    await vi.advanceTimersByTimeAsync(DEBOUNCE);
    expect(a.calls[0].params).toEqual({ query: "build", limit: 3 });
    expect(b.calls[0].params).toEqual({ query: "build", limit: 3 });

    b.calls[0].resolve([hit("b1", -4), hit("b2", -1)]);
    await vi.advanceTimersByTimeAsync(0);
    expect(search.getState().pending).toEqual(["a"]);
    expect(search.getState().hits.map((h) => h.id)).toEqual(["b:agent:b1", "b:agent:b2"]);

    a.calls[0].resolve([hit("a1", -9), hit("a2", -2)]);
    await vi.advanceTimersByTimeAsync(0);
    const state = search.getState();
    expect(state.pending).toEqual([]);
    expect(state.hits.map((h) => `${h.clusterName}/${h.hostLabel}/${h.itemId}`)).toEqual([
      "Home/a/a1",
      "Work/b/b1",
      "Home/a/a2",
    ]);
  });

  it("reports a host that fails and keeps the others' hits", async () => {
    const a = fakeHost("a");
    const b = fakeHost("b");
    const search = new TimelineSearch({ debounceMs: DEBOUNCE });
    search.search("x", [a.host, b.host]);
    await vi.advanceTimersByTimeAsync(DEBOUNCE);
    a.calls[0].reject(new Error("unavailable"));
    b.calls[0].resolve([hit("b1", -1)]);
    await vi.advanceTimersByTimeAsync(0);
    expect(search.getState()).toMatchObject({
      pending: [],
      failures: [{ serverId: "a", hostLabel: "a", message: "unavailable" }],
    });
    expect(search.getState().hits.map((h) => h.itemId)).toEqual(["b1"]);
  });

  it("drops answers to a query the user has typed past, keeping the old hits until new ones land", async () => {
    const a = fakeHost("a");
    const search = new TimelineSearch({ debounceMs: DEBOUNCE });
    search.search("bu", [a.host]);
    await vi.advanceTimersByTimeAsync(DEBOUNCE);
    a.calls[0].resolve([hit("old", -1)]);
    await vi.advanceTimersByTimeAsync(0);

    search.search("bui", [a.host]);
    await vi.advanceTimersByTimeAsync(DEBOUNCE);
    search.search("buil", [a.host]);
    expect(search.getState().hits.map((h) => h.itemId)).toEqual(["old"]);
    a.calls[1].resolve([hit("stale", -1)]);
    await vi.advanceTimersByTimeAsync(DEBOUNCE);
    expect(search.getState()).toMatchObject({ query: "buil", pending: ["a"] });
    expect(search.getState().hits.map((h) => h.itemId)).toEqual(["old"]);
    a.calls[2].resolve([hit("new", -1)]);
    await vi.advanceTimersByTimeAsync(0);
    expect(search.getState().hits.map((h) => h.itemId)).toEqual(["new"]);
  });

  it("is idle for an empty query and never asks the hosts", async () => {
    const a = fakeHost("a");
    const search = new TimelineSearch({ debounceMs: DEBOUNCE });
    search.search("   ", [a.host]);
    await vi.advanceTimersByTimeAsync(DEBOUNCE);
    expect(a.calls).toHaveLength(0);
    expect(search.getState()).toMatchObject({ query: "", hits: [], pending: [] });
  });

  it("rejects a malformed answer as that host's failure", async () => {
    const a = fakeHost("a");
    const search = new TimelineSearch({ debounceMs: DEBOUNCE });
    search.search("x", [a.host]);
    await vi.advanceTimersByTimeAsync(DEBOUNCE);
    a.calls[0].resolve([{ agent_id: 1 }]);
    await vi.advanceTimersByTimeAsync(0);
    expect(search.getState().failures.map((f) => f.serverId)).toEqual(["a"]);
    expect(search.getState().hits).toEqual([]);
  });
});
