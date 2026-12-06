import type { HostRuntimeConnectionStatus } from "@/runtime/host-runtime";
import { normalizeWorkspaceOpaqueId } from "@/utils/workspace-identity";

export type AgentRouteLookup =
  | { kind: "idle" }
  | { kind: "fetching" }
  | { kind: "found"; workspaceId: string | null | undefined }
  | { kind: "failed"; error: string };

export type AgentRouteResolution =
  | { kind: "invalid" }
  | { kind: "resolved"; workspaceId: string }
  | {
      kind: "waitingForHost";
      connectionStatus: Exclude<HostRuntimeConnectionStatus, "online">;
    }
  | { kind: "fetchingAgent" }
  | { kind: "notFound" }
  | { kind: "lookupError"; error: string };

/**
 * Whether this app has the host's runtime yet. A link to a routed host can arrive before cluster
 * discovery adds that host: `discovering` waits for it, `timedOut` means it never appeared.
 */
export type HostRuntimeAvailability = "present" | "discovering" | "timedOut";

export function resolveAgentRoute(input: {
  serverId: string;
  agentId: string;
  cachedWorkspaceId: string | null | undefined;
  connectionStatus: HostRuntimeConnectionStatus;
  lookup: AgentRouteLookup;
  hasHydratedWorkspaces: boolean;
  hasHydratedLayout: boolean;
  hostRuntime?: HostRuntimeAvailability;
  /** The name to show for the host; the server id when there is none. */
  hostLabel?: string;
}): AgentRouteResolution {
  if (!input.serverId || !input.agentId) {
    return { kind: "invalid" };
  }

  const hydrationPending = !input.hasHydratedWorkspaces || !input.hasHydratedLayout;
  if (hydrationPending && input.connectionStatus === "online") return { kind: "fetchingAgent" };

  const cachedWorkspaceId = normalizeWorkspaceOpaqueId(input.cachedWorkspaceId);
  if (cachedWorkspaceId && !hydrationPending) {
    return { kind: "resolved", workspaceId: cachedWorkspaceId };
  }

  if (input.hostRuntime === "discovering") {
    return { kind: "waitingForHost", connectionStatus: "connecting" };
  }
  if (input.hostRuntime === "timedOut") {
    const host = input.hostLabel?.trim() || input.serverId;
    return {
      kind: "lookupError",
      error: `${host} is not connected to this app, and cluster discovery did not add it in time.`,
    };
  }

  if (input.connectionStatus !== "online") {
    return { kind: "waitingForHost", connectionStatus: input.connectionStatus };
  }

  if (input.lookup.kind === "found") {
    const fetchedWorkspaceId = normalizeWorkspaceOpaqueId(input.lookup.workspaceId);
    return fetchedWorkspaceId
      ? { kind: "resolved", workspaceId: fetchedWorkspaceId }
      : { kind: "notFound" };
  }

  if (input.lookup.kind === "failed") {
    return { kind: "lookupError", error: input.lookup.error };
  }

  return { kind: "fetchingAgent" };
}
