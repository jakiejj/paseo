// Rust builds read agent.tasks from the shared subscription store. The TypeScript host keeps the
// client-owned observe/list implementation in host.ts.
import type { PaseoAgentBackgroundWorkItem } from "@getpaseo/client";
import type { BackgroundTask } from "@paseo-rs/client";
import { getTopicSource } from "@/subscriptions/source";
import { agentsTopic, backgroundWorkTopic } from "@/subscriptions/topics";
import { subscriptions } from "@/subscriptions/store";
import { subscriptionHostKey } from "@/subscriptions/host-key";
import { createBackgroundWorkModel } from "./model";
import {
  applyBackgroundWorkStopControls,
  backgroundWorkHostFor,
  stopBackgroundWork,
  supportsBackgroundWork,
  type BackgroundWorkClientBase,
  type BackgroundWorkHost,
} from "./host-shared";

export function createHostBackgroundWorkModel(
  serverId: string,
  agentId: string,
  host: BackgroundWorkHost = backgroundWorkHostFor(serverId),
) {
  let client: BackgroundWorkClientBase | null = null;
  const controls = (items: PaseoAgentBackgroundWorkItem[]) =>
    applyBackgroundWorkStopControls(client, items);
  const toBackgroundWorkItems = (tasks: BackgroundTask[]): PaseoAgentBackgroundWorkItem[] =>
    tasks.map((task) => ({
      id: task.id,
      kind: task.kind,
      description: task.description ?? null,
      startedAt: new Date(task.started_at).toISOString(),
      canStop: task.can_stop === true,
      stopToken: task.id,
      ...(task.command ? { command: task.command } : {}),
    }));
  return createBackgroundWorkModel({
    stop: (item) => stopBackgroundWork(client, agentId, item),
    observe: ({ snapshot, update, disconnected, failed }) => {
      let previousStatus: string | undefined;
      let previousTasks: unknown;
      let previousMembership: boolean | undefined;
      const publish = () => {
        const hostKey = subscriptionHostKey(serverId);
        const agents = subscriptions.read(hostKey, agentsTopic, {});
        if (agents.status === "loading") return;
        const exists = agents.value.has(agentId);
        if (previousMembership !== exists) {
          previousMembership = exists;
          if (!exists) {
            previousTasks = undefined;
            previousStatus = "deleted";
            update([]);
            return;
          }
        }
        if (!exists) return;
        const tasks = subscriptions.read(hostKey, backgroundWorkTopic, { id: agentId });
        if (tasks.status === "live") {
          if (previousStatus !== "live" || previousTasks !== tasks.value) {
            previousStatus = "live";
            previousTasks = tasks.value;
            snapshot(controls(toBackgroundWorkItems(tasks.value)));
          }
        } else if (tasks.status === "stale") {
          if (previousStatus !== "stale") disconnected();
          previousStatus = "stale";
          previousTasks = tasks.value;
        } else if (tasks.error && previousStatus !== "error") {
          previousStatus = "error";
          failed();
        }
      };
      const sync = () => {
        const candidate = host.getClient();
        const next = candidate?.getLastServerInfoMessage() ? candidate : null;
        if (next !== client) {
          stopWatching?.();
          stopWatching = undefined;
          releaseTasks?.();
          releaseTasks = undefined;
          releaseAgents?.();
          releaseAgents = undefined;
          client = next;
          previousStatus = undefined;
          previousTasks = undefined;
          previousMembership = undefined;
          disconnected();
          if (!client) return;
          if (!supportsBackgroundWork(client)) {
            failed();
            return;
          }
          // The host's agent feed owns this source. Holding both topics shares the same keyed
          // entries and lets deletion clear the model even if the task topic closes later.
          if (!getTopicSource(client)) {
            failed();
            return;
          }
          releaseAgents = subscriptions.acquire(subscriptionHostKey(serverId), agentsTopic, {});
          releaseTasks = subscriptions.acquire(subscriptionHostKey(serverId), backgroundWorkTopic, {
            id: agentId,
          });
          stopWatching = subscriptions.subscribe(publish);
        }
        publish();
      };
      let releaseAgents: (() => void) | undefined;
      let releaseTasks: (() => void) | undefined;
      let stopWatching: (() => void) | undefined;
      const unsubscribeHost = host.subscribe(sync);
      sync();
      return () => {
        unsubscribeHost();
        stopWatching?.();
        releaseTasks?.();
        releaseAgents?.();
        client = null;
      };
    },
  });
}
