import { useEffect } from "react";
import { router, type Href } from "expo-router";
import {
  useIsStartupIndexRoute,
  useRouteLocationSelector,
  type RouteLocation,
} from "@/navigation/route-location";
import { openPluginNotification } from "@/plugins/notification-open";
import { pluginRegistry } from "@/plugins/registry";
import { getHostRuntimeStore, useHostRegistryStatus } from "@/runtime/host-runtime";
import {
  navigateToWorkspace,
  useIsLastWorkspaceSelectionHydrated,
} from "@/stores/navigation-active-workspace-store";
import { useSidebarViewStore } from "@/stores/sidebar-view-store";
import { navigateToAgent } from "@/utils/navigate-to-agent";
// FORK(hidden-items): Upstream: none.
import { revealHiddenOnOpen } from "@/rust-v2/reveal-hidden";
import { clearSettingsSidebarVisit } from "@/navigation/settings-presentation/session";
import { createNotificationOpenRouter } from "../model";
import { createNotificationOpenSource } from "../source";

let ready = false;
const waiters = new Set<() => void>();

function navigateFromNotification(route: string): void {
  if (!route.startsWith("/settings")) {
    clearSettingsSidebarVisit();
    if (router.canDismiss()) {
      router.dismissAll();
    }
    router.replace(route as Href);
    return;
  }
  router.navigate(route as Href);
}

const notificationRouter = createNotificationOpenRouter({
  source: createNotificationOpenSource(),
  // FORK(hidden-items): a notification's agent or workspace shows from then on. Upstream: none.
  openAgent: (target) => {
    revealHiddenOnOpen(target);
    navigateToAgent({ ...target, pin: true });
  },
  openTerminal: ({ serverId, workspaceId, terminalId }) => {
    revealHiddenOnOpen({ serverId, workspaceId });
    navigateToWorkspace({
      serverId,
      workspaceId,
      target: { kind: "terminal", terminalId },
    });
  },
  openPlugin: (target) =>
    openPluginNotification(target, {
      registry: pluginRegistry,
      openAgent: (agentTarget) => {
        revealHiddenOnOpen(agentTarget);
        return navigateToAgent({ ...agentTarget, pin: true });
      },
      openWorkspace: (workspaceTarget) => {
        revealHiddenOnOpen(workspaceTarget);
        return navigateToWorkspace(workspaceTarget);
      },
      openRoute: navigateFromNotification,
      isHostRegistered: (targetServerId) =>
        getHostRuntimeStore()
          .getHosts()
          .some((host) => host.serverId === targetServerId),
      focusHost: (targetServerId) => useSidebarViewStore.getState().focusHost(targetServerId),
    }),
  openRoute: (route) => {
    if (!route.startsWith("/settings")) {
      clearSettingsSidebarVisit();
    }
    router.navigate(route as Href);
  },
  whenReadyToNavigate: () =>
    ready
      ? Promise.resolve()
      : new Promise<void>((resolve) => {
          waiters.add(resolve);
        }),
});

function selectHasRootNavigation(location: RouteLocation): boolean {
  return location.rootRouteKey !== null;
}

export function NotificationOpenRouter({ startupBlocked }: { startupBlocked: boolean }) {
  const hasRootNavigation = useRouteLocationSelector(selectHasRootNavigation);
  const atStartupIndex = useIsStartupIndexRoute();
  const registryStatus = useHostRegistryStatus();
  const selectionHydrated = useIsLastWorkspaceSelectionHydrated();
  // Index routes redirect during startup. Let their final leaf commit before dispatching a tap.
  const canNavigate = Boolean(
    hasRootNavigation &&
    registryStatus === "ready" &&
    selectionHydrated &&
    !startupBlocked &&
    !atStartupIndex,
  );
  useEffect(() => {
    ready = canNavigate;
    if (ready) {
      for (const resolve of waiters) resolve();
      waiters.clear();
    }
    return () => {
      ready = false;
    };
  }, [canNavigate]);
  useEffect(() => notificationRouter.start(), []);
  return null;
}
