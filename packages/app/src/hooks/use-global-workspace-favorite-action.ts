import { useCallback } from "react";
import { useActionHandler } from "@/actions";
import { useWorkspaceFavoriteAction } from "@/rust-v2/favorite";
import { useActiveWorkspaceSelection } from "@/stores/navigation-active-workspace-store";
import { useWorkspaceFields } from "@/stores/session-store-hooks";

// The star shortcut on the active workspace. Like the pin shortcut, it belongs to the route
// selection rather than to a sidebar row, so it works when no row is rendered.
export function useGlobalWorkspaceFavoriteAction() {
  const selection = useActiveWorkspaceSelection();
  const serverId = selection?.serverId ?? undefined;
  // The route carries an opaque workspace id; the RPC needs the descriptor id, so project it.
  const descriptor = useWorkspaceFields(
    serverId ?? "",
    selection?.workspaceId ?? "",
    (workspace) => ({ id: workspace.id, favorite: workspace.favorite ?? false }),
  );
  const favorite = useWorkspaceFavoriteAction(
    serverId,
    descriptor?.id,
    descriptor?.favorite ?? false,
  );
  const toggle = favorite?.toggle;

  const handle = useCallback(() => {
    if (!toggle) return { handled: false } as const;
    toggle();
  }, [toggle]);

  useActionHandler("paseo/workspace.favorite", handle, { enabled: toggle !== undefined });
}
