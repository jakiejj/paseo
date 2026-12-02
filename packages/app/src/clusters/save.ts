import { ClusterUnreachableError } from "./connector";
import type { ClusterFormMode, ClusterFormSaveResult, ClusterFormSubmission } from "./form-model";
import type { Cluster } from "./model";
import { getClusterConnector, getClusterList, removeClusterAndHosts } from "./runtime";

function errorDetail(error: unknown): string {
  if (error instanceof ClusterUnreachableError) {
    const last = error.attempts.at(-1)?.error;
    return last instanceof Error ? last.message : error.message;
  }
  return error instanceof Error ? error.message : String(error);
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
