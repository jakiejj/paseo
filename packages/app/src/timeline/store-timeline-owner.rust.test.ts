import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";
import type { WireAgent, WireTimelineItem } from "@/subscriptions/wire";
import { useSessionStore } from "@/stores/session-store";
import type { StreamItem, UserMessageImageAttachment, UserMessageItem } from "@/types/stream";
import { toAgent } from "@/view-models/agent";
import { RUST_TIMELINE_EPOCH } from "@/view-models/timeline";
import { createStoreTimelineOwner } from "./store-timeline-owner.rust";
import type { StoreTimelineOwner } from "./store-timeline-owner-contract";

vi.mock("@/subscriptions/host-key", () => ({
  subscriptionHostKey: (serverId: string) => serverId,
}));

interface OpenSub {
  params: () => unknown;
  handlers: TopicHandlers;
  closed: boolean;
}

interface Page {
  items: WireTimelineItem[];
  has_more: boolean;
}

function item(
  index: number,
  kind: string,
  data: Record<string, unknown>,
  patch: Partial<WireTimelineItem> = {},
): WireTimelineItem {
  return {
    id: `it_${index}`,
    agent_id: "a1",
    index,
    kind,
    data,
    done: true,
    created_at: 1_000 + index * 1_000,
    rev: index + 1,
    ...patch,
  };
}

function user(index: number, text = `prompt ${index}`): WireTimelineItem {
  return item(index, "user_message", { text, sender: "user" });
}

function assistant(index: number, text = `reply ${index}`): WireTimelineItem {
  return item(index, "assistant_message", { text });
}

function wireAgent(status: WireAgent["status"] = "idle"): WireAgent {
  return {
    id: "a1",
    workspace_id: "w1",
    provider: "claude",
    title: "a1",
    status,
    capabilities: [],
    archived: false,
    created_at: 1,
    updated_at: 2,
  };
}

/** A host connection: answers pages from `pages(params)` and records each subscription. */
function createSource(pages: (params: Record<string, unknown>) => Page) {
  const subs: OpenSub[] = [];
  const call = vi.fn(async (_method: string, params: unknown) =>
    pages(params as Record<string, unknown>),
  );
  const source: TopicSource = {
    subscribe(_topic, params, handlers) {
      const sub: OpenSub = {
        params: () => (typeof params === "function" ? (params as () => unknown)() : params),
        handlers,
        closed: false,
      };
      subs.push(sub);
      return { close: () => (sub.closed = true) };
    },
    call,
  };
  const open = () => {
    const sub = subs.findLast((entry) => !entry.closed);
    if (!sub) throw new Error("no open subscription");
    return sub;
  };
  return { source, subs, call, open };
}

let serverCount = 0;
let serverId = "";
let owner: StoreTimelineOwner | null = null;

function session() {
  const value = useSessionStore.getState().sessions[serverId];
  if (!value) throw new Error("no session");
  return value;
}

function tail(): StreamItem[] {
  return session().agentStreamTail.get("a1") ?? [];
}

function head(): StreamItem[] {
  return session().agentStreamHead.get("a1") ?? [];
}

function ids(rows: readonly StreamItem[]): string[] {
  return rows.map((row) => row.id);
}

function frame(): void {
  vi.advanceTimersByTime(100);
}

/** Opens the owner on a page and makes the agent's timeline live. */
async function start(page: Page, live: WireTimelineItem[] = []) {
  const host = createSource((params) => (params.before === undefined ? page : NO_PAGE));
  subscriptions.setSource(serverId, host.source);
  owner?.replaceVisibleAgentIds("pane", ["a1"]);
  await vi.waitFor(() => expect(host.subs).toHaveLength(1));
  host.open().handlers.snapshot(live, { resumed: false });
  frame();
  return host;
}

const NO_PAGE: Page = { items: [], has_more: false };

