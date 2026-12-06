// The TypeScript daemon's script status: `script_status_update` events and `listWorkspaceScripts`.
// Rust builds resolve script-status-source.rust.ts instead.

import type { CreateScriptStatusSource } from "./script-status-source-contract";

export const createScriptStatusSource: CreateScriptStatusSource = (_serverId, client) => ({
  watch(handlers) {
    const subscription = client.observeEvents(["script_status_update"]);
    subscription.subscribe({
      snapshot: () => handlers.ready(),
      update: (message) => {
        if (message.type === "script_status_update") handlers.update(message.payload);
      },
    });
    return {
      ready: subscription.ready,
      release: () => void subscription.release().catch(() => undefined),
    };
  },
  async fetch(workspaceId) {
    const result = await client.listWorkspaceScripts(workspaceId);
    return result.error || !result.scripts ? null : result.scripts;
  },
});
