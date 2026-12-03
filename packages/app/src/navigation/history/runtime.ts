import { router, type Href } from "expo-router";
import { getHostRuntimeStore } from "@/runtime/host-runtime";
import { navigateToWorkspace } from "@/stores/navigation-active-workspace-store";
import { useSessionStore } from "@/stores/session-store";
import { useWorkspaceLayoutStore } from "@/stores/workspace-layout-store";
import { resolveWorkspaceMapKeyByIdentity } from "@/utils/workspace-identity";
import { buildWorkspaceTabPersistenceKey } from "@/workspace-tabs/model";
import { revealWorkspaceTab } from "@/workspace-tabs/navigation";
import type { NavigationDirection, NavigationPlace } from "./model";
import { navigationHistoryStore } from "./store";

function isHostKnown(serverId: string): boolean {
  return getHostRuntimeStore()
    .getHosts()
    .some((host) => host.serverId === serverId);
}

function isWorkspacePlaceAvailable(
  place: Extract<NavigationPlace, { kind: "workspace" }>,
): boolean {
  const snapshot = getHostRuntimeStore().getSnapshot(place.serverId);
  if (snapshot?.connectionStatus !== "online") return false;

  const session = useSessionStore.getState().sessions[place.serverId];
  const workspaceKey = resolveWorkspaceMapKeyByIdentity({
    workspaces: session?.workspaces,
    workspaceId: place.workspaceId,
  });
  if (!workspaceKey) return false;
  if (place.tabId === null) return true;

  const layoutKey = buildWorkspaceTabPersistenceKey(place);
  if (!layoutKey) return false;
  const tab = useWorkspaceLayoutStore
    .getState()
    .getWorkspaceTabs(layoutKey)
    .find((candidate) => candidate.tabId === place.tabId);
  if (!tab) return false;
  if (tab.target.kind === "agent") {
    const agent = session?.agents.get(tab.target.agentId);
    return !agent?.archivedAt;
  }
  return true;
}

export function isNavigationPlaceAvailable(place: NavigationPlace): boolean {
  if (place.kind === "workspace") return isWorkspacePlaceAvailable(place);
  return place.serverId === null || isHostKnown(place.serverId);
}

function openNavigationPlace(place: NavigationPlace): void {
  if (place.kind === "screen") {
    router.push(place.pathname as Href);
    return;
  }
  navigateToWorkspace({ serverId: place.serverId, workspaceId: place.workspaceId });
  const layoutKey = buildWorkspaceTabPersistenceKey(place);
  if (layoutKey && place.tabId) {
    revealWorkspaceTab(layoutKey, place.tabId);
  }
}

/** Goes one place Back or Forward. Returns false when there is nowhere to go. */
export function traverseNavigationHistoryNow(direction: NavigationDirection): boolean {
  const target = navigationHistoryStore.traverse(direction, isNavigationPlaceAvailable);
  if (!target) return false;
  openNavigationPlace(target);
  return true;
}
