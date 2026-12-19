import { getHostRuntimeStore } from "@/runtime/host-runtime";
import { ClusterUnreachableError } from "./connector";
import type { ClusterFormMode, ClusterFormSaveResult, ClusterFormSubmission } from "./form-model";
import { sameAddress, type Cluster } from "./model";
import { getClusterConnector, getClusterList, removeClusterAndHosts } from "./runtime";

function errorDetail(error: unknown): string {
  if (error instanceof ClusterUnreachableError) {
    const last = error.attempts.at(-1)?.error;
    return last instanceof Error ? last.message : error.message;
  }
  return error instanceof Error ? error.message : String(error);
}

async function verifyNewAddresses(
  cluster: Cluster,
  addresses: ClusterFormSubmission["addresses"],
  replacementToken: string | null,
): Promise<void> {
  if (addresses.length === 0) return;
  const store = getHostRuntimeStore();
  const token = replacementToken ?? (await getClusterList().getToken(cluster.id));
  if (!token) throw new Error("Enter the cluster client token.");
  const existingClient = cluster.entryHostId ? store.getClient(cluster.entryHostId) : null;
  const expectedId = await store.readClusterIdentity(existingClient);
  for (const address of addresses) {
    const id = await store.probeClusterIdentity(address.endpoint, address.useTls, token);
    if (id !== expectedId) throw new Error("This address reaches a different cluster.");
  }
}

/**
 * A new cluster is kept only once one of its addresses answers with its token. An edit is kept
 * either way: the connector keeps walking the addresses until one answers.
 */
export async function saveClusterForm(
  mode: ClusterFormMode,
  submission: ClusterFormSubmission,
): Promise<ClusterFormSaveResult> {
  const list = getClusterList();
  if (mode.kind === "edit") {
    const addedAddresses = submission.addresses.filter(
      (address) => !mode.cluster.addresses.some((existing) => sameAddress(address, existing)),
    );
    try {
      await verifyNewAddresses(mode.cluster, addedAddresses, submission.token);
    } catch (error) {
      return { status: "failed", reason: "unreachable", detail: errorDetail(error) };
    }
    try {
      await list.update({ id: mode.cluster.id, ...submission });
    } catch (error) {
      return { status: "failed", reason: "save", detail: errorDetail(error) };
    }
    const updated = list.getCluster(mode.cluster.id);
    if (updated)
      getClusterConnector()
        .connect(updated)
        .catch(() => undefined);
    return { status: "saved" };
  }

  const token = submission.token;
  if (token === null) return { status: "failed", reason: "save", detail: "token required" };
  let added: Cluster;
  try {
    added = await list.add({ name: submission.name, addresses: submission.addresses, token });
  } catch (error) {
    return { status: "failed", reason: "save", detail: errorDetail(error) };
  }
  try {
    await getClusterConnector().connect(added);
    return { status: "saved" };
  } catch (error) {
    await removeClusterAndHosts(added.id);
    return { status: "failed", reason: "unreachable", detail: errorDetail(error) };
  }
}
