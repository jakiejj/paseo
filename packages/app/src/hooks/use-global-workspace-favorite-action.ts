import { useActionHandler } from "@/actions";
import { isRustDaemonAdapterBuild } from "@/rust-host/adapter-build";
import { useActiveWorkspaceSelection } from "@/stores/navigation-active-workspace-store";
import { useSessionStore } from "@/stores/session-store";
import { selectWorkspace, selectWorkspaceStructure } from "@/stores/session-store-hooks/selectors";
import { useSidebarViewStore } from "@/stores/sidebar-view-store";

export function useGlobalWorkspaceFavoriteAction() {
  const selection = useActiveWorkspaceSelection();
  // Keep saved keybindings. Resolve the group on demand even when the sidebar is hidden.
  useActionHandler(
    "paseo/workspace.favorite",
    () => {
      if (!selection) return { handled: false };
      const state = useSessionStore.getState();
      const { serverId, workspaceId } = selection;
      const workspace = selectWorkspace(state, serverId, workspaceId);
      if (!workspace?.projectId) return { handled: false };
      const { projects } = selectWorkspaceStructure(state, Object.keys(state.sessions));
      const project = projects.find((p) => p.workspaceKeys.includes(`${serverId}:${workspace.id}`));
      if (!project) return { handled: false };
      useSidebarViewStore.getState().toggleProjectFavorite(project.aliases);
    },
    { enabled: isRustDaemonAdapterBuild && !!selection },
  );
}
