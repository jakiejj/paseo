import { useMemo } from "react";
import { getRustHostClient, useRustHostFeature, type RustHostClient } from "@/rust-host/client";
import { useHostRuntimeClient, useHostRuntimeIsConnected } from "@/runtime/host-runtime";

/** The Rust host client of `serverId` when it serves `permission.grant.*`, else null. */
export function useGrantClient(serverId: string): RustHostClient | null {
  const supported = useRustHostFeature(serverId, "permissionGrants");
  const daemonClient = useHostRuntimeClient(serverId);
  const connected = useHostRuntimeIsConnected(serverId);
  return useMemo(
    () => (supported && connected ? getRustHostClient(daemonClient) : null),
    [connected, daemonClient, supported],
  );
}
