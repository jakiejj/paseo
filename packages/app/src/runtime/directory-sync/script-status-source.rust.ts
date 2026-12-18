// Only demanded workspaces hold an inventory. Terminal deltas supply running IDs and exit
// codes without reading the project config or making a call.
import type { Collection } from "@/subscriptions/collection";
import { subscriptionHostKey } from "@/subscriptions/host-key";
import { getTopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";
import { terminalsTopic, workspaceScriptsTopic } from "@/subscriptions/topics";
import type { WireTerminal } from "@/subscriptions/wire";
import { changedScriptWorkspaces, toWorkspaceScripts } from "@/view-models/workspace-scripts";
import type { CreateScriptStatusSource } from "./script-status-source-contract";

const NO_PARAMS = {};
export const createScriptStatusSource: CreateScriptStatusSource = (serverId, client) => {
  const host = subscriptionHostKey(serverId);
  const source = getTopicSource(client);
  const inventories = new Map<string, { release: () => void; names?: string[] }>();
  let terminals: Collection<WireTerminal> | null = null;
  let stopped = false;
  function releaseWorkspace(id: string) {
    const held = inventories.get(id);
    inventories.delete(id);
    held?.release();
  }
  return {
    async fetch(workspaceId) {
      if (stopped || !source?.hasCapability?.("workspace_scripts")) return null;
      const params = { workspace_id: workspaceId };
      let entry = inventories.get(workspaceId);
      if (!entry) {
        entry = { release: subscriptions.acquire(host, workspaceScriptsTopic, params) };
        inventories.set(workspaceId, entry);
      }
      try {
        await subscriptions.whenLive(host, workspaceScriptsTopic, params);
      } catch {
        return null;
      }
      const state = subscriptions.read(host, workspaceScriptsTopic, params);
      if (state.status !== "live" || !terminals || entry !== inventories.get(workspaceId))
        return null;
      entry.names = state.value;
      return toWorkspaceScripts(workspaceId, state.value, terminals.values());
    },
    watch(handlers) {
      const release = subscriptions.acquire(host, terminalsTopic, NO_PARAMS);
      let live = false;
      function project() {
        const state = subscriptions.read(host, terminalsTopic, NO_PARAMS);
        if (state.status !== "live") {
          live = false;
          return;
        }
        const changed =
          terminals && terminals !== state.value
            ? changedScriptWorkspaces(terminals, state.value)
            : new Set<string>();
        terminals = state.value;
        if (!live) {
          live = true;
          handlers.ready();
        }
        for (const [workspaceId, entry] of inventories) {
          const inventory = subscriptions.read(host, workspaceScriptsTopic, {
            workspace_id: workspaceId,
          });
          if (inventory.status !== "live" || !entry.names) continue;
          if (entry.names === inventory.value && !changed.has(workspaceId)) continue;
          entry.names = inventory.value;
          handlers.update({
            workspaceId,
            scripts: toWorkspaceScripts(workspaceId, inventory.value, terminals.values()),
          });
        }
      }
      const unsubscribe = subscriptions.subscribe(project);
      project();
      const ready = subscriptions.whenLive(host, terminalsTopic, NO_PARAMS);
      ready.catch(() => undefined);
      return {
        ready,
        releaseWorkspace,
        release() {
          stopped = true;
          unsubscribe();
          for (const id of inventories.keys()) releaseWorkspace(id);
          release();
          terminals = null;
        },
      };
    },
  };
};
