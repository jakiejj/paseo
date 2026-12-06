import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";

/** A host the connected host can route to. */
export interface DiscoveredHost {
  serverId: string;
  label: string | null;
  /** The connected host can reach it now. */
  online: boolean;
}

/**
 * Calls `onHosts` with the hosts reachable through `serverId`'s connection (other than itself) now
 * and on every change, until the returned stop. Rust builds resolve `host-discovery.rust.ts` (the
 * cluster's `hosts` topic); others read the TypeScript daemon's connected hosts.
 */
export type ObserveHostDirectory = (
  serverId: string,
  client: DaemonClient,
  onHosts: (hosts: DiscoveredHost[]) => void,
) => () => void;
