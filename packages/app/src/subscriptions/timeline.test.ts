import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { TopicHandlers, TopicSource, TopicSubscribeOptions } from "./source";
import {
  REOPEN_BASE_MS,
  SubscriptionStore,
  TOPIC_STALL_MS,
  TopicParseError,
  type TopicState,
} from "./store";
import {
  agentTimelineTopic,
  EMPTY_TIMELINE,
  loadOlderTimelinePage,
  mergeTimelineItems,
  prependTimelinePage,
  removeTimelineItem,
  type AgentTimeline,
} from "./timeline";
import type { WireTimelineItem } from "./wire";

function item(index: number, patch: Partial<WireTimelineItem> = {}): WireTimelineItem {
  return {
    id: `it_${index}`,
    agent_id: "a1",
    index,
    kind: "assistant_message",
    data: { text: `text ${index}` },
    done: true,
    created_at: 1_000 + index,
    rev: index + 1,
    ...patch,
  };
}

function ids(state: AgentTimeline): string[] {
  return state.items.map((entry) => entry.id);
}

function value(state: TopicState<AgentTimeline>): AgentTimeline | null {
  return state.status === "loading" ? null : state.value;
}

describe("agent.timeline topic", () => {
  it("upserts by id in index order and tracks the largest rev", () => {
    let state = agentTimelineTopic.snapshot([item(0), item(2)]);
    state = agentTimelineTopic.delta(state, { op: "upsert", item: item(1) });
    state = agentTimelineTopic.delta(state, {
      op: "upsert",
      item: item(2, { data: { text: "edited" }, rev: 9 }),
    });

    expect(ids(state)).toEqual(["it_0", "it_1", "it_2"]);
    expect(state.items[2]?.data.text).toBe("edited");
    expect(state.positions.get("it_2")).toBe(2);
    expect(state.maxRev).toBe(9);
  });

  it("keeps the objects of items a delta does not touch", () => {
    const before = agentTimelineTopic.snapshot([item(0), item(1, { done: false })]);
    const after = agentTimelineTopic.delta(before, {
      op: "append",
      id: "it_1",
      offset: 6,
      text: " more",
    });

    expect(after.items[0]).toBe(before.items[0]);
    expect(after.items[1]?.data.text).toBe("text 1 more");
  });

  it("keeps earlier snapshots immutable across appends and late checkpoints", () => {
    const before = agentTimelineTopic.snapshot([item(0), item(1, { done: false })]);
    const first = agentTimelineTopic.delta(before, {
      op: "append",
      id: "it_1",
      offset: 6,
      text: "a",
      rev: 3,
    });
    const next = agentTimelineTopic.delta(first, {
      op: "append",
      id: "it_1",
      offset: 7,
      text: "b",
      rev: 4,
    });
    const late = agentTimelineTopic.delta(next, { op: "upsert", item: item(1) });
    expect(late).toBe(next);
    expect(late.items[1]?.data.text).toBe("text 1ab");
    expect(first.items[1]?.data.text).toBe("text 1a");
    expect(before.items[1]?.data.text).toBe("text 1");
    expect(
      agentTimelineTopic.delta(next, { op: "append", id: "it_1", offset: 6, text: "late", rev: 3 }),
    ).toBe(next);
  });

  it("applies an append at its offset, replacing what follows", () => {
    const state = agentTimelineTopic.snapshot([item(0, { data: { text: "Hello wor" } })]);
    const next = agentTimelineTopic.delta(state, {
      op: "append",
      id: "it_0",
      offset: 6,
      text: "world",
      rev: 7,
    });

    expect(next.items[0]?.data.text).toBe("Hello world");
    expect(next.items[0]?.rev).toBe(7);
    expect(next.maxRev).toBe(7);
  });

  it("rejects an append that does not line up, so the store resubscribes", () => {
    const state = agentTimelineTopic.snapshot([item(0, { data: { text: "Hi" } })]);

    expect(() =>
      agentTimelineTopic.delta(state, { op: "append", id: "it_0", offset: 5, text: "x" }),
    ).toThrow(TopicParseError);
    expect(() =>
      agentTimelineTopic.delta(state, { op: "append", id: "missing", offset: 0, text: "x" }),
    ).toThrow(TopicParseError);
  });

  it("skips items older than the oldest held while older pages are unloaded", () => {
    const state = mergeTimelineItems(EMPTY_TIMELINE, [item(5), item(6)], true);
    const next = mergeTimelineItems(state, [item(2), item(7)]);

    expect(ids(next)).toEqual(["it_5", "it_6", "it_7"]);
  });

  it("puts an older page before what is held", () => {
    const state = mergeTimelineItems(EMPTY_TIMELINE, [item(5), item(6)], true);
    const next = prependTimelinePage(state, { items: [item(3), item(4)], has_more: false });

    expect(ids(next)).toEqual(["it_3", "it_4", "it_5", "it_6"]);
    expect(next.hasOlder).toBe(false);
    expect(next.positions.get("it_6")).toBe(3);
  });

  it("preserves live text and revisions across overlapping older reads", () => {
    const state = mergeTimelineItems(EMPTY_TIMELINE, [item(4, { done: false })], true);
    const live = agentTimelineTopic.delta(state, {
      op: "append",
      id: "it_4",
      offset: 6,
      text: "!",
      rev: 10,
    });
    const page = { items: [item(2, { rev: 12 }), item(3)], has_more: true };
    const next = prependTimelinePage(live, page);
    expect(next.maxRev).toBe(12);
    expect(next.items[2]).toBe(live.items[0]);
    const overlap = prependTimelinePage(next, {
      items: [item(1), item(2), item(3)],
      has_more: false,
    });
    expect(ids(overlap)).toEqual(["it_1", "it_2", "it_3", "it_4"]);
    expect(overlap.items[1]).toBe(next.items[0]);
    expect(overlap.items[2]).toBe(next.items[1]);
    expect(overlap.items[3]).toBe(live.items[0]);
    expect(overlap.maxRev).toBe(12);
    expect(overlap.hasOlder).toBe(false);
  });

  it("asks for the page before the oldest item held", async () => {
    const call = vi.fn().mockResolvedValue({ items: [item(1)], has_more: true });
    const source: TopicSource = { subscribe: vi.fn(), call };
    const state = mergeTimelineItems(EMPTY_TIMELINE, [item(2)], true);

    const page = await loadOlderTimelinePage(source, "a1", state, 50);

    expect(call).toHaveBeenCalledWith("agent.timeline.page", { id: "a1", before: 2, limit: 50 });
    expect(page?.items.map((entry) => entry.id)).toEqual(["it_1"]);
    expect(await loadOlderTimelinePage(source, "a1", EMPTY_TIMELINE)).toBeNull();
  });
});

