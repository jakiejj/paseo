import { z } from "zod";
import { readValidatedJson } from "@/storage/validated-storage";
import { type Cluster, type ClusterId, ClusterSchema } from "./model";

export interface ClusterStorage {
  getItem(key: string): Promise<string | null>;
  setItem(key: string, value: string): Promise<void>;
  removeItem(key: string): Promise<void>;
}

/**
 * Where the list and the tokens live. Tokens sit under their own keys, never inside the list, so
 * the list can be logged or exported and a secure backend can take over `tokens` alone.
 */
export interface ClusterStorageBackends {
  list: ClusterStorage;
  tokens: ClusterStorage;
}

export const CLUSTER_LIST_STORAGE_KEY = "@paseo:clusters";
const CLUSTER_TOKEN_KEY_PREFIX = "@paseo:cluster-token:";

export function clusterTokenStorageKey(id: ClusterId): string {
  return `${CLUSTER_TOKEN_KEY_PREFIX}${id}`;
}

const StoredClusterListSchema = z.strictObject({
  version: z.literal(1),
  clusters: z.array(z.unknown()),
});

/** Entries that fail to parse are dropped one by one; a bad entry never costs the whole list. */
export async function loadClusters(storage: ClusterStorage): Promise<Cluster[]> {
  const stored = await readValidatedJson(
    storage,
    CLUSTER_LIST_STORAGE_KEY,
    StoredClusterListSchema,
  );
  if (!stored) return [];
  const clusters: Cluster[] = [];
  for (const entry of stored.clusters) {
    const parsed = ClusterSchema.safeParse(entry);
    if (parsed.success && !clusters.some((cluster) => cluster.id === parsed.data.id)) {
      clusters.push(parsed.data);
    }
  }
  return clusters;
}

export async function saveClusters(
  storage: ClusterStorage,
  clusters: readonly Cluster[],
): Promise<void> {
  await storage.setItem(CLUSTER_LIST_STORAGE_KEY, JSON.stringify({ version: 1, clusters }));
}

export async function loadClusterToken(
  storage: ClusterStorage,
  id: ClusterId,
): Promise<string | null> {
  const token = await storage.getItem(clusterTokenStorageKey(id));
  return token && token.length > 0 ? token : null;
}

export async function saveClusterToken(
  storage: ClusterStorage,
  input: { id: ClusterId; token: string },
): Promise<void> {
  await storage.setItem(clusterTokenStorageKey(input.id), input.token);
}

export async function deleteClusterToken(storage: ClusterStorage, id: ClusterId): Promise<void> {
  await storage.removeItem(clusterTokenStorageKey(id));
}
