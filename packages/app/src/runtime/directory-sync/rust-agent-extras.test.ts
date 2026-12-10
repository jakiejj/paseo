import { DaemonRpcError } from "@getpaseo/client/internal/daemon-client";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { TopicSource } from "@/subscriptions/source";
import type { WireAgent, WirePendingPermission } from "@/subscriptions/wire";
import { RustAgentExtras } from "./rust-agent-extras";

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

function agents(...list: WireAgent[]): ReadonlyMap<string, WireAgent> {
  return new Map(list.map((a) => [a.id, a]));
}

const option = (current: string) => ({
  id: "effort",
  name: "Effort",
  type: "select",
  current,
  choices: [{ id: "low", name: "Low" }],
});

function createSource(answers: Record<string, (params: unknown) => unknown>) {
  const calls: { method: string; params: unknown }[] = [];
  const listeners = new Set<(method: string, params: unknown) => void>();
  const source: TopicSource = {
    subscribe: () => ({ close: () => {} }),
    call(method, params) {
      calls.push({ method, params });
      const answer = answers[method];
      return answer ? Promise.resolve(answer(params)) : Promise.reject(new Error(method));
    },
    onCalled(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  };
  const emitCalled = (method: string, params: unknown) => {
    for (const listener of listeners) listener(method, params);
  };
  return { source, calls, listeners, emitCalled };
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

let extras: RustAgentExtras | null = null;
afterEach(() => {
  vi.useRealTimers();
  extras?.dispose();
  extras = null;
});

describe("RustAgentExtras", () => {
  it("fetches pending permissions when an agent blocks and drops them once answered", async () => {
    let pending: WirePendingPermission[] = [];
    const fake = createSource({
      "provider.list": () => [],
      "agent.permissions": () => pending,
      "agent.timeline.page": () => ({ items: [], has_more: false }),
    });
    const onChange = vi.fn();
    extras = new RustAgentExtras(fake.source, onChange);
    extras.sync(agents(wireAgent("a1")));
    await settle();
    expect(extras.get("a1").pendingPermissions).toEqual([]);

    pending = [
      {
        agent_id: "a1",
        request_id: "r1",
        item_id: "i1",
        title: "Run tests",
        created_at: 3,
        options: [{ id: "yes", kind: "allow_once", name: "Allow" }],
      },
    ];
    extras.sync(agents(wireAgent("a1", { status: "blocked", updated_at: 3 })));
    await settle();
    const first = extras.get("a1").pendingPermissions;
    expect(first.map((r) => r.id)).toEqual(["r1"]);
    expect(onChange).toHaveBeenCalled();
    expect(extras.get("a1")).toBe(extras.get("a1"));

    pending = [];
    extras.sync(agents(wireAgent("a1", { status: "running", updated_at: 4 })));
    await settle();
    expect(extras.get("a1").pendingPermissions).toEqual([]);
  });

  const permission = (agentId: string): WirePendingPermission => ({
    agent_id: agentId,
    request_id: "request-" + agentId,
    item_id: "item-" + agentId,
    title: "Review changes",
    created_at: 4,
    options: [{ id: "yes", kind: "allow_once", name: "Allow" }],
  });

  it("shows an approval while another pending agent's timeline is still loading", async () => {
    const delayed = Promise.withResolvers<unknown>();
    const fake = createSource({
      "provider.list": () => [],
      "agent.permissions": () => [permission("a1"), permission("a2")],
      "agent.timeline.page": (params) =>
        (params as { id: string }).id === "a2" ? delayed.promise : { items: [], has_more: false },
    });
    extras = new RustAgentExtras(fake.source, () => {});
    extras.sync(agents(wireAgent("a1"), wireAgent("a2")));
    await settle();
    expect(extras.get("a1").pendingPermissions.map((request) => request.id)).toEqual([
      "request-a1",
    ]);
    delayed.resolve(null);
  });

  it("refreshes cards when permission attention changes without an agent upsert", async () => {
    let pending: WirePendingPermission[] = [];
    const fake = createSource({ "provider.list": () => [], "agent.permissions": () => pending });
    extras = new RustAgentExtras(fake.source, () => {});
    const directory = agents(wireAgent("a1"));
    extras.sync(directory);
    await settle();

    pending = [permission("a1")];
    const attention = new Map([
      [
        "attention",
        {
          id: "attention",
          target: "a1",
          kind: "permission_pending",
          title: "Review changes",
          workspace_id: "w1",
          created_at: 4,
        },
      ],
    ]);
    extras.sync(directory, attention);
    await settle();
    expect(extras.get("a1").pendingPermissions.map((request) => request.id)).toEqual([
      "request-a1",
    ]);

    pending = [];
    extras.sync(directory, new Map());
    await settle();
    expect(extras.get("a1").pendingPermissions).toEqual([]);
  });

  it("dates an open turn from the status change and forgets it when the turn ends", () => {
    const fake = createSource({ "provider.list": () => [], "agent.permissions": () => [] });
    extras = new RustAgentExtras(fake.source, () => {});
    extras.sync(agents(wireAgent("a1")));
    expect(extras.get("a1").lastUserMessageAt).toBeUndefined();
    extras.sync(agents(wireAgent("a1", { status: "running", updated_at: 50 })));
    expect(extras.get("a1").lastUserMessageAt).toBe(50);
    // Still the same turn: a later upsert keeps the start.
    extras.sync(agents(wireAgent("a1", { status: "running", updated_at: 60, title: "t" })));
    expect(extras.get("a1").lastUserMessageAt).toBe(50);
    extras.sync(agents(wireAgent("a1", { status: "idle", updated_at: 70 })));
    expect(extras.get("a1").lastUserMessageAt).toBeUndefined();
  });

  it("loads provider modes and session options, refetching options after set_option", async () => {
    let effort = "low";
    const fake = createSource({
      "provider.list": () => [{ id: "claude", modes: [{ id: "plan", name: "Plan" }] }],
      "agent.permissions": () => [],
      "agent.options.list": () => ({ options: [option(effort)] }),
    });
    extras = new RustAgentExtras(fake.source, () => {});
    const agent = wireAgent("a1", { capabilities: ["set_option"] });
    extras.sync(agents(agent, wireAgent("a2")));
    extras.loadOptions(agent);
    await settle();
    expect(extras.get("a1").providerModes?.map((m) => m.id)).toEqual(["plan"]);
    expect(extras.get("a1").options?.[0]?.current).toBe("low");
    expect(extras.get("a2").options).toBeUndefined();
    expect(fake.calls.filter((c) => c.method === "agent.options.list")).toHaveLength(1);

    effort = "high";
    fake.emitCalled("agent.set_option", { id: "a1", option_id: "effort", value: "high" });
    await settle();
    expect(extras.get("a1").options?.[0]?.current).toBe("high");

    // Agents without options are not refetched.
    fake.emitCalled("agent.set_option", { id: "a2" });
    await settle();
    expect(fake.calls.filter((c) => c.method === "agent.options.list")).toHaveLength(2);
  });

  it("keeps the options of the latest change when an older answer arrives after it", async () => {
    const answers: ((value: unknown) => void)[] = [];
    const fake = createSource({ "provider.list": () => [], "agent.permissions": () => [] });
    const call = fake.source.call;
    fake.source.call = (method, params) =>
      method === "agent.options.list"
        ? new Promise((resolve) => answers.push(resolve))
        : call(method, params);
    extras = new RustAgentExtras(fake.source, () => {});
    const agent = wireAgent("a1", { capabilities: ["set_option"] });
    extras.sync(agents(agent));
    extras.loadOptions(agent);
    answers[0]?.({ options: [option("low")] });
    await settle();

    fake.emitCalled("agent.set_option", { id: "a1", option_id: "effort", value: "medium" });
    fake.emitCalled("agent.set_option", { id: "a1", option_id: "effort", value: "high" });
    // The daemon answers the second refetch first.
    answers[2]?.({ options: [option("high")] });
    await settle();
    answers[1]?.({ options: [option("medium")] });
    await settle();

    expect(extras.get("a1").options?.[0]?.current).toBe("high");
  });

  it.each([true, false])(
    "retries a refused options request once (recovery: %s)",
    async (recovers) => {
      vi.useFakeTimers();
      const error = new DaemonRpcError({ requestId: "1", error: "busy", code: "limit_exceeded" });
      const list = vi.fn<() => Promise<unknown>>().mockRejectedValue(error);
      if (recovers) {
        list.mockRejectedValueOnce(error).mockResolvedValueOnce({ options: [option("low")] });
      }
      const fake = createSource({ "agent.options.list": list });
      extras = new RustAgentExtras(fake.source, () => {});
      const agent = wireAgent("a1", { capabilities: ["set_option"] });
      extras.sync(agents(agent));
      extras.loadOptions(agent);
      expect(list).toHaveBeenCalledTimes(1);
      await vi.runAllTimersAsync();
      expect(list).toHaveBeenCalledTimes(2);
      expect(extras.get("a1").options?.[0]?.current).toBe(recovers ? "low" : undefined);
    },
  );

  it("stops following calls on dispose", () => {
    const fake = createSource({});
    extras = new RustAgentExtras(fake.source, () => {});
    expect(fake.listeners.size).toBe(1);
    extras.dispose();
    expect(fake.listeners.size).toBe(0);
  });
});
