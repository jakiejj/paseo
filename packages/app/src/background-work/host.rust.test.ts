import { afterEach, expect, test } from "vitest";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";
import { subscriptionHostKey } from "@/subscriptions/host-key";
import { createHostBackgroundWorkModel } from "./host.rust";

const hostIds: string[] = [];

function fakeSource() {
  const opened: Array<{
    topic: string;
    params: unknown;
    handlers: TopicHandlers;
    closed: boolean;
  }> = [];
  const source: TopicSource = {
    subscribe(topic, params, handlers) {
      const item = { topic, params, handlers, closed: false };
      opened.push(item);
      return { close: () => (item.closed = true) };
    },
    call: async () => null,
  };
  return { source, opened };
}

const agent = {
  id: "agent-a",
  workspace_id: "workspace-a",
  provider: "claude",
  title: "Agent",
  status: "running",
  capabilities: ["background_tasks"],
  archived: false,
  created_at: 1,
  updated_at: 1,
};
const task = {
  id: "task-a",
  kind: "shell",
  description: "sleep",
  started_at: 1_767_225_600_000,
  can_stop: true,
  command: "sleep",
};
const item = {
  id: "task-a",
  kind: "shell",
  description: "sleep",
  startedAt: new Date(task.started_at).toISOString(),
  canStop: true,
  stopToken: "task-a",
  command: "sleep",
};

afterEach(() => {
  for (const hostId of hostIds.splice(0))
    subscriptions.setSource(subscriptionHostKey(hostId), null);
});

test("shares the agent.tasks value topic, uses its snapshot, and clears on agent deletion", () => {
  const hostId = "background-work-snapshot-test";
  hostIds.push(hostId);
  const hostKey = subscriptionHostKey(hostId);
  const { source, opened } = fakeSource();
  subscriptions.setSource(hostKey, source);
  let lists = 0;
  const client = {
    getLastServerInfoMessage: () => ({
      features: { agentBackgroundWork: true, agentBackgroundWorkStop: true },
    }),
    rustTopicSource: () => source,
    listAgentBackgroundWork: async () => {
      lists++;
      return [];
    },
    stopAgentBackgroundWork: async () => {},
  };
  const host = { getClient: () => client, subscribe: () => () => {} };
  const model = createHostBackgroundWorkModel(hostId, agent.id, host);
  const seen: unknown[] = [];
  const release = model.subscribe(() => seen.push(model.getSnapshot()));

  const taskSub = opened.find((sub) => sub.topic === "agent.tasks");
  const agentsSub = opened.find((sub) => sub.topic === "agents");
  expect(taskSub?.params).toEqual({ id: agent.id });
  expect(taskSub).toBeDefined();
  expect(agentsSub).toBeDefined();
  expect(opened.filter((sub) => sub.topic === "agent.tasks")).toHaveLength(1);
  expect(opened.filter((sub) => sub.topic === "agents")).toHaveLength(1);
  // Resolve the task topic before the agent directory to exercise ordering without losing it.
  taskSub?.handlers.snapshot([task], { resumed: false });
  agentsSub?.handlers.snapshot([agent], { resumed: false });
  expect(model.getSnapshot()).toEqual({ status: "ready", items: [item] });
  expect(lists).toBe(0);
  expect(seen.filter((state) => (state as { status: string }).status === "ready")).toHaveLength(1);

  agentsSub?.handlers.delta({ op: "remove", id: agent.id });
  expect(model.getSnapshot()).toEqual({ status: "ready", items: [] });
  taskSub?.handlers.delta([{ ...task, id: "late-task" }]);
  expect(model.getSnapshot()).toEqual({ status: "ready", items: [] });
  release();
  expect(opened.filter((sub) => !sub.closed)).toHaveLength(0);
});

test("uses one keyed topic subscription for multiple observers", () => {
  const hostId = "background-work-shared-test";
  hostIds.push(hostId);
  const hostKey = subscriptionHostKey(hostId);
  const { source, opened } = fakeSource();
  subscriptions.setSource(hostKey, source);
  const client = {
    getLastServerInfoMessage: () => ({ features: { agentBackgroundWork: true } }),
    rustTopicSource: () => source,
    stopAgentBackgroundWork: async () => {},
  };
  const host = { getClient: () => client, subscribe: () => () => {} };
  const first = createHostBackgroundWorkModel(hostId, agent.id, host);
  const second = createHostBackgroundWorkModel(hostId, agent.id, host);
  const releaseFirst = first.subscribe(() => {});
  const releaseSecond = second.subscribe(() => {});
  expect(opened.filter((sub) => sub.topic === "agent.tasks")).toHaveLength(1);
  releaseFirst();
  expect(opened.filter((sub) => sub.topic === "agent.tasks" && !sub.closed)).toHaveLength(1);
  releaseSecond();
  expect(opened.filter((sub) => !sub.closed)).toHaveLength(0);
});

test("keeps task state through reconnect resume and maps can_stop deltas", () => {
  const hostId = "background-work-resume-test";
  hostIds.push(hostId);
  const hostKey = subscriptionHostKey(hostId);
  const { source, opened } = fakeSource();
  subscriptions.setSource(hostKey, source);
  const client = {
    getLastServerInfoMessage: () => ({
      features: { agentBackgroundWork: true, agentBackgroundWorkStop: true },
    }),
    rustTopicSource: () => source,
    stopAgentBackgroundWork: async () => {},
  };
  const host = { getClient: () => client, subscribe: () => () => {} };
  const model = createHostBackgroundWorkModel(hostId, agent.id, host);
  const release = model.subscribe(() => {});
  let taskSub = opened.find((sub) => sub.topic === "agent.tasks");
  let agentsSub = opened.find((sub) => sub.topic === "agents");
  taskSub?.handlers.snapshot([task], { resumed: false });
  agentsSub?.handlers.snapshot([agent], { resumed: false });
  expect(model.getSnapshot()).toEqual({ status: "ready", items: [item] });

  subscriptions.setSource(hostKey, null);
  expect(model.getSnapshot().status).toBe("stale");
  subscriptions.setSource(hostKey, source);
  taskSub = opened.find((sub) => sub.topic === "agent.tasks" && !sub.closed);
  agentsSub = opened.find((sub) => sub.topic === "agents" && !sub.closed);
  taskSub?.handlers.snapshot([], { resumed: true });
  agentsSub?.handlers.snapshot([], { resumed: true });
  expect(model.getSnapshot()).toEqual({ status: "ready", items: [item] });

  taskSub?.handlers.delta([{ ...task, can_stop: false }]);
  expect(model.getSnapshot().items).toEqual([{ ...item, canStop: false }]);
  release();
});
