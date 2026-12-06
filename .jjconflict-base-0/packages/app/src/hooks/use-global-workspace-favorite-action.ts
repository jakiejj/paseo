import { useCallback } from "react";
import { useKeyboardActionHandler } from "@/hooks/use-keyboard-action-handler";
import type { KeyboardActionId } from "@/keyboard/keyboard-action-dispatcher";
import { useWorkspaceFavoriteAction } from "@/rust-v2/favorite";
import { useActiveWorkspaceSelection } from "@/stores/navigation-active-workspace-store";
import { useWorkspaceFields } from "@/stores/session-store-hooks";

const WORKSPACE_FAVORITE_ACTIONS: readonly KeyboardActionId[] = ["workspace.favorite"];

// The star shortcut on the active workspace. Like the pin shortcut, it belongs to the route
// selection rather than to a sidebar row, so it works when no row is rendered.
export function useGlobalWorkspaceFavoriteAction() {
  const selection = useActiveWorkspaceSelection();
  const serverId = selection?.serverId ?? undefined;
  // The route carries an opaque workspace id; the RPC needs the descriptor id, so project it.
  const descriptorId = useWorkspaceFields(
    serverId ?? "",
    selection?.workspaceId ?? "",
    (workspace) => workspace.id,
  );
  const favorite = useWorkspaceFavoriteAction(serverId, descriptorId ?? undefined);
  const toggle = favorite?.toggle;

  const handle = useCallback(() => {
    if (!toggle) return false;
    toggle();
    return true;
  }, [toggle]);

  useKeyboardActionHandler({
    handlerId: "workspace-favorite-global",
    actions: WORKSPACE_FAVORITE_ACTIONS,
    enabled: toggle !== undefined,
    priority: 0,
    handle,
  });
}
