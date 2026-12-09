// A workspace click without an explicit target returns to the tab the user left focused. Only a
// workspace with no remembered tab (never opened on this device) opens the tab that drives its
// sidebar dot. Restores, history and explicit targets keep their own target
// (navigation.ts).

import { useSessionStore } from "@/stores/session-store";
import {
  selectRememberedFocusedTabId,
  useWorkspaceLayoutStore,
} from "@/stores/workspace-layout-store";
import type { WorkspaceAgentActivity } from "@/utils/workspace-agent-activity";
import { resolveWorkspaceMapKeyByIdentity } from "@/utils/workspace-identity";
import { buildWorkspaceTabPersistenceKey, type WorkspaceTabTarget } from "@/workspace-tabs/model";
import type { WorkspaceTab } from "@/view-models/workspace";

/** The tab as the target the workspace opens: an agent or a terminal. */
export function tabTarget(tab: WorkspaceTab): WorkspaceTabTarget {
  return tab.kind === "agent"
    ? { kind: "agent", agentId: tab.id }
    : { kind: "terminal", terminalId: tab.id };
}

/** Fallback for hosts without a latest-tab descriptor (the TypeScript daemon): the root agent. */
export function drivingAgentTarget(
  activity: WorkspaceAgentActivity | undefined,
): WorkspaceTabTarget | null {
  return activity ? { kind: "agent", agentId: activity.agentId } : null;
}

export function openTargetFor(serverId: string, workspaceId: string): WorkspaceTabTarget | null {
  const session = useSessionStore.getState().sessions[serverId];
  if (!session) return null;
  const workspaceKey = resolveWorkspaceMapKeyByIdentity({
    workspaces: session.workspaces,
    workspaceId,
  });
  // Before the layout hydrates the remembered tab is unknown, and a target now would be deferred
  // and override it once hydration lands.
  if (!useWorkspaceLayoutStore.persist.hasHydrated()) return null;
  const layoutKey = buildWorkspaceTabPersistenceKey({
    serverId,
    workspaceId: workspaceKey ?? workspaceId,
  });
  if (layoutKey && selectRememberedFocusedTabId(useWorkspaceLayoutStore.getState(), layoutKey)) {
    return null;
  }
  const descriptor = session.workspaces.get(workspaceKey ?? workspaceId);
  if (descriptor && descriptor.latestTab !== undefined) {
    return descriptor.latestTab ? tabTarget(descriptor.latestTab) : null;
  }
  return drivingAgentTarget(session.workspaceAgentActivity.get(workspaceKey ?? workspaceId));
}
