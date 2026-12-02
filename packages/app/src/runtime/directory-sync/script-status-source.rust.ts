// Rust builds: script status from `script.list` and the `terminals` topic in the subscription
// store (the workspace feed holds the same entry). The daemon has no script event: a script run is
// a terminal with `script` set, so a script terminal starting, exiting, appearing or going away
// re-lists its workspace's scripts.

import { z } from "zod";
import type { Collection } from "@/subscriptions/collection";
import { subscriptionHostKey } from "@/subscriptions/host-key";
import { getTopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";
import { terminalsTopic } from "@/subscriptions/topics";
import type { WireTerminal } from "@/subscriptions/wire";
import { wireScriptInfo } from "@/subscriptions/wire-pending";
import { changedScriptWorkspaces, toWorkspaceScripts } from "@/view-models/workspace-scripts";
import type { CreateScriptStatusSource } from "./script-status-source-contract";

const NO_PARAMS = {};
const scriptList = z.array(wireScriptInfo);

export const createScriptStatusSource: CreateScriptStatusSource = (serverId, client) => {
  const host = subscriptionHostKey(serverId);
  const source = getTopicSource(client);

  async function fetch(workspaceId: string) {
    if (!source) return null;
    try {
      const listed = scriptList.parse(
        await source.call("script.list", { workspace_id: workspaceId }),
      );
      const state = subscriptions.read(host, terminalsTopic, NO_PARAMS);
      const terminals = state.status === "loading" ? [] : state.value.values();
      return toWorkspaceScripts(workspaceId, listed, terminals);
    } catch {
      return null;
    }
  }

  return {
    fetch,
    watch(handlers) {
      const release = subscriptions.acquire(host, terminalsTopic, NO_PARAMS);
      let seen: Collection<WireTerminal> | null = null;
      let live = false;
      const project = () => {
        const state = subscriptions.read(host, terminalsTopic, NO_PARAMS);
        const wasLive = live;
        live = state.status === "live";
        if (state.status === "loading" || state.value === seen) {
          if (live && !wasLive) handlers.ready();
          return;
        }
        const previous = seen;
        seen = state.value;
        if (live && !wasLive) handlers.ready();
        if (!previous) return;
        for (const workspaceId of changedScriptWorkspaces(previous, state.value)) {
          void fetch(workspaceId).then((scripts) => {
            if (scripts && seen) handlers.update({ workspaceId, scripts });
            return undefined;
          });
        }
      };
      const unsubscribe = subscriptions.subscribe(project);
      project();
      const ready = subscriptions.whenLive(host, terminalsTopic, NO_PARAMS);
      ready.catch(() => undefined);
      return {
        ready,
        release: () => {
          unsubscribe();
          release();
          seen = null;
        },
      };
    },
  };
};
