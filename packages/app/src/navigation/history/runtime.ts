import { router, type Href } from "expo-router";
import { getHostRuntimeStore } from "@/runtime/host-runtime";
import { navigateToWorkspace } from "@/stores/navigation-active-workspace-store";
import { useSessionStore } from "@/stores/session-store";
import { useWorkspaceLayoutStore } from "@/stores/workspace-layout-store";
import { buildHostRootRoute } from "@/utils/host-routes";
import { resolveWorkspaceMapKeyByIdentity } from "@/utils/workspace-identity";
import { buildWorkspaceTabPersistenceKey } from "@/workspace-tabs/model";
import { revealWorkspaceTab } from "@/workspace-tabs/navigation";
import { returnFromSettings } from "@/navigation/settings-navigation";
import {
  getCurrentNavigationPlace,
  isSettingsNavigationPlace,
  type NavigationDirection,
  type NavigationPlace,
} from "./model";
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

function openNavigationPlace(place: NavigationPlace, options: { replace?: boolean } = {}): void {
  if (place.kind === "screen") {
    // Leaving Settings swaps its entry: pushing would stack the target above Settings.
    if (options.replace) router.replace(place.pathname as Href);
    else router.push(place.pathname as Href);
    return;
  }
  navigateToWorkspace({ serverId: place.serverId, workspaceId: place.workspaceId });
  const layoutKey = buildWorkspaceTabPersistenceKey(place);
  if (layoutKey && place.tabId) {
    revealWorkspaceTab(layoutKey, place.tabId);
  }
}

/** Runs `leave` unless the current screen vetoes it, such as Settings with unsaved edits. */
type NavigationLeaveGuard = (leave: () => void) => void;

let leaveGuard: NavigationLeaveGuard | null = null;

/** Lets the current screen confirm before Back or Forward leaves it. Returns the unregister. */
export function setNavigationLeaveGuard(guard: NavigationLeaveGuard): () => void {
  leaveGuard = guard;
  return () => {
    if (leaveGuard === guard) leaveGuard = null;
  };
}

function traverse(direction: NavigationDirection, onUnavailable?: () => void): void {
  const target = navigationHistoryStore.traverse(direction, isNavigationPlaceAvailable);
  if (target) {
    openNavigationPlace(target);
    return;
  }
  const current = getCurrentNavigationPlace(navigationHistoryStore.store.getState().history);
  if (direction === "back" && isSettingsNavigationPlace(current)) {
    returnFromSettings({ kind: "root" });
    return;
  }
  onUnavailable?.();
}

function exit(): void {
  const target = navigationHistoryStore.exitSettings(isNavigationPlaceAvailable);
  if (target) {
    openNavigationPlace(target, { replace: true });
    return;
  }
  returnFromSettings({ kind: "root" });
}

/** Leaves Settings for the last place before it, or the last workspace when there is none. */
export function exitSettingsNow(): void {
  if (leaveGuard) {
    leaveGuard(exit);
    return;
  }
  exit();
}

/** Goes one place Back or Forward; does nothing when there is nowhere to go. */
export function traverseNavigationHistoryNow(
  direction: NavigationDirection,
  onUnavailable?: () => void,
): void {
  const leave = () => traverse(direction, onUnavailable);
  if (leaveGuard) {
    leaveGuard(leave);
    return;
  }
  leave();
}

/** Leaves an unavailable agent or workspace, including a direct link without app history. */
export function backFromUnavailableHostRoute(serverId: string): void {
  traverseNavigationHistoryNow("back", () => {
    if (router.canGoBack()) {
      router.back();
      return;
    }
    router.replace(buildHostRootRoute(serverId));
  });
}
