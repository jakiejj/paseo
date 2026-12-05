// The tab a workspace opens on when the user picks it from the sidebar or command center and names
// no tab. The tab is the root agent whose state drives the workspace's dot, so the tab matches the
// dot the user clicked. Restores, history and explicit targets never use it (`navigation.ts`).

import { useSessionStore } from "@/stores/session-store";
import type { WorkspaceAgentActivity } from "@/utils/workspace-agent-activity";
import { resolveWorkspaceMapKeyByIdentity } from "@/utils/workspace-identity";
import type { WorkspaceTabTarget } from "@/workspace-tabs/model";

/** Null when no root agent drives the workspace (empty, or terminal-only): the remembered tab stays. */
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
  return drivingAgentTarget(session.workspaceAgentActivity.get(workspaceKey ?? workspaceId));
}
