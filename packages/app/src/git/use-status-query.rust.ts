// Rust builds: the checkout status from the `jj.status` topic (./checkout-status-topic.ts) instead
// of a `checkout_status_request` per mount. Each status lands in the same query cache entry the
// TypeScript daemon's push (`checkout_status_update`) fills, so cache readers keep working.

import { useQueryClient } from "@tanstack/react-query";
import { useEffect, useState } from "react";
import { useHostRuntimeIsConnected } from "@/runtime/host-runtime";
import { checkoutStatusQueryKey } from "@/git/query-keys";
import {
  applyCheckoutStatusUpdateFromEvent,
  type CheckoutStatusPayload,
} from "./checkout-status-cache";
import { watchCheckoutStatus } from "./checkout-status-topic";

export type { CheckoutStatusPayload } from "./checkout-status-cache";

interface UseCheckoutStatusQueryOptions {
  serverId: string;
  cwd: string;
}

interface Observed {
  serverId: string;
  cwd: string;
  status: CheckoutStatusPayload | null;
  error: Error | null;
}

export function useCheckoutStatusQuery({ serverId, cwd }: UseCheckoutStatusQueryOptions) {
  const queryClient = useQueryClient();
  const isConnected = useHostRuntimeIsConnected(serverId);
  const watching = isConnected && Boolean(cwd);
  const [current, setObserved] = useState<Observed>(() => ({
    serverId,
    cwd,
    status:
      queryClient.getQueryData<CheckoutStatusPayload>(checkoutStatusQueryKey(serverId, cwd)) ??
      null,
    error: null,
  }));

  useEffect(() => {
    if (!watching) return undefined;
    setObserved({
      serverId,
      cwd,
      status:
        queryClient.getQueryData<CheckoutStatusPayload>(checkoutStatusQueryKey(serverId, cwd)) ??
        null,
      error: null,
    });
    return watchCheckoutStatus(serverId, cwd, {
      status: (payload) => {
        setObserved({ serverId, cwd, status: payload, error: null });
        applyCheckoutStatusUpdateFromEvent({
          queryClient,
          serverId,
          message: { type: "checkout_status_update", payload },
        });
      },
      missing: () =>
        setObserved({ serverId, cwd, status: null, error: new Error(`No workspace at ${cwd}`) }),
    });
  }, [cwd, queryClient, serverId, watching]);

  const observed =
    current.serverId === serverId && current.cwd === cwd
      ? current
      : {
          status:
            queryClient.getQueryData<CheckoutStatusPayload>(
              checkoutStatusQueryKey(serverId, cwd),
            ) ?? null,
          error: null,
        };
  return {
    status: observed.status,
    isLoading: watching && !observed.status && !observed.error,
    isFetching: false,
    isError: observed.error !== null,
    error: observed.error,
  };
}
