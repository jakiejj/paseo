import { normalizeHostPort } from "@getpaseo/protocol/daemon-endpoints";
import { z } from "zod";

// The app's list of clusters (rust/V2-SPEC.md V10, DESIGN.md D11). A cluster is reached through
// any of its entry addresses; the member it answers on routes to the others by host id.

/**
 * Identifies a cluster in this app. Assigned by the app when the cluster is added, so it is stable
 * across renames and across which entry host answered. Stores keyed by host key by
 * `ClusterHostRef` (cluster plus host id) since host ids are unique only inside one cluster.
 */
export type ClusterId = string;

/** One host inside one cluster: the key for per-host state across several clusters. */
export interface ClusterHostRef {
  cluster: ClusterId;
  host: string;
}

export function clusterHostKey(ref: ClusterHostRef): string {
  return `${ref.cluster}/${ref.host}`;
}

export const EntryAddressSchema = z.strictObject({
  endpoint: z.string().min(1),
  useTls: z.boolean(),
});
export type EntryAddress = z.infer<typeof EntryAddressSchema>;

export const ClusterSchema = z.strictObject({
  id: z.string().min(1),
  name: z.string().min(1),
  addresses: z.array(EntryAddressSchema).min(1),
  /** The host id the cluster last answered on, so the app can find its host profile. */
  entryHostId: z.string().min(1).nullable(),
  createdAt: z.string(),
  updatedAt: z.string(),
});
export type Cluster = z.infer<typeof ClusterSchema>;

export interface ClusterInput {
  name: string;
  addresses: EntryAddress[];
}

const WS_SCHEMES: Record<string, boolean> = { "ws:": false, "wss:": true };

/**
 * Reads one entry address as the user typed it: `host:port`, or a `ws://` / `wss://` URL as
 * `paseo` prints them (a trailing `/ws` path is the daemon's socket path and is dropped).
 */
export function parseEntryAddress(text: string): EntryAddress | null {
  const trimmed = text.trim();
  if (!trimmed) return null;
  const scheme = /^([a-z]+:)\/\//i.exec(trimmed)?.[1]?.toLowerCase();
  let useTls = false;
  let hostPort = trimmed;
  if (scheme !== undefined) {
    const tls = WS_SCHEMES[scheme];
    if (tls === undefined) return null;
    useTls = tls;
    hostPort = trimmed.slice(scheme.length + 2).replace(/\/(ws)?\/?$/, "");
    if (hostPort.includes("/")) return null;
  }
  try {
    return { endpoint: normalizeHostPort(hostPort), useTls };
  } catch {
    return null;
  }
}

export function formatEntryAddress(address: EntryAddress): string {
  return address.useTls ? `wss://${address.endpoint}` : address.endpoint;
}

export type EntryAddressesParse =
  | { ok: true; addresses: EntryAddress[] }
  | { ok: false; invalid: string[] };

/** One address per line, in the order they are tried. Duplicates collapse to the first. */
export function parseEntryAddressLines(text: string): EntryAddressesParse {
  const addresses: EntryAddress[] = [];
  const invalid: string[] = [];
  const lines = text
    .split(/[\n,]/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
  for (const line of lines) {
    const address = parseEntryAddress(line);
    if (!address) {
      invalid.push(line);
      continue;
    }
    if (!addresses.some((existing) => sameAddress(existing, address))) addresses.push(address);
  }
  return invalid.length > 0 ? { ok: false, invalid } : { ok: true, addresses };
}

export function sameAddress(left: EntryAddress, right: EntryAddress): boolean {
  return left.endpoint === right.endpoint && left.useTls === right.useTls;
}

export function addCluster(
  clusters: readonly Cluster[],
  input: ClusterInput & { id: ClusterId; now: string },
): Cluster[] {
  const cluster: Cluster = {
    id: input.id,
    name: input.name.trim(),
    addresses: input.addresses,
    entryHostId: null,
    createdAt: input.now,
    updatedAt: input.now,
  };
  return [...clusters, ClusterSchema.parse(cluster)];
}

export function updateCluster(
  clusters: readonly Cluster[],
  input: ClusterInput & { id: ClusterId; now: string },
): Cluster[] {
  return clusters.map((cluster) =>
    cluster.id === input.id
      ? ClusterSchema.parse({
          ...cluster,
          name: input.name.trim(),
          addresses: input.addresses,
          updatedAt: input.now,
        })
      : cluster,
  );
}

export function removeCluster(clusters: readonly Cluster[], id: ClusterId): Cluster[] {
  return clusters.filter((cluster) => cluster.id !== id);
}

/** Returns the same array when the entry host did not change. */
export function recordEntryHost(
  clusters: readonly Cluster[],
  input: { id: ClusterId; hostId: string },
): readonly Cluster[] {
  const current = clusters.find((cluster) => cluster.id === input.id);
  if (!current || current.entryHostId === input.hostId) return clusters;
  return clusters.map((cluster) =>
    cluster.id === input.id ? { ...cluster, entryHostId: input.hostId } : cluster,
  );
}
