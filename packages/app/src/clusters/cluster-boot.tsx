import { useEffect, useMemo } from "react";
import { useHostRuntimeConnectionStatuses } from "@/runtime/host-runtime";
import { CLUSTER_RETRY_MS } from "./connector";
import { ClusterFormSheetHost } from "./cluster-form-sheet";
import { getClusterConnector, getClusterList, useClusterListState } from "./runtime";

/**
 * Mount once at the app root, Rust builds only. Loads the cluster list and keeps every cluster's
 * entry host connected: when an entry host goes down or was never reached, the connector walks the
 * cluster's addresses in order. Also hosts the add/edit cluster sheet.
 */
export function ClusterRoot() {
  const state = useClusterListState();
  const clusters = state.clusters;
  const entryHostIds = useMemo(
    () => clusters.flatMap((cluster) => (cluster.entryHostId ? [cluster.entryHostId] : [])),
    [clusters],
  );
  const statuses = useHostRuntimeConnectionStatuses(entryHostIds);

  useEffect(() => {
    void getClusterList().hydrate();
  }, []);

  useEffect(() => {
    if (state.status !== "ready") return;
    const connector = getClusterConnector();
    connector.reconcile(clusters);
    // Status changes catch a host going down; the timer retries clusters that stay unreachable.
    const timer = setInterval(() => connector.reconcile(clusters), CLUSTER_RETRY_MS);
    return () => clearInterval(timer);
  }, [clusters, state.status, statuses]);

  return <ClusterFormSheetHost />;
}
