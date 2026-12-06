import { formatDuration } from "@/utils/time";
import type { ClusterHost, GroqKeyStatus, RustDaemonStatus } from "./client";
import { resolveDaemonVersionLabel } from "@/utils/app-version";

export type ClusterMembership =
  | { kind: "solo" }
  | { kind: "member"; others: number; online: number; names: string[] };

/**
 * Whether this host shares a cluster, from the other members `host.list` returns. A host that is
 * not in a cluster lists none.
 */
export function describeClusterMembership(hosts: readonly ClusterHost[]): ClusterMembership {
  if (hosts.length === 0) {
    return { kind: "solo" };
  }
  return {
    kind: "member",
    others: hosts.length,
    online: hosts.filter((host) => host.status === "online").length,
    names: hosts.map((host) => host.label.trim() || host.serverId),
  };
}

export interface DaemonStatusRows {
  version: string;
  uptime: string;
  listen: string;
  home: string;
  logFile: string;
}

/** The read-only values the Daemon section shows, formatted for display. */
export function toDaemonStatusRows(status: RustDaemonStatus): DaemonStatusRows {
  return {
    version: resolveDaemonVersionLabel(status) ?? status.version,
    uptime: formatDuration(status.uptime_secs * 1000),
    listen: status.listen,
    home: status.home,
    logFile: status.log_file,
  };
}

export interface GroqKeyRow {
  /** What the row says: set in config.toml, set from the app, or not set. */
  display: "config" | "set" | "notSet";
  /** A key in config.toml wins over a stored one, and the daemon never writes the config. */
  editable: boolean;
  /** Only a stored key can be cleared. */
  clearable: boolean;
}

export function describeGroqKey(status: GroqKeyStatus): GroqKeyRow {
  if (status.source === "config") {
    return { display: "config", editable: false, clearable: false };
  }
  const set = status.set && status.source === "stored";
  return { display: set ? "set" : "notSet", editable: true, clearable: set };
}

/** The trimmed key to save, or null when the draft is blank (clearing is its own action). */
export function parseGroqKeyDraft(draft: string): string | null {
  const key = draft.trim();
  return key === "" ? null : key;
}

export type GroqKeyFailure = "conflict" | "failed";

/** `conflict`: config.toml sets the key, so the stored one can't change. */
export function classifyGroqKeyError(error: unknown): GroqKeyFailure {
  const code = error instanceof Error ? Reflect.get(error, "code") : undefined;
  return code === "conflict" ? "conflict" : "failed";
}
