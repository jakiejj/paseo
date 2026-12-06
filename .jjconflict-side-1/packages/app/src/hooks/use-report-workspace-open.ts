import { useEffect, useRef } from "react";
import { callRust, useRustSource } from "@/rust-v2/source";
import { workspaceSchema } from "@/rust-v2/wire";
import { useActiveWorkspaceSelection } from "@/stores/navigation-active-workspace-store";
import { takeUserWorkspaceSelection } from "@/stores/navigation-active-workspace-store/user-open";
import { useWorkspaceFields } from "@/stores/session-store-hooks";

/** The daemon also keeps at most one stamp a minute per workspace; this stops the calls too. */
const REPORT_INTERVAL_MS = 60_000;

/**
 * Tells the workspace's host that the user picked it, so every device counts the open (Recent).
 * Only a selection the user made counts: the launch restore and a reconnect re-selection do not
 * (`takeUserWorkspaceSelection`). Sent to the host that owns the workspace: the Rust source is per
 * host, so a cluster peer's workspace reports to that peer.
 */
export function useReportWorkspaceOpen(): void {
  const selection = useActiveWorkspaceSelection();
  const serverId = selection?.serverId ?? null;
  const routeWorkspaceId = selection?.workspaceId ?? null;
  const workspaceId = useWorkspaceFields(
    serverId ?? "",
    selection?.workspaceId ?? "",
    (workspace) => workspace.id,
  );
  const source = useRustSource(serverId);
  const lastReportedAt = useRef(new Map<string, number>());

  useEffect(() => {
    if (!source || !serverId || !workspaceId || !routeWorkspaceId) return;
    if (!takeUserWorkspaceSelection(serverId, routeWorkspaceId)) return;
    const key = `${serverId}:${workspaceId}`;
    const now = Date.now();
    const last = lastReportedAt.current.get(key);
    if (last !== undefined && now - last < REPORT_INTERVAL_MS) return;
    lastReportedAt.current.set(key, now);
    callRust(source, "workspace.open", { id: workspaceId }, workspaceSchema).catch(() => {
      // Not recorded: forget the stamp so the next open of this workspace reports again.
      lastReportedAt.current.delete(key);
    });
  }, [source, serverId, workspaceId, routeWorkspaceId]);
}
