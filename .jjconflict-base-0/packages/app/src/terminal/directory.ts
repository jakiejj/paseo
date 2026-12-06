// A host's terminal list, for tabs, panels and plugins. The TypeScript daemon's builds read it from
// `observeTerminals` / `listTerminals`; Rust builds resolve directory.rust.ts, which reads the
// subscription store.

import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import type { ListTerminalsResponse, TerminalsChanged } from "@getpaseo/protocol/messages";

export type TerminalDirectoryClient = Pick<DaemonClient, "observeTerminals">;
export type TerminalListClient = Pick<DaemonClient, "listTerminals">;
export type TerminalDirectoryPayload = TerminalsChanged["payload"];
export type TerminalListPayload = ListTerminalsResponse["payload"];

export interface TerminalDirectoryScope {
  serverId: string;
  /** The workspace directory; with neither it nor `workspaceId`, every terminal of the host. */
  cwd?: string;
  workspaceId?: string;
}

export interface TerminalDirectoryObserver {
  /** The whole list, first when it loads, then after every change. */
  terminals(payload: TerminalDirectoryPayload): void;
  /** The observation ended; observe again to retry. */
  error(error: unknown): void;
}

/** Watches the scope's terminals until the returned function is called. */
export function observeTerminalDirectory(
  client: TerminalDirectoryClient,
  scope: TerminalDirectoryScope,
  observer: TerminalDirectoryObserver,
): () => void {
  const subscription = client.observeTerminals({
    ...(scope.cwd ? { cwd: scope.cwd } : {}),
    ...(scope.workspaceId ? { workspaceId: scope.workspaceId } : {}),
  });
  const unsubscribe = subscription.subscribe({
    snapshot: (payload) => observer.terminals(payload),
    update: (message) => {
      if (message.type === "terminals_changed") observer.terminals(message.payload);
    },
    error: (error) => observer.error(error),
  });
  void subscription.ready.catch(() => {}); // The observer owns error delivery.
  return () => {
    unsubscribe();
    void subscription.release().catch(() => {});
  };
}

export async function listTerminalDirectory(
  client: TerminalListClient,
  scope: TerminalDirectoryScope,
): Promise<TerminalListPayload> {
  return await client.listTerminals(
    scope.cwd,
    undefined,
    scope.workspaceId ? { workspaceId: scope.workspaceId } : {},
  );
}