interface OpenSub {
  params: () => unknown;
  handlers: TopicHandlers;
  options: TopicSubscribeOptions | undefined;
  closed: boolean;
}

describe("agent.timeline rewind removal", () => {
  it("drops the retired rows, keeps the rest in order, and keeps the largest rev", () => {
    let state = agentTimelineTopic.snapshot([item(0), item(1), item(2), item(3)]);
    state = agentTimelineTopic.delta(state, { op: "remove", id: "it_2" });
    state = agentTimelineTopic.delta(state, { op: "remove", id: "it_3" });

    expect(ids(state)).toEqual(["it_0", "it_1"]);
    expect(state.positions.get("it_1")).toBe(1);
    expect(state.positions.has("it_3")).toBe(false);
    expect(state.maxRev).toBe(4);
  });

  it("takes an item the timeline does not hold as a no-op", () => {
    const state = agentTimelineTopic.snapshot([item(0)]);
    expect(removeTimelineItem(state, "it_9")).toBe(state);
  });

  it("takes rows that arrive after the rewind as new items", () => {
    let state = agentTimelineTopic.snapshot([item(0), item(1)]);
    state = agentTimelineTopic.delta(state, { op: "remove", id: "it_1" });
    state = agentTimelineTopic.delta(state, { op: "upsert", item: item(2, { rev: 7 }) });

    expect(ids(state)).toEqual(["it_0", "it_2"]);
    expect(state.maxRev).toBe(7);
  });
});

