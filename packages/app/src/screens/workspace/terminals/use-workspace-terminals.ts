import { useMemo } from "react";
import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import type { WorkspaceDescriptor } from "@/stores/session-store";
import { useTranslation } from "react-i18next";
import { useHostQuery } from "@/data/host-query";
import { workspaceTerminalsPushRoute } from "@/data/push-router";
// FORK(rs-terminals): RS builds read the held `terminals` topic instead of listTerminals.
import { listTerminalDirectory } from "@/terminal/directory";
import {
  buildTerminalsQueryKey,
  canCreateWorkspaceTerminal,
  collectScriptTerminalIds,
  collectStandaloneTerminalIds,
} from "@/screens/workspace/terminals/state";

interface UseWorkspaceTerminalsInput {
  client: DaemonClient | null;
  isConnected: boolean;
  isRouteFocused: boolean;
  normalizedServerId: string;
  normalizedWorkspaceId: string;
  workspaceDirectory: string | null;
  workspaceScripts: WorkspaceDescriptor["scripts"];
  /** The list is read once this resolves. Left out, it is read at once. */
  beforeRead?: () => Promise<void>;
}

/** What a workspace knows about its terminals. */
export interface WorkspaceTerminals {
  canCreateNow: boolean;
  /** The host has answered, with the list or with a failure. */
  hasSettled: boolean;
  /** The list arrived. */
  isListed: boolean;
  /** When the list last arrived, in milliseconds since the epoch. Zero until it does. */
  listedAt: number;
  liveTerminalIds: string[];
  /** Listed terminals that no script runs in. */
  standaloneTerminalIds: string[];
}

export function useWorkspaceTerminals(input: UseWorkspaceTerminalsInput): WorkspaceTerminals {
  const {
    client,
    isConnected,
    isRouteFocused,
    normalizedServerId,
    normalizedWorkspaceId,
    workspaceDirectory,
    workspaceScripts,
    beforeRead,
  } = input;
  const { t } = useTranslation();
  const canCreateNow = useMemo(
    () => canCreateWorkspaceTerminal({ isRouteFocused, client, isConnected, workspaceDirectory }),
    [isRouteFocused, client, isConnected, workspaceDirectory],
  );
  const queryKey = useMemo(
    () =>
      buildTerminalsQueryKey(normalizedServerId, workspaceDirectory, normalizedWorkspaceId || null),
    [normalizedServerId, normalizedWorkspaceId, workspaceDirectory],
  );
  const paneWorkspaceId = normalizedWorkspaceId || undefined;

  const query = useHostQuery({
    serverId: normalizedServerId,
    queryKey,
    enabled: canCreateNow,
    dataShape: "value",
    staleTimeMs: "untilInvalidated",
    gcTime: Infinity,
    meta: workspaceTerminalsPushRoute({
      enabled: canCreateNow,
      serverId: normalizedServerId,
      cwd: workspaceDirectory ?? "",
      ...(paneWorkspaceId ? { workspaceId: paneWorkspaceId } : {}),
    }),
    read: async (hostClient) => {
      await beforeRead?.();
      if (!workspaceDirectory) {
        throw new Error(t("workspace.terminal.hostDisconnected"));
      }
      // FORK(rs-terminals): list through the RS-aware directory helper.
      return await listTerminalDirectory(hostClient, {
        serverId: normalizedServerId,
        cwd: workspaceDirectory,
        ...(paneWorkspaceId ? { workspaceId: paneWorkspaceId } : {}),
      });
    },
  });
  const terminals = useMemo(() => query.data?.terminals ?? [], [query.data]);
  const liveTerminalIds = useMemo(() => terminals.map((terminal) => terminal.id), [terminals]);

  const scriptTerminalIds = useMemo(
    () => collectScriptTerminalIds(workspaceScripts),
    [workspaceScripts],
  );
  const standaloneTerminalIds = useMemo(
    () => collectStandaloneTerminalIds({ terminals, scriptTerminalIds }),
    [scriptTerminalIds, terminals],
  );

  return {
    canCreateNow,
    hasSettled: query.isSuccess || query.isError,
    isListed: query.isSuccess,
    listedAt: query.dataUpdatedAt,
    liveTerminalIds,
    standaloneTerminalIds,
  };
}