beforeEach(() => {
  vi.useFakeTimers();
  serverCount += 1;
  serverId = `owner-test-${serverCount}`;
  useSessionStore.getState().initializeSession(serverId, null as never);
  useSessionStore
    .getState()
    .setAgents(
      serverId,
      new Map([["a1", toAgent(wireAgent(), { serverId, extras: { pendingPermissions: [] } })]]),
    );
  owner = createStoreTimelineOwner({
    serverId,
    replaceDemandedAgentIds: () => {},
  });
});

afterEach(() => {
  owner?.dispose();
  owner = null;
  subscriptions.setSource(serverId, null);
  useSessionStore.getState().clearSession(serverId);
  vi.useRealTimers();
});

describe("store timeline owner", () => {
  it("keeps settled rows on replay while accepting same-revision live text", async () => {
    const host = await start({ items: [user(0), assistant(1)], has_more: false });
    const before = tail();
    const unchanged = session();
    host.open().handlers.snapshot([user(0), assistant(1)], { resumed: false });
    frame();
    expect(tail()).toBe(before);
    expect(session() === unchanged).toBe(true);
    const live = item(2, "assistant_message", { text: "a" }, { done: false });
    host.open().handlers.delta({ op: "upsert", item: live });
    frame();
    host.open().handlers.snapshot([{ ...live, data: { text: "ab" } }], { resumed: false });
    frame();
    expect(tail()).toBe(before);
    expect(head()[0]).toMatchObject({ text: "ab" });
    expect(host.open().params()).toEqual({ id: "a1", since_rev: 3 });
  });
  it("commits the deltas of a frame together", async () => {
    const host = await start({ items: [user(0)], has_more: false });
    expect(ids(tail())).toEqual(["it_0"]);

    let commits = 0;
    const stop = useSessionStore.subscribe(() => {
      commits += 1;
    });
    const sub = host.open();
    sub.handlers.delta({ op: "upsert", item: assistant(1) });
    sub.handlers.delta({ op: "upsert", item: user(2) });
    sub.handlers.delta({ op: "upsert", item: assistant(3) });
    expect(commits).toBe(0);

    frame();
    stop();
    expect(commits).toBe(1);
    expect(ids(tail())).toEqual(["it_0", "it_1", "it_2", "it_3"]);
  });

  it("streams into the head and leaves the tail array alone", async () => {
    const host = await start({
      items: [user(0), item(1, "assistant_message", { text: "Hel" }, { done: false })],
      has_more: false,
    });
    const before = tail();
    expect(ids(before)).toEqual(["it_0"]);
    expect(ids(head())).toEqual(["it_1"]);

    host.open().handlers.delta({ op: "append", id: "it_1", offset: 3, text: "lo" });
    frame();

    expect(tail()).toBe(before);
    expect(head()[0]).toMatchObject({ kind: "assistant_message", text: "Hello" });
  });

  it("matches an optimistic message to its echo, keeping its images and attachments", async () => {
    const host = await start({ items: [user(0, "hello")], has_more: false });
    const image = { id: "img-1", mimeType: "image/png" } as unknown as UserMessageImageAttachment;
    const optimistic: UserMessageItem = {
      kind: "user_message",
      id: "c1",
      clientMessageId: "c1",
      text: "hello",
      timestamp: new Date(5_000),
      images: [image],
    };
    useSessionStore.getState().beginAgentMessageSubmission(serverId, "a1", optimistic);
    frame();
    // The earlier "hello" is history, not the echo.
    expect(ids(tail())).toEqual(["it_0", "c1"]);

    host.open().handlers.delta({ op: "upsert", item: user(1, "hello") });
    frame();

    expect(ids(tail())).toEqual(["it_0", "it_1"]);
    expect(tail()[1]).toMatchObject({ clientMessageId: "c1", messageId: "it_1", images: [image] });
    expect(tail()[0]).not.toHaveProperty("clientMessageId");
  });

  it("loads older pages until the requested cursor is held", async () => {
    const latest = { items: [user(300), assistant(301)], has_more: true };
    const older = (before: number): Page => ({
      items: [user(before - 100), assistant(before - 1)],
      has_more: true,
    });
    const host = createSource((params) =>
      typeof params.before === "number" ? older(params.before) : latest,
    );
    subscriptions.setSource(serverId, host.source);
    owner?.replaceVisibleAgentIds("pane", ["a1"]);
    await vi.waitFor(() => expect(host.subs).toHaveLength(1));
    host.open().handlers.snapshot([], { resumed: false });
    frame();
    expect(ids(tail())).toEqual(["it_300", "it_301"]);

    await owner?.fetchTimeline("a1", {
      direction: "before",
      cursor: { epoch: RUST_TIMELINE_EPOCH, seq: 150 },
      limit: 40,
    });

    expect(host.call.mock.calls.map(([, params]) => params)).toEqual([
      { id: "a1", limit: 200 },
      { id: "a1", before: 300, limit: 200 },
      { id: "a1", before: 200, limit: 200 },
    ]);
    expect(ids(tail())).toEqual(["it_100", "it_199", "it_200", "it_299", "it_300", "it_301"]);
    expect(session().agentTimelineCursor.get("a1")).toMatchObject({ startSeq: 100 });
  });

  it("keeps older-page reads ordered with text that streams while the page is in flight", async () => {
    const host = createSource((params) =>
      params.before === undefined
        ? {
            items: [item(4, "assistant_message", { text: "Hel" }, { done: false })],
            has_more: true,
          }
        : { items: [user(2), assistant(3)], has_more: true },
    );
    subscriptions.setSource(serverId, host.source);
    owner?.replaceVisibleAgentIds("pane", ["a1"]);
    await vi.waitFor(() => expect(host.subs).toHaveLength(1));
    host.open().handlers.snapshot([], { resumed: false });
    frame();

    host.call.mockClear();
    let resolvePage!: (value: Page) => void;
    host.call.mockImplementation(
      async () =>
        new Promise<Page>((resolve) => {
          resolvePage = resolve;
        }),
    );
    const page = owner?.fetchTimeline("a1", {
      direction: "before",
      cursor: { epoch: RUST_TIMELINE_EPOCH, seq: 4 },
      limit: 2,
    });
    await vi.waitFor(() => expect(host.call).toHaveBeenCalledOnce());
    // The older page is delayed while the live assistant item continues to grow.
    host.open().handlers.delta({ op: "append", id: "it_4", offset: 3, text: "lo" });
    frame();
    resolvePage({ items: [user(2), assistant(3)], has_more: true });
    await page;

    expect(ids(tail())).toEqual(["it_2", "it_3"]);
    expect(head()[0]).toMatchObject({ id: "it_4", text: "Hello" });
    expect(host.call.mock.calls.map(([, params]) => params)).toEqual([
      { id: "a1", before: 4, limit: 200 },
    ]);
  });

  it("retries a page overtaken by rewind without publishing retired rows", async () => {
    const host = await start({ items: [user(3), assistant(4)], has_more: true });
    let finish!: (page: Page) => void;
    host.call
      .mockClear()
      .mockImplementationOnce(
        () =>
          new Promise<Page>((resolve) => {
            finish = resolve;
          }),
      )
      .mockResolvedValueOnce({ items: [user(0)], has_more: false });
    const pending = owner?.fetchTimeline("a1", {
      direction: "before",
      cursor: { epoch: RUST_TIMELINE_EPOCH, seq: 3 },
      limit: 3,
    });
    await vi.waitFor(() => expect(host.call).toHaveBeenCalledOnce());
    host.open().handlers.delta({
      op: "upsert",
      item: item(5, "system", { rewind: { retired: ["it_1", "it_2", "it_3", "it_4"] } }),
    });
    host.open().handlers.delta({ op: "upsert", item: user(6, "replacement") });
    frame();
    finish({ items: [user(0), assistant(1), user(2)], has_more: false });
    await pending;
    expect(host.call).toHaveBeenCalledTimes(2);
    expect(
      ids(tail().filter((row) => row.kind === "user_message" || row.kind === "assistant_message")),
    ).toEqual(["it_0", "it_6"]);
  });

  it("invalidates prompt search pages after a rewind outside the visible range", async () => {
    const host = await start({ items: [user(3)], has_more: true });
    host.call.mockResolvedValueOnce({ items: [user(1, "retired")], has_more: false });
    expect((await owner?.listPrompts("a1"))?.prompts.map((row) => row.seq)).toEqual([1, 3]);
    host.open().handlers.delta({ op: "remove", id: "it_1" });
    host.call.mockResolvedValueOnce(NO_PAGE);
    expect((await owner?.listPrompts("a1"))?.prompts.map((row) => row.seq)).toEqual([3]);
  });

  it("resumes mid-tool with one completed result between prompts", async () => {
    const tool = { tool_call_id: "tc", kind: "execute", title: "ls" };
    const host = await start({
      items: [user(0), item(1, "tool_call", { ...tool, status: "in_progress" }, { done: false })],
      has_more: false,
    });
    const late = host.open().handlers;
    subscriptions.setSource(serverId, null);
    frame();
    expect(ids(tail())).toEqual(["it_0", "it_1"]);
    const next = createSource(() => NO_PAGE);
    subscriptions.setSource(serverId, next.source);
    expect(next.open().params()).toEqual({ id: "a1", since_rev: 2 });
    next.open().handlers.snapshot(
      [
        item(
          1,
          "tool_call",
          {
            ...tool,
            status: "completed",
            detail: { type: "shell", command: "ls", output: "file" },
          },
          { rev: 3 },
        ),
        assistant(2),
        user(3),
      ],
      { resumed: false },
    );
    late.delta({ op: "remove", id: "it_1" });
    frame();
    expect(ids(tail())).toEqual(["it_0", "it_1", "it_2", "it_3"]);
    expect(tail()[1]).toMatchObject({
      payload: { data: { status: "completed", detail: { output: "file" } } },
    });
    expect(next.call).not.toHaveBeenCalled();
  });

  it("projects only the streaming row across 50 frames with 5000 settled rows", async () => {
    const host = await start(
      { items: Array.from({ length: 5000 }, (_, i) => user(i)), has_more: false },
      [item(5000, "assistant_message", { text: "" }, { done: false })],
    );
    const before = tail();
    const projection = vi.spyOn(await import("@/view-models/timeline"), "toTimelineRows");
    try {
      for (let offset = 0; offset < 50; offset++) {
        host.open().handlers.delta({ op: "append", id: "it_5000", offset, text: "x" });
        frame();
      }
      expect(head()[0]).toMatchObject({ text: "x".repeat(50) });
      expect(tail()).toBe(before);
      expect(projection.mock.calls.reduce((n, [items]) => n + items.length, 0)).toBeLessThanOrEqual(
        100,
      );
      expect(host.call).toHaveBeenCalledOnce();
    } finally {
      projection.mockRestore();
    }
  });

  it("resumes after a reconnect from the last rev it holds", async () => {
    const first = await start({ items: [user(0), assistant(1)], has_more: false }, [user(2)]);
    expect(owner?.getAgentTimelineStatus("a1")).toBe("ready");
    const before = tail();

    const second = createSource(() => NO_PAGE);
    subscriptions.setSource(serverId, second.source);
    expect(first.subs[0]?.closed).toBe(true);
    expect(second.subs).toHaveLength(1);
    // No page reload: the held value stays, and the subscription asks for what is newer.
    expect(second.call).not.toHaveBeenCalled();
    expect(second.open().params()).toEqual({ id: "a1", since_rev: 3 });
    frame();
    expect(owner?.getAgentTimelineStatus("a1")).toBe("reattaching");

    second.open().handlers.snapshot([assistant(3)], { resumed: false });
    frame();
    expect(owner?.getAgentTimelineStatus("a1")).toBe("ready");
    expect(ids(tail())).toEqual(["it_0", "it_1", "it_2", "it_3"]);
    expect(tail()[0]).toBe(before[0]);
    expect(second.open().params()).toEqual({ id: "a1", since_rev: 4 });
  });

  it("marks the chat synchronized after a reconnect that brought nothing new", async () => {
    await start({ items: [user(0), assistant(1)], has_more: false });
    const second = createSource(() => NO_PAGE);
    subscriptions.setSource(serverId, second.source);
    second.open().handlers.snapshot([], { resumed: true });
    frame();
    expect(owner?.getAgentTimelineStatus("a1")).toBe("ready");

    // The host runtime bumps the generation when the connection comes back online, which can
    // land after the resumed subscription is already live.
    useSessionStore.getState().bumpHistorySyncGeneration(serverId);
    frame();

    expect(session().agentHistorySyncGeneration.get("a1")).toBe(session().historySyncGeneration);
  });

  it("marks the chat synchronized when the reconnect resumes within one frame", async () => {
    await start({ items: [user(0), assistant(1)], has_more: false });
    useSessionStore.getState().bumpHistorySyncGeneration(serverId);
    const second = createSource(() => NO_PAGE);
    subscriptions.setSource(serverId, second.source);
    second.open().handlers.snapshot([], { resumed: true });
    frame();

    expect(owner?.getAgentTimelineStatus("a1")).toBe("ready");
    expect(session().agentHistorySyncGeneration.get("a1")).toBe(session().historySyncGeneration);
  });

  it("finds the prompt of the turn a page was cut inside, without loading it", async () => {
    const pages: Record<string, Page> = {
      latest: { items: [assistant(400), user(450), assistant(451)], has_more: true },
      400: { items: [assistant(200), assistant(399)], has_more: true },
      200: { items: [user(5, "the long turn"), assistant(6), assistant(199)], has_more: true },
    };
    const host = createSource((params) => pages[String(params.before ?? "latest")] ?? NO_PAGE);
    subscriptions.setSource(serverId, host.source);
    owner?.replaceVisibleAgentIds("pane", ["a1"]);
    await vi.waitFor(() => expect(host.subs).toHaveLength(1));
    host.open().handlers.snapshot([], { resumed: false });
    frame();

    expect(await owner?.findPromptBefore("a1", 400)).toMatchObject({
      id: "it_5",
      text: "the long turn",
      timelineCursor: { seq: 5 },
    });
    frame();
    expect(ids(tail())).toEqual(["it_400", "it_450", "it_451"]);
    expect(await owner?.findPromptBefore("a1", 5)).toBeNull();
  });

  it("indexes prompts and finds text across pages the chat has not loaded", async () => {
    const host = createSource((params) =>
      params.before === undefined
        ? {
            items: [user(2, "deploy the app"), assistant(3, "**Deployed** the app")],
            has_more: true,
          }
        : {
            items: [user(0, "build the app"), assistant(1, "Built the app.\n\nThe app runs.")],
            has_more: false,
          },
    );
    subscriptions.setSource(serverId, host.source);
    owner?.replaceVisibleAgentIds("pane", ["a1"]);
    await vi.waitFor(() => expect(host.subs).toHaveLength(1));
    host.open().handlers.snapshot([], { resumed: false });

    const prompts = await owner?.listPrompts("a1");
    expect(prompts).toMatchObject({ epoch: RUST_TIMELINE_EPOCH, error: null });
    expect(prompts?.prompts.map((prompt) => [prompt.seq, prompt.preview])).toEqual([
      [0, "build the app"],
      [2, "deploy the app"],
    ]);

    const found = await owner?.searchTimeline("a1", "the  app");
    expect(found?.locations).toEqual([
      { seq: 0, role: "user", count: 1 },
      { seq: 1, role: "assistant", count: 2 },
      { seq: 2, role: "user", count: 1 },
      { seq: 3, role: "assistant", count: 1 },
    ]);
    // The older items are read once, with the largest page, and kept out of the chat's window.
    expect(host.call.mock.calls.map(([, params]) => params)).toEqual([
      { id: "a1", limit: 200 },
      { id: "a1", before: 2, limit: 1000 },
    ]);
    frame();
    expect(ids(tail())).toEqual(["it_2", "it_3"]);
  });
});
