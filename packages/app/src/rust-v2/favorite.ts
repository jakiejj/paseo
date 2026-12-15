// The star action of a workspace row: null on hosts that cannot store favorites (the TypeScript
// daemon), else the current state and a toggle that writes it to the daemon.

import { useCallback, useMemo } from "react";
import { useSetFavorite } from "./hooks";
import { useRustSource } from "./source";

export interface WorkspaceFavoriteAction {
  isFavorite: boolean;
  toggle: () => void;
}

export function useWorkspaceFavoriteAction(
  serverId: string | undefined,
  workspaceId: string | undefined,
  isFavorite: boolean,
): WorkspaceFavoriteAction | null {
  const source = useRustSource(serverId);
  const { mutate } = useSetFavorite(source, workspaceId ?? "");
  const toggle = useCallback(() => mutate(!isFavorite), [mutate, isFavorite]);
  return useMemo(
    () => (source && serverId && workspaceId ? { isFavorite, toggle } : null),
    [source, serverId, workspaceId, isFavorite, toggle],
  );
}
