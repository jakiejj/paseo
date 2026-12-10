// A workspace pick opens the tab responsible for its Needs input dot. Otherwise it restores the
// last focused tab, falling back to the workspace's activity only on a first visit.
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
  const key = workspaceKey ?? workspaceId;
  const descriptor = session.workspaces.get(key);
  const latestTab = descriptor?.latestTab;
  const activity = session.workspaceAgentActivity.get(key);
  if (latestTab?.status === "needs_input") return tabTarget(latestTab);
  if (latestTab === undefined && activity?.status === "needs_input") {
    return drivingAgentTarget(activity);
  }

  // A first-visit fallback must not replace a remembered tab while layout hydration is pending.
  if (!useWorkspaceLayoutStore.persist.hasHydrated()) return null;
  const layoutKey = buildWorkspaceTabPersistenceKey({
    serverId,
    workspaceId: key,
  });
  if (layoutKey && selectRememberedFocusedTabId(useWorkspaceLayoutStore.getState(), layoutKey)) {
    return null;
  }
  if (latestTab !== undefined) return latestTab ? tabTarget(latestTab) : null;
  return drivingAgentTarget(activity);
}
