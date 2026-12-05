import { useEffect, useRef } from "react";
import type { SidebarWorkspaceEntry } from "@/hooks/sidebar-workspaces-view-model";
import {
  type LocalActivityByKey,
  useSidebarLocalActivityStore,
  workspacesThatWentIdle,
} from "@/stores/sidebar-local-activity-store";

const NO_ACTIVITY: LocalActivityByKey = {};

/**
 * Stamps this device's went-idle activity for the Recent section: every workspace whose agents or
 * terminals were busy and just went idle. Opens are not here: the host stores them
 * (`Workspace.last_opened_at`), so every device sees them. Returns the stamps; empty while
 * `enabled` is false.
 */
export function useSidebarLocalActivity(
  entriesByKey: ReadonlyMap<string, SidebarWorkspaceEntry>,
  enabled: boolean,
): LocalActivityByKey {
  const stamp = useSidebarLocalActivityStore((state) => state.stamp);
  const activityAtByKey = useSidebarLocalActivityStore((state) => state.activityAtByKey);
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
