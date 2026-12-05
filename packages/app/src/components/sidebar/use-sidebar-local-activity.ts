import { useEffect, useRef } from "react";
import type { SidebarWorkspaceEntry } from "@/hooks/sidebar-workspaces-view-model";
import { useActiveWorkspaceSelection } from "@/stores/navigation-active-workspace-store";
import {
  type LocalActivityByKey,
  useSidebarLocalActivityStore,
  workspacesThatWentIdle,
} from "@/stores/sidebar-local-activity-store";

const NO_ACTIVITY: LocalActivityByKey = {};

/**
 * Stamps this device's activity for the Recent section: the workspace the user opens, and every
 * workspace whose agents or terminals were busy and just went idle (the host only dates agent
 * updates). Returns the stamps; empty while `enabled` is false.
 */
export function useSidebarLocalActivity(
  entriesByKey: ReadonlyMap<string, SidebarWorkspaceEntry>,
  enabled: boolean,
): LocalActivityByKey {
  const stamp = useSidebarLocalActivityStore((state) => state.stamp);
  const activityAtByKey = useSidebarLocalActivityStore((state) => state.activityAtByKey);
  const selection = useActiveWorkspaceSelection();

  const openedKey = useRef<string | null>(null);
  useEffect(() => {
    if (!enabled || !selection) return;
    for (const entry of entriesByKey.values()) {
      if (entry.serverId !== selection.serverId || entry.workspaceId !== selection.workspaceId) {
        continue;
      }
      // Once per open: entries change constantly while a workspace stays open.
      if (openedKey.current === entry.workspaceKey) return;
      openedKey.current = entry.workspaceKey;
      stamp([entry.workspaceKey], Date.now());
      return;
    }
  }, [enabled, entriesByKey, selection, stamp]);

  const previousBuckets = useRef<ReadonlyMap<string, string>>(new Map());
  useEffect(() => {
    if (!enabled) return;
    const buckets = new Map<string, string>();
    for (const [key, entry] of entriesByKey) buckets.set(key, entry.statusBucket);
    stamp(workspacesThatWentIdle(previousBuckets.current, buckets), Date.now());
    previousBuckets.current = buckets;
  }, [enabled, entriesByKey, stamp]);

  return enabled ? activityAtByKey : NO_ACTIVITY;
}
