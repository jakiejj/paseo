// Rust builds: the workspace header's split button runs jj actions (rust-v2/jj/workspace-actions)
// instead of the git ones. Archive still comes from the shared git actions, which own its
// confirmation and redirect.

import { useMemo } from "react";
import { GIT_ACTION_ICONS } from "@/git/action-icons";
import { GitActionsSplitButton } from "@/git/actions-split-button";
import { selectGitActionsWorkspace } from "@/git/actions-workspace";
import { useSessionStore } from "@/stores/session-store";
import { useGitActions } from "@/git/use-actions";
import { useJjWorkspaceActions } from "@/rust-v2/jj/workspace-actions";

interface WorkspaceActionsProps {
  serverId: string;
  workspaceId: string;
  cwd: string;
}

export function WorkspaceActions({ serverId, workspaceId, cwd }: WorkspaceActionsProps) {
  const projectId = useSessionStore(
    (state) =>
      selectGitActionsWorkspace(state, { serverId, workspaceId, workspaceDirectory: cwd })
        ?.projectId,
  );
  const { gitActions } = useGitActions({ serverId, workspaceId, cwd, icons: GIT_ACTION_ICONS });
  const archive = useMemo(
    () => gitActions.menu.find((action) => action.id === "archive-workspace") ?? null,
    [gitActions.menu],
  );
  const { actions, sheet, onMenuOpenChange } = useJjWorkspaceActions(
    serverId,
    workspaceId,
    archive,
    projectId,
  );
  return (
    <>
      <GitActionsSplitButton gitActions={actions} onMenuOpenChange={onMenuOpenChange} />
      {sheet}
    </>
  );
}
