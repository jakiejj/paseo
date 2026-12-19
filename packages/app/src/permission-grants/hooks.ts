import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useCallback } from "react";
import { create } from "zustand";
import { useFetchQuery } from "@/data/query";
import { useRustHostFeature, type PermissionGrant } from "@/rust-host/client";
import { useGrantClient } from "./host-client";

/** The agent whose grant picker is open. One picker for the app, mounted by `PermissionGrantPickerHost`. */
interface GrantPickerState {
  target: { serverId: string; agentId: string } | null;
  open: (target: { serverId: string; agentId: string }) => void;
  close: () => void;
}

export const useGrantPickerStore = create<GrantPickerState>()((set) => ({
  target: null,
  open: (target) => set({ target }),
  close: () => set({ target: null }),
}));

function grantsQueryKey(serverId: string, agentId: string) {
  return ["permissionGrants", serverId, agentId] as const;
}

/**
 * Opens the grant picker for an agent on `serverId`, or undefined when that host does not serve
 * grants, so menus leave the item out.
 */
export function useOpenGrantPicker(serverId: string): ((agentId: string) => void) | undefined {
  const supported = useRustHostFeature(serverId, "permissionGrants");
  const open = useGrantPickerStore((state) => state.open);
  const openFor = useCallback((agentId: string) => open({ serverId, agentId }), [open, serverId]);
  return supported ? openFor : undefined;
}

const NO_GRANTS: PermissionGrant[] = [];

/** The live grants `agentId` holds; always empty on hosts without grants. */
export function useAgentPermissionGrants(serverId: string, agentId: string) {
  const client = useGrantClient(serverId);
  const query = useFetchQuery({
    queryKey: grantsQueryKey(serverId, agentId),
    queryFn: () => {
      if (!client) throw new Error("This host does not serve permission grants");
      return client.listPermissionGrants(agentId);
    },
    enabled: client !== null,
    dataShape: "list",
    staleTimeMs: 30_000,
  });
  return {
    supported: client !== null,
    grants: client ? (query.data ?? NO_GRANTS) : NO_GRANTS,
    isLoading: client !== null && query.isPending,
  };
}

export function useCreatePermissionGrant(serverId: string, agentId: string) {
  const client = useGrantClient(serverId);
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (targets: string[]) => {
      if (!client) throw new Error("This host does not serve permission grants");
      return client.createPermissionGrant(agentId, targets);
    },
    onSettled: () => queryClient.invalidateQueries({ queryKey: grantsQueryKey(serverId, agentId) }),
  });
}

export function useRevokePermissionGrant(serverId: string, agentId: string) {
  const client = useGrantClient(serverId);
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (grantId: string) => {
      if (!client) throw new Error("This host does not serve permission grants");
      return client.revokePermissionGrant(grantId);
    },
    onSettled: () => queryClient.invalidateQueries({ queryKey: grantsQueryKey(serverId, agentId) }),
  });
}
