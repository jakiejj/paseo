import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import type { ScriptStatusUpdateMessage } from "@getpaseo/protocol/messages";

export type ScriptStatusUpdate = ScriptStatusUpdateMessage["payload"];

export interface ScriptStatusHandlers {
  /** Live: fetch what changed before the watch began. May run again after a resync. */
  ready(): void;
  update(update: ScriptStatusUpdate): void;
}

export interface ScriptStatusWatch {
  /** Resolves once live; rejects when released or offline before that. */
  ready: Promise<unknown>;
  release(): void;
  releaseWorkspace?(workspaceId: string): void;
}

/**
 * One connection's workspace script status. Rust builds resolve `script-status-source.rust.ts`
 * (`workspace.scripts` plus the `terminals` topic in the subscription store); others use the
 * TypeScript daemon's `script_status_update` events and `listWorkspaceScripts`.
 */
export interface ScriptStatusSource {
  /** Pushes a workspace's scripts whenever one of them starts or stops. */
  watch(handlers: ScriptStatusHandlers): ScriptStatusWatch;
  /** One workspace's scripts now; null when the host could not list them. */
  fetch(workspaceId: string): Promise<ScriptStatusUpdate["scripts"] | null>;
}

export type CreateScriptStatusSource = (
  serverId: string,
  client: DaemonClient,
) => ScriptStatusSource;