describe("agent.timeline rewind markers on resume", () => {
  it("drops the rows a rewind marker names, even when the removals were missed", () => {
    // A client that was away during the rewind: the marker is the first thing it sees.
    const marker = item(4, {
      kind: "system",
      data: { text: "Rewound to rev 2.", rewind: { to_rev: 2, retired: ["it_2", "it_3"] } },
    });
    const state = mergeTimelineItems(
      agentTimelineTopic.snapshot([item(0), item(1), item(2), item(3)]),
      [marker],
    );
    expect(ids(state)).toEqual(["it_0", "it_1", "it_4"]);
  });

  it("drops the marker an undo names, and keeps the rows the undo brings back", () => {
    const state = mergeTimelineItems(
      agentTimelineTopic.snapshot([
        item(0),
        item(1),
        item(4, { kind: "system", data: { text: "Rewound", rewind: { retired: ["it_2"] } } }),
      ]),
      [
        item(5, {
          kind: "system",
          data: { text: "Undid", rewind_undone: { dropped: ["it_4"] } },
          rev: 9,
        }),
        item(2, { rev: 10 }),
      ],
    );
    expect(ids(state)).toEqual(["it_0", "it_1", "it_2", "it_5"]);
  });
});

describe("agent.timeline in the subscription store", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  function setup(page: unknown) {
    const subs: OpenSub[] = [];
    const call = vi.fn().mockResolvedValue(page);
    const source: TopicSource = {
      subscribe(_topic, params, handlers, options) {
        const sub: OpenSub = {
          params: () => (typeof params === "function" ? (params as () => unknown)() : params),
          handlers,
          options,
          closed: false,
        };
        subs.push(sub);
        return {
          close: () => {
            sub.closed = true;
          },
        };
      },
      call,
    };
    const store = new SubscriptionStore();
    store.setSource("h1", source);
    return { store, subs, call, source };
  }

  it("loads the latest page, then subscribes past it with since_rev and no seq resume", async () => {
    const { store, subs, call } = setup({ items: [item(8), item(9)], has_more: true });
    store.acquire("h1", agentTimelineTopic, { id: "a1" });
    await vi.waitFor(() => expect(subs).toHaveLength(1));

    expect(call).toHaveBeenCalledWith("agent.timeline.page", { id: "a1", limit: 200 });
    const [sub] = subs;
    expect(sub?.params()).toEqual({ id: "a1", since_rev: 10 });
    expect(sub?.options).toEqual({ resume: false });

    sub?.handlers.snapshot([item(9, { data: { text: "newer" }, rev: 11 }), item(10)], {
      resumed: false,
    });
    const state = value(store.read("h1", agentTimelineTopic, { id: "a1" }));
    expect(state && ids(state)).toEqual(["it_8", "it_9", "it_10"]);
    expect(state?.items[1]?.data.text).toBe("newer");
    expect(state?.hasOlder).toBe(true);
    expect(sub?.params()).toEqual({ id: "a1", since_rev: 11 });
  });

  it("merges an older page into the held value", async () => {
    const { store, subs } = setup({ items: [item(8)], has_more: true });
    store.acquire("h1", agentTimelineTopic, { id: "a1" });
    await vi.waitFor(() => expect(subs).toHaveLength(1));
    subs[0]?.handlers.snapshot([], { resumed: false });

    store.update("h1", agentTimelineTopic, { id: "a1" }, (state) =>
      prependTimelinePage(state, { items: [item(7)], has_more: false }),
    );

    const state = value(store.read("h1", agentTimelineTopic, { id: "a1" }));
    expect(state && ids(state)).toEqual(["it_7", "it_8"]);
    expect(state?.hasOlder).toBe(false);
  });
});

