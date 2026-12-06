import { useMemo } from "react";
import { useAllDirectoryDemand } from "@/hooks/use-directory-demand";
import { useSessionStore } from "@/stores/session-store";
import { memoizeOnSessionMaps } from "@/utils/memoize-on-session-maps";
import { hostsNeedingAttention, type AttentionSession } from "./cluster-attention";

const selectAttentionHosts = memoizeOnSessionMaps<
  AttentionSession,
  { sessions: Record<string, AttentionSession | undefined> },
  string
>(
  (session) => [session.agents, session.workspaces],
  (state) => hostsNeedingAttention(state.sessions).join("\n"),
);

/**
 * Hosts needing attention across every connected cluster. Keeps each host's agent directory
 * loading, since the sidebar loads only the hosts of the cluster it shows.
 */
export function useHostsNeedingAttention(serverIds: readonly string[]): string[] {
  useAllDirectoryDemand({ serverIds, enabled: true });
  const joined = useSessionStore(selectAttentionHosts);
  return useMemo(() => (joined ? joined.split("\n") : []), [joined]);
}
