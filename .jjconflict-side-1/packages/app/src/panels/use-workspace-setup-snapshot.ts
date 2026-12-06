// The setup panel's run, kept in the workspace setup store. The TypeScript daemon's builds observe
// `observeWorkspaceSetup`; Rust builds resolve use-workspace-setup-snapshot.rust.ts, which holds the
// `workspace.setup` topic in the subscription store.

import { useEffect, useState } from "react";
import { useHostRuntimeClient } from "@/runtime/host-runtime";
import { useWorkspaceSetupStore } from "@/stores/workspace-setup-store";
import { buildWorkspaceTabPersistenceKey } from "@/workspace-tabs/model";

export function useWorkspaceSetupSnapshot(serverId: string, workspaceId: string, enabled: boolean) {
  const client = useHostRuntimeClient(serverId);
  const key = buildWorkspaceTabPersistenceKey({ serverId, workspaceId });
  const snapshot = useWorkspaceSetupStore((state) => (key ? (state.snapshots[key] ?? null) : null));
  const applySnapshot = useWorkspaceSetupStore((state) => state.applySnapshot);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    if (!client || !enabled) return;
    setError(null);
    const subscription = client.observeWorkspaceSetup(workspaceId);
    const detach = subscription.subscribe({
      snapshot: (response) => {
        applySnapshot({ serverId, workspaceId, snapshot: response.snapshot });
      },
      update: (message) => {
        if (message.type === "workspace_setup_progress")
          applySnapshot({ serverId, workspaceId, snapshot: message.payload });
      },
      error: (failure) => setError(failure instanceof Error ? failure.message : String(failure)),
    });
    return () => {
      detach();
      void subscription
        .release()
        .catch((failure) => console.warn("Failed to release setup observation", failure));
    };
  }, [client, enabled, serverId, applySnapshot, workspaceId]);
  return { snapshot, error };
}
