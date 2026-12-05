import { describe, expect, it, vi } from "vitest";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";

vi.mock("@/subscriptions/host-key", () => ({
  subscriptionHostKey: (serverId: string) => `cluster/${serverId}`,
}));

import { createRustBackgroundWorkModel, toBackgroundWorkItem } from "./background-tasks";

const task = {
  id: "t1",
  kind: "shell",
  command: "npm run dev",
  cwd: "/repo",
  started_at: Date.UTC(2026, 0, 2, 3, 4, 5),
};

function createSource() {
  const opened: TopicHandlers[] = [];
  const calls: Array<{ method: string; params: unknown }> = [];
  let callResult: unknown = null;
  const source: TopicSource = {
    subscribe(_topic, _params, handlers) {
      opened.push(handlers);
      return { close: () => {} };
    },
    call(method, params) {
      calls.push({ method, params });
      return Promise.resolve(callResult);
    },
  };
  return {
    source,
    opened,
    calls,
    setCallResult(value: unknown) {
      callResult = value;
    },
  };
}

describe("toBackgroundWorkItem", () => {
  it("maps a task to the background-work item shape", () => {
    expect(toBackgroundWorkItem(task)).toEqual({
      id: "t1",
      kind: "shell",
      description: null,
      command: "npm run dev",
      startedAt: "2026-01-02T03:04:05.000Z",
      canStop: true,
      stopToken: "t1",
    });
  });

  it("keeps the description when the task has one", () => {
    expect(toBackgroundWorkItem({ ...task, description: "Dev server" }).description).toBe(
      "Dev server",
    );
  });
});

describe("createRustBackgroundWorkModel", () => {
  it("reaches the snapshot from the topic and replaces items on a delta", () => {
    const { source, opened } = createSource();
    subscriptions.setSource("cluster/srv", source);
    const model = createRustBackgroundWorkModel("srv", source, "agt");
    const unsubscribe = model.subscribe(() => {});

    expect(opened).toHaveLength(1);
    opened[0]?.snapshot([task], { resumed: false });
    expect(model.getSnapshot().status).toBe("ready");
    expect(model.getSnapshot().items?.map((item) => item.id)).toEqual(["t1"]);

    opened[0]?.delta([{ ...task, id: "t2" }]);
    expect(model.getSnapshot().items?.map((item) => item.id)).toEqual(["t2"]);

    unsubscribe();
    subscriptions.setSource("cluster/srv", null);
  });

  it("stops a task through agent.task.stop with the agent and task ids", async () => {
    const { source, opened, calls, setCallResult } = createSource();
    subscriptions.setSource("cluster/srv", source);
    const model = createRustBackgroundWorkModel("srv", source, "agt");
    const unsubscribe = model.subscribe(() => {});
    opened[0]?.snapshot([task], { resumed: false });
    setCallResult({ ok: true });

    await model.stopItem(toBackgroundWorkItem(task));

    expect(calls).toEqual([{ method: "agent.task.stop", params: { id: "agt", task_id: "t1" } }]);
    unsubscribe();
    subscriptions.setSource("cluster/srv", null);
  });
});
