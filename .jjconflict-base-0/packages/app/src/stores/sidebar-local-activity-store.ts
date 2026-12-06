// Per-device activity the daemon does not date: the user opening a workspace, and a workspace
// going idle after its agents or terminals were busy. The sidebar's Recent section counts these
// alongside the daemon's own timestamps (`components/sidebar/sidebar-sections.ts`).

import AsyncStorage from "@react-native-async-storage/async-storage";
import { z } from "zod";
import { create } from "zustand";
import { persist } from "zustand/middleware";
import { createValidatedPersistStorage } from "@/storage/validated-persist-storage";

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

/** The workspaces that were busy (any non-done bucket) before and are idle now. */
export function workspacesThatWentIdle(
  previous: ReadonlyMap<string, string>,
  current: ReadonlyMap<string, string>,
): string[] {
  const keys: string[] = [];
  for (const [key, bucket] of current) {
    const before = previous.get(key);
    if (bucket === "done" && before !== undefined && before !== "done") keys.push(key);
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
