import { afterEach, describe, expect, it, vi } from "vitest";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import type { WireAgent } from "@/subscriptions/wire";
import type { Agent } from "@/view-models/agent";
import { attentionTopic } from "@/subscriptions/topics";
import { normalizeAgentSnapshot, projectAgentSnapshot } from "@/utils/agent-snapshots";
import { workspaceStatus } from "@/view-models/workspace";
import { subscriptions } from "@/subscriptions/store";
import { formatTokenCount, formatContextPercentage } from "@/components/context-window-meter.utils";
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

  const source: TopicSource = {
    subscribe(topic, _params, handlers) {
      const sub: OpenSub = { topic, handlers, closed: false };
      subs.push(sub);
      return { close: () => (sub.closed = true) };
    },
    call,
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
  return { client, subs, open, snapshotAll, source };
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

    // Record updates do not reset the turn clock.
    fake.open("agents").handlers.delta({
      op: "upsert",
      item: wireAgent("a1", {
        status: "running",
        updated_at: 25,
        last_turn_at: 10,
        last_user_message_at: 10,
      }),
    });
    expect(commits.at(-1)!.get("a1")?.lastUserMessageAt).toEqual(new Date(10));
  });

  it("receives controls and session usage without per-agent reads or local callbacks", async () => {
    let projected = new Map<string, Agent>();
    feed = createAgentFeed("h-feed-options", (agents) => (projected = agents))!;
    const call = vi.fn(async () => [{ id: "codex", modes: [{ id: "plan", name: "Plan" }] }]);
    const fake = createClient(call);
    feed.connect(fake.client);
    const refreshed = feed.refresh();
    const row = (used: number, effort: string, status: WireAgent["status"]) =>
      wireAgent("agent-42", {
        provider: "codex",
        status,
        model: "gpt-5",
        mode: "plan",
        last_turn_at: 10,
        last_user_message_at: 9,
        updated_at: 70,
        last_usage: {
          contextWindowUsedTokens: used,
          contextWindowMaxTokens: 10000,
          totalCostUsd: 0.02,
        },
        session_metrics: [{ label: "Cache", value: "80%" }],
        controls: [
          { id: "effort", name: "Effort", category: "thought_level", current: effort, choices: [] },
        ],
      });
    fake.snapshotAll(
      Array.from({ length: 100 }, (_, i) =>
        i === 42
          ? row(6000, "low", "running")
          : wireAgent(`agent-${i}`, { capabilities: ["set_option"] }),
      ),
    );
    expect((await refreshed).size).toBe(100);
    const selected = () => projected.get("agent-42")!;
    const meter = () => {
      const usage = selected().lastUsage!;
      return [
        formatTokenCount(usage.contextWindowUsedTokens!),
        formatContextPercentage(
          (usage.contextWindowUsedTokens! * 100) / usage.contextWindowMaxTokens!,
          "en",
        ),
      ];
    };
    expect(meter()).toEqual(["6k", "60%"]);
    expect(selected()).toMatchObject({
      availableModes: [{ id: "plan", label: "Plan" }],
      thinkingOptionId: "low",
      turn: { startedAt: new Date(10) },
      lastUserMessageAt: new Date(9),
      lastActivityAt: new Date(10),
      sessionMetrics: [{ label: "Cache", value: "80%" }],
      lastUsage: { totalCostUsd: 0.02 },
    });
    const sub = fake.open("agents").handlers;
    sub.delta({ op: "upsert", item: row(8000, "high", "running") });
    expect(selected().thinkingOptionId).toBe("high");
    expect(meter()).toEqual(["8k", "80%"]);
    sub.delta({
      op: "upsert",
      item: wireAgent("agent-2", { last_usage: { contextWindowUsedTokens: 99 } }),
    });
    expect(meter()).toEqual(["8k", "80%"]);
    sub.snapshot(null, { resumed: true });
    sub.delta({ op: "upsert", item: row(2500, "high", "idle") });
    expect(meter()).toEqual(["3k", "25%"]);
    expect(selected().turn.phase).toBe("idle");
    sub.snapshot([wireAgent("agent-42", { session_id: "new" })], { resumed: false });
    expect(selected().lastUsage).toBeUndefined();
    expect(selected().sessionMetrics).toBeUndefined();
    expect(call.mock.calls).toEqual([["provider.list", { probe: false }]]);
  });

  it("matches TS composer, timer and activity through cancellation, model change, resume and finish", async () => {
    const host = "h-status";
    let projected = new Map<string, Agent>();
    feed = createAgentFeed(host, (agents) => (projected = agents))!;
    const fake = createClient();
    feed.connect(fake.client);
    const refreshed = feed.refresh();
    fake.snapshotAll([wireAgent("a")]);
    const initial = projectAgentSnapshot((await refreshed).get("a")!);
    const handlers = fake.open("agents").handlers;
    const fields = (agent: Agent) => {
      const {
        status,
        turn,
        lastUserMessageAt,
        lastActivityAt,
        model,
        currentModeId,
        controls,
        options,
        lastUsage,
        sessionMetrics,
      } = agent;
      return {
        status,
        turn,
        lastUserMessageAt,
        lastActivityAt,
        model,
        currentModeId,
        controls,
        options,
        lastUsage,
        sessionMetrics,
      };
    };
    function compare(status: "running" | "idle", prompt: number, activity: number, model: string) {
      const lastUsage = { totalCostUsd: activity / 100 };
      const sessionMetrics = [{ label: "Cache", value: "80%" }];
      handlers.delta({
        op: "upsert",
        item: wireAgent("a", {
          status,
          model,
          mode: "plan",
          last_user_message_at: prompt,
          last_turn_at: activity,
          updated_at: activity,
          last_usage: lastUsage,
          session_metrics: sessionMetrics,
          controls: [
            {
              id: "speed",
              name: "Speed",
              current: "fast",
              choices: [{ id: "fast", name: "Fast" }],
            },
          ],
        }),
      });
      const reference = normalizeAgentSnapshot(
        {
          ...initial,
          status,
          model,
          currentModeId: "plan",
          activeTurn: undefined,
          lastUserMessageAt: new Date(prompt).toISOString(),
          updatedAt: new Date(activity).toISOString(),
          lastUsage,
          sessionMetrics,
          options: { speed: "fast" },
          controls: [
            {
              type: "select",
              key: "speed",
              label: "Speed",
              choices: [{ value: "fast", label: "Fast" }],
            },
          ],
        },
        host,
      );
      expect(fields(projected.get("a")!)).toEqual(fields(reference));
    }
    compare("running", 10, 10, "sonnet");
    compare("idle", 10, 15, "sonnet");
    compare("idle", 10, 15, "opus");
    handlers.snapshot(null, { resumed: true });
    compare("running", 20, 20, "opus");
    compare("idle", 20, 35, "opus");
  });

  it("clears both agent and workspace badges on mark-read while preserving permission and trust", async () => {
    const host = "h-read";
    let projected = new Map<string, Agent>();
    feed = createAgentFeed(host, (agents) => (projected = agents))!;
    const fake = createClient();
    feed.connect(fake.client);
    const refreshed = feed.refresh();
    const row = wireAgent("a");
    fake.snapshotAll([row, wireAgent("blocked", { workspace_id: "w2", status: "blocked" })]);
    await refreshed;
    const attention = fake.open("attention").handlers;
    const item = { workspace_id: "w1", title: "", created_at: 3 };
    attention.snapshot(
      [
        { ...item, id: "done", kind: "agent_finished", target: "a" },
        {
          ...item,
          id: "permission",
          kind: "permission_pending",
          target: "blocked",
          workspace_id: "w2",
        },
        { ...item, id: "trust", kind: "project_untrusted", target: "p1" },
      ],
      { resumed: false },
    );
    const items = () => {
      const state = subscriptions.read(host, attentionTopic, {});
      if (state.status === "loading" || !state.value) throw new Error("attention unavailable");
      return [...state.value.values()];
    };
    const badge = () =>
      workspaceStatus(
        [row],
        items().filter((i) => i.workspace_id === "w1"),
        [],
      );
    expect(projected.get("a")?.attentionReason).toBe("finished");
    expect(badge()).toBe("attention");
    attention.delta({ op: "remove", id: "done" });
    attention.delta({ op: "remove", id: "done" });
    expect(projected.get("a")).toMatchObject({ requiresAttention: false, attentionReason: null });
    expect(badge()).toBe("done");
    expect(projected.get("blocked")?.attentionReason).toBe("permission");
    expect(items().map((i) => i.id)).toEqual(["permission", "trust"]);
  });

  it("keeps reviews scoped and ignores delayed permission badges after resolution", async () => {
    let projected = new Map<string, Agent>();
    const prompts: string[] = [];
    feed = createAgentFeed("h-reviews", (agents) => {
      const previous = new Set<string>();
      for (const card of projected.get("a1")?.pendingPermissions ?? []) previous.add(card.id);
      for (const card of agents.get("a1")?.pendingPermissions ?? []) {
        if (!previous.has(card.id)) prompts.push(card.id);
      }
      return (projected = agents);
    })!;
    const call = vi.fn(async () => []);
    const fake = createClient(call);
    feed.connect(fake.client);
    const refreshed = feed.refresh();
    const row = (ids: string[]) =>
      wireAgent("a1", {
        status: "blocked",
        pending_permissions: ids.map((id) => ({
          agent_id: "a1",
          request_id: id,
          item_id: id,
          title: "Edit",
          created_at: 1,
          options: [],
          review: {
            agent_id: "a1",
            id,
            index: 1,
            kind: "permission",
            done: false,
            created_at: 1,
            data: { request_id: id, kind: "edit", input: { path: "main.rs" } },
          },
        })),
      });
    fake.snapshotAll([row(["first", "second"]), { ...row(["wrong"]), id: "a2" }]);
    await refreshed;
    const cards = () => projected.get("a1")!.pendingPermissions;
    expect(cards().map((c) => c.id)).toEqual(["first", "second"]);
    expect(cards()[0].input).toEqual({ path: "main.rs" });
    expect(projected.get("a2")!.pendingPermissions).toEqual([]);
    const agents = fake.open("agents").handlers;
    agents.delta({ op: "upsert", item: row(["second"]) });
    expect(cards().map((c) => c.id)).toEqual(["second"]);
    agents.snapshot([row(["newer"])], { resumed: false });
    const late = {
      op: "upsert",
      item: {
        id: "old",
        kind: "permission_pending",
        target: "a1",
        workspace_id: "w1",
        title: "Edit",
        created_at: 1,
      },
    };
    fake.open("attention").handlers.delta(late);
    expect(cards().map((c) => c.id)).toEqual(["newer"]);
    agents.delta({ op: "upsert", item: wireAgent("a1") });
    fake.open("attention").handlers.delta(late);
    expect(cards()).toEqual([]);
    expect(prompts).toEqual(["first", "second", "newer"]);
    expect(call.mock.calls).toEqual([["provider.list", { probe: false }]]);
  });

  it("keeps tabs and turn activity live when an older holder serves basic agent rows", async () => {
    let latest = new Map<string, Agent>();
    feed = createAgentFeed("h-legacy", (agents) => {
      latest = agents;
      return agents;
    })!;
    const fake = createClient();
    fake.source.hasCapability = () => false;
    feed.connect(fake.client);
    const refreshed = feed.refresh();
    fake.snapshotAll([wireAgent("a1", { status: "running" })]);
    const agents = await refreshed;
    expect(agents.get("a1")).toMatchObject({
      workspaceId: "w1",
      status: "running",
      turn: { phase: "open" },
    });
    fake.open("agents").handlers.delta({ op: "upsert", item: wireAgent("a1") });
    expect(latest.get("a1")?.status).toBe("idle");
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

    feed.release();
    expect(fake.subs.every((s) => s.closed)).toBe(true);

    feed.dispose();
    feed = null;
  });
});
