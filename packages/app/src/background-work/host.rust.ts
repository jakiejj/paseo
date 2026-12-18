// Rust builds read agent.tasks from the shared subscription store. The TypeScript host keeps the
// client-owned observe/list implementation in host.ts.
import type { PaseoAgentBackgroundWorkItem } from "@getpaseo/client";
import type { BackgroundTask } from "@paseo-rs/client";
import { getTopicSource } from "@/subscriptions/source";
import { agentsTopic, backgroundWorkTopic } from "@/subscriptions/topics";
import { subscriptions } from "@/subscriptions/store";
import { subscriptionHostKey } from "@/subscriptions/host-key";
import { getHostRuntimeStore } from "@/runtime/host-runtime";
import { createBackgroundWorkModel } from "./model";

interface BackgroundWorkClient {
  getLastServerInfoMessage(): {
    features?: { agentBackgroundWork?: boolean; agentBackgroundWorkStop?: boolean } | null;
  } | null;
  stopAgentBackgroundWork(agentId: string, item: PaseoAgentBackgroundWorkItem): Promise<void>;
}

interface BackgroundWorkHost {
  getClient(): BackgroundWorkClient | null;
  subscribe(listener: () => void): () => void;
}

function hostFor(serverId: string): BackgroundWorkHost {
  const host = getHostRuntimeStore();
  return {
    getClient: () => host.getSnapshot(serverId)?.client ?? null,
    subscribe: (listener) => host.subscribe(serverId, listener),
  };
}

export function createHostBackgroundWorkModel(
  serverId: string,
  agentId: string,
  host: BackgroundWorkHost = hostFor(serverId),
) {
  let client: BackgroundWorkClient | null = null;
  const controls = (items: PaseoAgentBackgroundWorkItem[]) => {
    // COMPAT(agentBackgroundWorkStop): added after v0.15.0, remove after 2027-05-03.
    if (client?.getLastServerInfoMessage()?.features?.agentBackgroundWorkStop === true)
      return items;
    return items.map(({ canStop: _canStop, stopToken: _stopToken, ...item }) => item);
  };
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
    stop: (item) => {
      if (!client) return Promise.reject(new Error("Host disconnected"));
      return client.stopAgentBackgroundWork(agentId, item);
    },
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
          if (client.getLastServerInfoMessage()?.features?.agentBackgroundWork !== true) {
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