describe("agent.timeline catch-up always terminates", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.spyOn(console, "warn").mockImplementation(() => {});
  });
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  function setupCalls(answer: (call: number) => Promise<unknown> | unknown) {
    const subs: OpenSub[] = [];
    const call = vi.fn((_method: string, _params: unknown) => answer(call.mock.calls.length));
    const source: TopicSource = {
      subscribe(_topic, params, handlers, options) {
        const sub: OpenSub = {
          params: () => (typeof params === "function" ? (params as () => unknown)() : params),
          handlers,
          options,
          closed: false,
        };
        subs.push(sub);
        return {
          close: () => {
            sub.closed = true;
          },
        };
      },
      call: call as TopicSource["call"],
    };
    const store = new SubscriptionStore();
    store.setSource("h1", source);
    return { store, subs, call };
  }

  const never = () => new Promise<never>(() => {});
  const delay = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

  it("a page load that never answers is refetched once, then fails visibly", async () => {
    const { store, subs, call } = setupCalls((n) =>
      n === 1 ? never() : Promise.resolve({ items: [item(0)], has_more: false }),
    );
    store.acquire("h1", agentTimelineTopic, { id: "a1" });
    expect(call).toHaveBeenCalledTimes(1);

    vi.advanceTimersByTime(TOPIC_STALL_MS);
    await vi.waitFor(() => expect(subs).toHaveLength(1));
    expect(call).toHaveBeenCalledTimes(2);
    subs[0]?.handlers.snapshot([item(0)], { resumed: false });
    expect(store.read("h1", agentTimelineTopic, { id: "a1" }).status).toBe("live");
    expect(console.warn).toHaveBeenCalled();
  });

  it("a load that never answers twice ends in an error, not in loading", async () => {
    const { store, call } = setupCalls(() => never());
    store.acquire("h1", agentTimelineTopic, { id: "a1" });
    vi.advanceTimersByTime(TOPIC_STALL_MS);
    vi.advanceTimersByTime(TOPIC_STALL_MS);
    await vi.advanceTimersByTimeAsync(TOPIC_STALL_MS);

    const state = store.read("h1", agentTimelineTopic, { id: "a1" });
    expect(state.status).toBe("loading");
    expect(state.status === "loading" && state.error).toBeInstanceOf(Error);
    expect(call.mock.calls.length).toBeGreaterThanOrEqual(2);
  });

  it("a delta this client cannot parse reopens from a fresh page", async () => {
    const { store, subs, call } = setupCalls((n) =>
      Promise.resolve(
        n === 1
          ? { items: [item(0), item(1)], has_more: false }
          : { items: [item(1), item(2)], has_more: true },
      ),
    );
    store.acquire("h1", agentTimelineTopic, { id: "a1" });
    await vi.waitFor(() => expect(subs).toHaveLength(1));
    subs[0]?.handlers.snapshot([], { resumed: false });
    subs[0]?.handlers.delta({ op: "a-future-op" });

    vi.advanceTimersByTime(REOPEN_BASE_MS * 2);
    await vi.waitFor(() => expect(subs).toHaveLength(2));
    expect(call).toHaveBeenCalledTimes(2);
    expect(subs[1]?.params()).toEqual({ id: "a1", since_rev: 3 });
    const state = value(store.read("h1", agentTimelineTopic, { id: "a1" }));
    expect(state && ids(state)).toEqual(["it_1", "it_2"]);
    // A page read for the replaced window must not land in this one.
    expect(state?.generation).toBe(1);
  });

  it("a stalled resume refetches the latest page and never asks for the whole history", async () => {
    const { store, subs, call } = setupCalls(() =>
      Promise.resolve({ items: [item(8), item(9)], has_more: true }),
    );
    store.acquire("h1", agentTimelineTopic, { id: "a1" });
    await vi.waitFor(() => expect(subs).toHaveLength(1));

    vi.advanceTimersByTime(TOPIC_STALL_MS);
    await vi.waitFor(() => expect(subs).toHaveLength(2));
    vi.advanceTimersByTime(TOPIC_STALL_MS);
    expect(store.read("h1", agentTimelineTopic, { id: "a1" })).toMatchObject({
      status: "stale",
      error: expect.any(Error),
    });
    vi.advanceTimersByTime(REOPEN_BASE_MS);
    await vi.waitFor(() => expect(subs).toHaveLength(3));

    expect(call).toHaveBeenCalledTimes(3);
    expect(subs.map((sub) => sub.params())).toEqual(subs.map(() => ({ id: "a1", since_rev: 10 })));
    subs[2]?.handlers.snapshot([], { resumed: false });
    expect(store.read("h1", agentTimelineTopic, { id: "a1" }).status).toBe("live");
  });

  it("a host slower than the first allowance still gets there", async () => {
    const answerMs = TOPIC_STALL_MS * 1.6;
    const { store, subs } = setupCalls(async () => {
      await delay(answerMs);
      return { items: [item(0)], has_more: false };
    });
    store.acquire("h1", agentTimelineTopic, { id: "a1" });

    await vi.advanceTimersByTimeAsync(TOPIC_STALL_MS * 2 + REOPEN_BASE_MS + answerMs);
    expect(subs).toHaveLength(1);
    subs[0]?.handlers.snapshot([], { resumed: false });
    expect(store.read("h1", agentTimelineTopic, { id: "a1" }).status).toBe("live");
  });
});
