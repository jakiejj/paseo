// Rust builds: the setup panel's run from the `workspace.setup` topic in the subscription store,
// mapped through view-models/workspace-setup.ts. The worktree path and branch come from the
// `workspaces` topic the workspace feed already holds.

import { useEffect, useState } from "react";
import { subscriptionHostKey } from "@/subscriptions/host-key";
import { subscriptions, type TopicState } from "@/subscriptions/store";
import { workspaceSetupTopic, workspacesTopic } from "@/subscriptions/topics";
import { useWorkspaceSetupStore } from "@/stores/workspace-setup-store";
import { toSetupSnapshot } from "@/view-models/workspace-setup";
import { buildWorkspaceTabPersistenceKey } from "@/workspace-tabs/model";

const NO_PARAMS = {};

function valueOf<T>(state: TopicState<T>): T | undefined {
  return state.status === "loading" ? undefined : state.value;
}

export function useWorkspaceSetupSnapshot(serverId: string, workspaceId: string, enabled: boolean) {
  const key = buildWorkspaceTabPersistenceKey({ serverId, workspaceId });
  const snapshot = useWorkspaceSetupStore((state) => (key ? (state.snapshots[key] ?? null) : null));
  const applySnapshot = useWorkspaceSetupStore((state) => state.applySnapshot);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    if (!serverId || !workspaceId || !enabled) return;
    setError(null);
    const host = subscriptionHostKey(serverId);
    const params = { workspace_id: workspaceId };
    const release = [
      subscriptions.acquire(host, workspaceSetupTopic, params),
      subscriptions.acquire(host, workspacesTopic, NO_PARAMS),
    ];
    let last: readonly unknown[] = [];
    const project = () => {
      const state = subscriptions.read(host, workspaceSetupTopic, params);
      if (state.status !== "live") {
        if (state.error) setError(state.error.message);
        return;
      }
      setError(null);
      const workspace = valueOf(subscriptions.read(host, workspacesTopic, NO_PARAMS))?.get(
        workspaceId,
      );
      const next = [state.value, workspace];
      if (next.every((value, i) => value === last[i])) return;
      last = next;
      applySnapshot({
        serverId,
        workspaceId,
        snapshot: state.value ? toSetupSnapshot(state.value, workspace) : null,
      });
    };
    const unsubscribe = subscriptions.subscribe(project);
    project();
    return () => {
      unsubscribe();
      for (const done of release) done();
    };
  }, [enabled, serverId, applySnapshot, workspaceId]);
  return { snapshot, error };
}
