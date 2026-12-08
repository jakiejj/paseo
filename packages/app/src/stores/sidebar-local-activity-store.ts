// The sidebar's Recent section counts local went-idle stamps alongside the daemon's turn times.

import AsyncStorage from "@react-native-async-storage/async-storage";
import { z } from "zod";
import { create } from "zustand";
import { persist } from "zustand/middleware";
import { createValidatedPersistStorage } from "@/storage/validated-persist-storage";
import { isSidebarWorkspaceBusy, type SidebarStateBucket } from "@/utils/sidebar-agent-state";

/** Longer than the widest Recent window, so a stamp never ages out of the store before the UI. */
const RETAIN_MS = 8 * 24 * 60 * 60 * 1000;

export type LocalActivityByKey = Readonly<Record<string, number>>;

/** Records `at` for each key, keeping the later stamp, and drops stamps past retention. */
export function stampLocalActivity(
  current: LocalActivityByKey,
  workspaceKeys: readonly string[],
  at: number,
): LocalActivityByKey {
  const next: Record<string, number> = {};
  for (const [key, stampedAt] of Object.entries(current)) {
    if (at - stampedAt <= RETAIN_MS) next[key] = stampedAt;
  }
  for (const key of workspaceKeys) {
    next[key] = Math.max(next[key] ?? at, at);
  }
  return next;
}

/** The workspaces that have finished work or no longer need input. */
export function workspacesThatWentIdle(
  previous: ReadonlyMap<string, SidebarStateBucket>,
  current: ReadonlyMap<string, SidebarStateBucket>,
): string[] {
  const keys: string[] = [];
  for (const [key, bucket] of current) {
    const before = previous.get(key);
    if (!isSidebarWorkspaceBusy(bucket) && isSidebarWorkspaceBusy(before)) keys.push(key);
  }
  return keys;
}

interface PersistedLocalActivity {
  activityAtByKey: Record<string, number>;
}

interface SidebarLocalActivityState {
  activityAtByKey: LocalActivityByKey;
  stamp: (workspaceKeys: readonly string[], at: number) => void;
}

const PersistedSchema: z.ZodType<PersistedLocalActivity> = z.strictObject({
  activityAtByKey: z.record(z.string(), z.number()),
});

export const useSidebarLocalActivityStore = create<SidebarLocalActivityState>()(
  persist<SidebarLocalActivityState, [], [], PersistedLocalActivity>(
    (set) => ({
      activityAtByKey: {},
      stamp: (workspaceKeys, at) => {
        if (workspaceKeys.length === 0) return;
        set((state) => ({
          activityAtByKey: stampLocalActivity(state.activityAtByKey, workspaceKeys, at),
        }));
      },
    }),
    {
      name: "sidebar-local-activity",
      storage: createValidatedPersistStorage(AsyncStorage, PersistedSchema),
      partialize: (state) => ({ activityAtByKey: { ...state.activityAtByKey } }),
    },
  ),
);
