// The Rust daemon's background tasks as the background-work track shows them. The topic
// `agent.tasks` carries the whole list on every change, so the track's model observes the topic in
// the subscription store instead of running its own subscription.

import type { PaseoAgentBackgroundWorkItem } from "@getpaseo/client";
import { subscriptionHostKey } from "@/subscriptions/host-key";
import type { TopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";
import { createBackgroundWorkModel } from "@/background-work/model";
import { agentTasksTopic } from "./topics";
import { callRust } from "./source";
import { backgroundTasksSchema, okResultSchema, type BackgroundTask } from "./wire";

/** The capability an agent record lists when the daemon can report and stop its tasks. */
export const BACKGROUND_TASKS_CAPABILITY = "background_tasks";

export function toBackgroundWorkItem(task: BackgroundTask): PaseoAgentBackgroundWorkItem {
  return {
    id: task.id,
    kind: task.kind,
    description: task.description ?? null,
    command: task.command,
    startedAt: new Date(task.started_at).toISOString(),
    canStop: true,
    stopToken: task.id,
  };
}

/** The model the background-work track renders for one Rust agent. */
export function createRustBackgroundWorkModel(
  serverId: string,
  source: TopicSource,
  agentId: string,
) {
  const params = { id: agentId };
  return createBackgroundWorkModel({
    list: () =>
      callRust(source, "agent.tasks", params, backgroundTasksSchema).then((result) =>
        result.tasks.map(toBackgroundWorkItem),
      ),
    stop: (item) =>
      callRust(source, "agent.task.stop", { id: agentId, task_id: item.id }, okResultSchema).then(
        () => undefined,
      ),
    observe: ({ update, disconnected, failed }) => {
      const host = subscriptionHostKey(serverId);
      if (!subscriptions.getSource(host)) subscriptions.setSource(host, source);
      let last: unknown;
      const read = () => {
        const state = subscriptions.read(host, agentTasksTopic, params);
        if (state === last) return;
        last = state;
        if (state.status === "live") update(state.value.map(toBackgroundWorkItem));
        else if (state.status === "stale") disconnected();
        else if (state.error) failed();
      };
      const unsubscribe = subscriptions.subscribe(read);
      const release = subscriptions.acquire(host, agentTasksTopic, params);
      read();
      return () => {
        unsubscribe();
        release();
      };
    },
  });
}
