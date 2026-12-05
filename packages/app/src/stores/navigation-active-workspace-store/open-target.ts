// The tab a click on a workspace lands on when it names none. It is the workspace's latest active
// tab, the one its sidebar dot is drawn from (`latestActiveTab`, carried on the descriptor). Restores,
// history and explicit targets never use it (`navigation.ts`).

import { useSessionStore } from "@/stores/session-store";
import type { WorkspaceAgentActivity } from "@/utils/workspace-agent-activity";
import { resolveWorkspaceMapKeyByIdentity } from "@/utils/workspace-identity";
import type { WorkspaceTabTarget } from "@/workspace-tabs/model";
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
  const descriptor = session.workspaces.get(workspaceKey ?? workspaceId);
  if (descriptor && descriptor.latestTab !== undefined) {
    return descriptor.latestTab ? tabTarget(descriptor.latestTab) : null;
  }
  return drivingAgentTarget(session.workspaceAgentActivity.get(workspaceKey ?? workspaceId));
}
