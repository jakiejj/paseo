// Project stars (docs/rs-accounts.md, "Favorites"). Rust hosts store `favorite` on the workspace,
// so every device shows the same Favorites; TypeScript hosts keep the device-local star.

import { useEffect, useSyncExternalStore } from "react";
import { useShallow } from "zustand/shallow";
import {
  planFavoritesImport,
  planProjectFavoriteToggle,
  type FavoriteCandidate,
  type FavoriteWrite,
  type IsRustHost,
} from "@/components/sidebar/sidebar-sections";
import {
  buildSidebarProjectsFromStructure,
  type SidebarProjectEntry,
} from "@/hooks/sidebar-workspaces-view-model";
import { isRustDaemonAdapterBuild } from "@/rust-host/adapter-build";
import { getHostRuntimeStore } from "@/runtime/host-runtime";
import { useSessionStore } from "@/stores/session-store";
import { selectWorkspace, selectWorkspaceStructure } from "@/stores/session-store-hooks/selectors";
import { useSidebarViewStore } from "@/stores/sidebar-view-store";
import { subscriptionHostKey } from "@/subscriptions/host-key";
import { getTopicSource, type TopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";

/** Every client in a Rust adapter build talks to a Rust daemon; a TypeScript build has none. */
export const isRustHost: IsRustHost = () => isRustDaemonAdapterBuild;

function rustSource(serverId: string): TopicSource | null {
  if (!isRustDaemonAdapterBuild) return null;
  const stored = subscriptions.getSource(subscriptionHostKey(serverId));
  if (stored) return stored;
  const client = getHostRuntimeStore().getSnapshot(serverId)?.client;
  return client ? getTopicSource(client) : null;
}

/** Every project on every host the app holds, with each workspace's star facts. */
function readFavoriteFacts(): {
  projects: SidebarProjectEntry[];
  entriesByKey: Map<string, FavoriteCandidate>;
} {
  const state = useSessionStore.getState();
  const { projects: structure } = selectWorkspaceStructure(state, Object.keys(state.sessions));
  const projects = buildSidebarProjectsFromStructure({ projects: structure });
  const entriesByKey = new Map<string, FavoriteCandidate>();
  for (const project of projects) {
    for (const row of project.workspaces) {
      const workspace = selectWorkspace(state, row.serverId, row.workspaceId);
      if (!workspace) continue;
      entriesByKey.set(row.workspaceKey, {
        favorite: workspace.favorite,
        workspaceKind: workspace.workspaceKind,
        createdAt: workspace.createdAt,
      });
    }
  }
  return { projects, entriesByKey };
}

/** True when every write reached its daemon. The workspaces topic carries the new value back. */
async function writeFavorites(writes: readonly FavoriteWrite[]): Promise<boolean> {
  const results = await Promise.allSettled(
    writes.map((write) => {
      const source = rustSource(write.serverId);
      if (!source) return Promise.reject(new Error(`No Rust source for ${write.serverId}`));
      return source.call("workspace.update", { id: write.workspaceId, favorite: write.favorite });
    }),
  );
  const failed = results.filter((result) => result.status === "rejected");
  if (failed.length > 0) console.warn("[Favorites] Failed to write a star", failed);
  return failed.length === 0;
}

/**
 * Stars or unstars the project with `viewKey` (or any of `aliases`). Returns false when the app
 * holds no such project.
 */
export function toggleProjectFavorite(project: {
  viewKey: string;
  aliases?: readonly string[];
}): boolean {
  const facts = readFavoriteFacts();
  const aliases = new Set(project.aliases ?? [project.viewKey]);
  const target =
    facts.projects.find((candidate) => candidate.viewKey === project.viewKey) ??
    facts.projects.find((candidate) => candidate.aliases.some((alias) => aliases.has(alias)));
  if (!target) return false;
  const view = useSidebarViewStore.getState();
  const plan = planProjectFavoriteToggle({
    project: target,
    entriesByKey: facts.entriesByKey,
    projectFavorites: view.projectFavorites,
    isRustHost,
  });
  view.setProjectFavorites(plan.projectFavorites);
  void writeFavorites(plan.writes);
  return true;
}

const importing = new Set<string>();

/**
 * Writes this device's local stars to a Rust host once, after its directory has loaded. A failed
 * write leaves the host unmarked, so the next load tries again.
 */
export async function importProjectFavorites(serverId: string): Promise<void> {
  if (!isRustHost(serverId) || importing.has(serverId)) return;
  if (useSidebarViewStore.getState().favoritesImportedHosts.includes(serverId)) return;
  importing.add(serverId);
  try {
    const facts = readFavoriteFacts();
    const plan = planFavoritesImport({
      serverId,
      projects: facts.projects,
      entriesByKey: facts.entriesByKey,
      projectFavorites: useSidebarViewStore.getState().projectFavorites,
      isRustHost,
    });
    if (!(await writeFavorites(plan.writes))) return;
    useSidebarViewStore.getState().completeFavoritesImport(serverId, plan.dropped);
  } finally {
    importing.delete(serverId);
  }
}

/** Runs the import for each Rust host once its directory and the saved sidebar state have loaded. */
export function useProjectFavoritesImport(): void {
  const hosts = useSessionStore(
    useShallow((state) =>
      isRustDaemonAdapterBuild
        ? Object.keys(state.sessions).filter((id) => state.sessions[id]?.hasHydratedWorkspaces)
        : [],
    ),
  );
  const viewHydrated = useSyncExternalStore(
    (listener) => useSidebarViewStore.persist.onFinishHydration(listener),
    () => useSidebarViewStore.persist.hasHydrated(),
  );
  // Rehydration can bring back stars and unmark hosts, so a change to either reruns it.
  const pending = useSidebarViewStore(
    (state) =>
      state.projectFavorites.length > 0 &&
      hosts.some((id) => !state.favoritesImportedHosts.includes(id)),
  );
  useEffect(() => {
    if (!viewHydrated || !pending) return;
    for (const serverId of hosts) void importProjectFavorites(serverId);
  }, [hosts, viewHydrated, pending]);
}
