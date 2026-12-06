import { afterEach, describe, expect, it, vi } from "vitest";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import type { WireAgent } from "@/subscriptions/wire";
import type { Agent } from "@/view-models/agent";
import { subscriptions } from "@/subscriptions/store";
import { agentTimelineTopic } from "@/subscriptions/timeline";
import { createAgentFeed } from "./agent-feed.rust";
import type { AgentFeed } from "./agent-feed-contract";

const hostKeys = vi.hoisted(() => new Map<string, string>());
vi.mock("@/subscriptions/host-key", () => ({
  subscriptionHostKey: (serverId: string) => hostKeys.get(serverId) ?? serverId,
}));

interface OpenSub {
  topic: string;
  handlers: TopicHandlers;
  closed: boolean;
}

function wireAgent(id: string, overrides: Partial<WireAgent> = {}): WireAgent {
  return {
    id,
    workspace_id: "w1",
    provider: "claude",
    title: id,
    status: "idle",
    capabilities: [],
    archived: false,
    created_at: 1,
    updated_at: 2,
    ...overrides,
  };
}

function createClient(call: TopicSource["call"] = () => Promise.resolve(null)) {
  const subs: OpenSub[] = [];
  const listeners = new Set<(method: string, params: unknown) => void>();
  const source: TopicSource = {
    subscribe(topic, _params, handlers) {
      const sub: OpenSub = { topic, handlers, closed: false };
      subs.push(sub);
      return { close: () => (sub.closed = true) };
    },
    call,
    onCalled(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  };
  const client = { rustTopicSource: () => source };
  const open = (topic: string) => subs.find((s) => s.topic === topic && !s.closed)!;
  const snapshotAll = (agents: WireAgent[]) => {
    open("agents").handlers.snapshot(agents, { resumed: false });
    open("attention").handlers.snapshot([], { resumed: false });
    open("workspaces").handlers.snapshot(
      [
        {
          id: "w1",
          project_id: "p1",
          kind: "main",
          path: "/repo",
          title: "main",
          archived: false,
          created_by_daemon: false,
          created_at: 1,
        },
      ],
      { resumed: false },
    );
    open("projects").handlers.snapshot(
      [{ id: "p1", path: "/repo", name: "repo", git: false, created_at: 1 }],
      { resumed: false },
    );
  };
  return { client, subs, open, snapshotAll, listeners };
}

let feed: AgentFeed | null = null;

afterEach(() => {
  feed?.dispose();
  feed = null;
  hostKeys.clear();
});

describe("StoreAgentFeed", () => {
  it("commits the directory once every topic is live, then on each change", async () => {
    const commits: Map<string, Agent>[] = [];
    feed = createAgentFeed("h-feed-1", (agents) => {
      commits.push(agents);
      return agents;
    })!;
    const fake = createClient();
    feed.connect(fake.client);

    const refreshed = feed.refresh();
    expect(fake.subs.map((s) => s.topic).sort()).toEqual([
      "agents",
      "attention",
      "projects",
      "workspaces",
    ]);
    fake.snapshotAll([wireAgent("a1"), wireAgent("old", { archived: true })]);
    const agents = await refreshed;
    // Archived agents stay out of the directory.
    expect([...agents.keys()]).toEqual(["a1"]);
    expect(agents.get("a1")).toMatchObject({ serverId: "h-feed-1", cwd: "/repo" });

    const before = commits.length;
    fake.open("agents").handlers.delta({ op: "upsert", item: wireAgent("a2") });
    expect(commits.length).toBe(before + 1);
    expect([...commits.at(-1)!.keys()].sort()).toEqual(["a1", "a2"]);

    fake.open("attention").handlers.delta({
      op: "upsert",
      item: {
        id: "x",
        kind: "agent_error",
        target: "a2",
        workspace_id: "w1",
        title: "",
        created_at: 3,
      },
    });
    expect(commits.at(-1)!.get("a2")).toMatchObject({ attentionReason: "error" });

    // A turn opening dates from the status change until a held timeline knows its prompt.
    fake.open("agents").handlers.delta({
      op: "upsert",
      item: wireAgent("a1", { status: "running", updated_at: 10 }),
    });
    expect(commits.at(-1)!.get("a1")?.lastUserMessageAt).toEqual(new Date(10));
  });

  it("only requests options for the opened agent after syncing 100 capable agents", async () => {
    const host = "h-feed-options";
    let projected = new Map<string, Agent>();
    feed = createAgentFeed(host, (agents) => (projected = agents))!;
    const call = vi.fn((method: string, _params: unknown) =>
      Promise.resolve(
        method === "agent.options.list"
          ? {
              options: [
                {
                  id: "effort",
                  name: "Effort",
                  type: "select",
                  current: "low",
                  choices: [{ id: "low", name: "Low" }],
                },
              ],
            }
          : { items: [], has_more: false },
      ),
    );
    const fake = createClient(call);
    feed.connect(fake.client);
    const refreshed = feed.refresh();
    fake.snapshotAll(
      Array.from({ length: 100 }, (_, id) =>
        wireAgent(`agent-${id}`, { provider: "codex", capabilities: ["set_option"] }),
      ),
    );
    expect((await refreshed).size).toBe(100);
    const optionCalls = () => call.mock.calls.filter(([method]) => method === "agent.options.list");
    expect(optionCalls()).toEqual([]);

    const release = subscriptions.acquire(host, agentTimelineTopic, { id: "agent-42" });
    try {
      await vi.waitFor(() => expect(fake.open("agent.timeline")).toBeDefined());
      fake.open("agent.timeline").handlers.snapshot([], { resumed: false });
      await vi.waitFor(() => expect(projected.get("agent-42")?.options).toEqual({ effort: "low" }));
      expect(optionCalls()).toEqual([["agent.options.list", { id: "agent-42" }]]);
    } finally {
      release();
    }
  });

  it("dates an open turn from its prompt while a chat holds the agent's timeline", async () => {
    const prompt = {
      id: "it_4",
      agent_id: "a1",
      index: 4,
      kind: "user_message",
      data: { text: "go" },
      done: true,
      created_at: 5_000,
      rev: 5,
    };
    const commits: Map<string, Agent>[] = [];
    feed = createAgentFeed("h-feed-4", (agents) => {
      commits.push(agents);
      return agents;
    })!;
    const fake = createClient(() => Promise.resolve({ items: [prompt], has_more: false }));
    feed.connect(fake.client);
    const refreshed = feed.refresh();
    fake.snapshotAll([wireAgent("a1")]);
    await refreshed;
    fake.open("agents").handlers.delta({
      op: "upsert",
      item: wireAgent("a1", { status: "running", updated_at: 9_000 }),
    });
    expect(commits.at(-1)!.get("a1")?.turn).toMatchObject({ startedAt: new Date(9_000) });

    const release = subscriptions.acquire("h-feed-4", agentTimelineTopic, { id: "a1" });
    await vi.waitFor(() => expect(fake.open("agent.timeline")).toBeDefined());
    fake.open("agent.timeline").handlers.snapshot([], { resumed: false });
    expect(commits.at(-1)!.get("a1")?.turn).toMatchObject({ startedAt: new Date(5_000) });

    fake.open("agent.timeline").handlers.delta({
      op: "upsert",
      item: { ...prompt, id: "it_5", index: 5, kind: "turn_end", data: {}, rev: 6 },
    });
    // The turn ended on the timeline: the status change time stands until the status follows.
    expect(commits.at(-1)!.get("a1")?.turn).toMatchObject({ startedAt: new Date(9_000) });
    release();
    // The cached start goes with the timeline: the cache holds only the timelines held now.
    fake.open("agents").handlers.delta({ op: "upsert", item: wireAgent("a2") });
    expect(Reflect.get(feed, "turnStartCache")).toEqual(new Map());
  });

  it("keeps its store key when the host's cluster becomes known later", async () => {
    feed = createAgentFeed("h-feed-3", (agents) => agents)!;
    const fake = createClient();
    feed.connect(fake.client);
    const refreshed = feed.refresh();
    fake.snapshotAll([wireAgent("a1")]);
    await refreshed;

    // subscriptionHostKey fixes a host's key once computed; the feed must not move its topics.
    hostKeys.set("h-feed-3", "c1/h-feed-3");
    const next = createClient();
    feed.connect(next.client);
    expect(fake.subs.every((s) => s.closed)).toBe(true);
    const again = feed.refresh();
    next.snapshotAll([wireAgent("a2")]);
    expect((await again).get("a2")?.serverId).toBe("h-feed-3");
    expect(subscriptions.getSource("h-feed-3")).not.toBeNull();
    expect(subscriptions.getSource("c1/h-feed-3")).toBeNull();
  });

  it("closes its topics and stops reading extras on release", async () => {
    feed = createAgentFeed("h-feed-2", (agents) => agents)!;
    const fake = createClient();
    feed.connect(fake.client);
    const refreshed = feed.refresh();
    fake.snapshotAll([wireAgent("a1")]);
    await refreshed;
    expect(fake.listeners.size).toBe(1);

    feed.release();
    expect(fake.subs.every((s) => s.closed)).toBe(true);
    expect(fake.listeners.size).toBe(0);
    feed.dispose();
    feed = null;
  });
});
