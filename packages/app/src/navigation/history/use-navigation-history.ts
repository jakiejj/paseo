import { useEffect, useMemo } from "react";
import { usePathname } from "expo-router";
import { useStore } from "zustand";
import { useIsCompactFormFactor } from "@/constants/layout";
import {
  findPaneById,
  useWorkspaceLayoutStore,
  useWorkspaceLayoutStoreHydrated,
} from "@/stores/workspace-layout-store";
import { parseHostWorkspaceRouteFromPathname } from "@/utils/host-routes";
import { buildWorkspaceTabPersistenceKey } from "@/workspace-tabs/model";
import {
  canGoBackFromNavigationPlace,
  canTraverseNavigationHistory,
  resolveNavigationPlace,
} from "./model";
import { navigationHistoryStore } from "./store";

function useFocusedWorkspaceTabId(workspaceKey: string | null): string | null {
  return useWorkspaceLayoutStore((state) => {
    if (!workspaceKey) return null;
    const layout = state.layoutByWorkspace[workspaceKey];
    if (!layout) return null;
    return findPaneById(layout.root, layout.focusedPaneId)?.focusedTabId ?? null;
  });
}

/** Feeds route and focused-tab changes into the session's Back/Forward history. */
export function useNavigationHistoryRecorder(): void {
  const pathname = usePathname();
  const isCompact = useIsCompactFormFactor();
  const layoutHydrated = useWorkspaceLayoutStoreHydrated();
  const workspaceRoute = parseHostWorkspaceRouteFromPathname(pathname);
  const workspaceKey = workspaceRoute ? buildWorkspaceTabPersistenceKey(workspaceRoute) : null;
  const isWorkspaceRoute = workspaceRoute !== null;
  const focusedTabId = useFocusedWorkspaceTabId(workspaceKey);

  const place = useMemo(() => {
    // Before the persisted layout loads, the focused tab is unknown and would be
    // recorded as a visit to the bare workspace.
    if (isWorkspaceRoute && !layoutHydrated) return null;
    return resolveNavigationPlace({ pathname, focusedTabId, isCompact });
  }, [pathname, focusedTabId, isCompact, layoutHydrated, isWorkspaceRoute]);

  useEffect(() => {
    navigationHistoryStore.observe(place);
  }, [place]);
}

export function useCanTraverseNavigationHistory(): { canGoBack: boolean; canGoForward: boolean } {
  const canGoBack = useStore(navigationHistoryStore.store, (state) =>
    canGoBackFromNavigationPlace(state.history),
  );
  const canGoForward = useStore(navigationHistoryStore.store, (state) =>
    canTraverseNavigationHistory(state.history, "forward"),
  );
  return { canGoBack, canGoForward };
}
