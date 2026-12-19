import { create } from "zustand";
import type { ClusterId } from "./model";

type ClusterFormRequest = { kind: "create" } | { kind: "edit" | "addEntry"; id: ClusterId };

interface ClusterFormRequestStore {
  request: ClusterFormRequest | null;
  /** Bumped on every open so the sheet mounts a fresh form. */
  openCount: number;
  open: (request: ClusterFormRequest) => void;
  close: () => void;
}

export const useClusterFormRequest = create<ClusterFormRequestStore>()((set) => ({
  request: null,
  openCount: 0,
  open: (request) => set((state) => ({ request, openCount: state.openCount + 1 })),
  close: () => set({ request: null }),
}));

export function openAddClusterSheet(): void {
  useClusterFormRequest.getState().open({ kind: "create" });
}

export function openEditClusterSheet(id: ClusterId): void {
  useClusterFormRequest.getState().open({ kind: "edit", id });
}

export function openAddClusterEntrySheet(id: ClusterId): void {
  useClusterFormRequest.getState().open({ kind: "addEntry", id });
}
