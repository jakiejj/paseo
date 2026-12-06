import type { Cluster, ClusterId, EntryAddress } from "./model";

export interface EntryAttemptFailure {
  address: EntryAddress;
  error: unknown;
}

export class ClusterUnreachableError extends Error {
  readonly attempts: EntryAttemptFailure[];

  constructor(attempts: EntryAttemptFailure[]) {
    super(`No entry address answered (${attempts.length} tried)`);
    this.name = "ClusterUnreachableError";
    this.attempts = attempts;
  }
}

export interface EntryDial<Result> {
  address: EntryAddress;
  result: Result;
}

/** Tries each address in list order and returns the first that answers. */
export async function dialInOrder<Result>(input: {
  addresses: readonly EntryAddress[];
  dial: (address: EntryAddress) => Promise<Result>;
}): Promise<EntryDial<Result>> {
  const attempts: EntryAttemptFailure[] = [];
  for (const address of input.addresses) {
    try {
      return { address, result: await input.dial(address) };
    } catch (error) {
      attempts.push({ address, error });
    }
  }
  throw new ClusterUnreachableError(attempts);
}

/** How the app's host runtime sees a cluster's entry host. */
export type EntryHostState = "online" | "pending" | "down" | "missing";

export interface ClusterConnectorDeps {
  /**
   * Connects to one address with the cluster's token and saves it as the entry host. The host is
   * labelled with its own name, like the members routed through it; the cluster name labels only
   * the switcher.
   */
  probe(input: { address: EntryAddress; token: string }): Promise<{ hostId: string }>;
  /** Drops the host profile of an entry host the cluster no longer answers on. */
  forgetHost(hostId: string): Promise<void>;
  recordEntryHost(input: { id: ClusterId; hostId: string }): void;
  getToken(id: ClusterId): Promise<string | null>;
  entryHostState(hostId: string): EntryHostState;
  now(): number;
}

export class ClusterTokenMissingError extends Error {
  readonly clusterId: ClusterId;

  constructor(clusterId: ClusterId) {
    super(`Cluster ${clusterId} has no client token`);
    this.name = "ClusterTokenMissingError";
    this.clusterId = clusterId;
  }
}

/** Minimum time between two automatic walks over one cluster's addresses. */
export const CLUSTER_RETRY_MS = 30_000;

/**
 * Keeps each cluster reachable through its entry addresses. Once connected, the adapter fails over
 * between members itself (rust/app-adapter README, "Failover"); this covers what it cannot: a cold
 * start or a long outage where the saved entry host does not answer, so no member list was ever
 * learned. It then walks the cluster's addresses in order and moves the entry host to the first
 * one that answers.
 */
export class ClusterConnector {
  private readonly deps: ClusterConnectorDeps;
  private readonly inFlight = new Map<ClusterId, Promise<string>>();
  private readonly lastAttemptAt = new Map<ClusterId, number>();

  constructor(deps: ClusterConnectorDeps) {
    this.deps = deps;
  }

  /** Walks the addresses now. Resolves to the host id that answered. */
  connect(cluster: Cluster): Promise<string> {
    const running = this.inFlight.get(cluster.id);
    if (running) return running;
    this.lastAttemptAt.set(cluster.id, this.deps.now());
    const attempt = this.walk(cluster).finally(() => this.inFlight.delete(cluster.id));
    this.inFlight.set(cluster.id, attempt);
    return attempt;
  }

  /** Starts a walk for every cluster whose entry host is down or was never reached. */
  reconcile(clusters: readonly Cluster[]): void {
    for (const cluster of clusters) {
      if (!this.needsWalk(cluster)) continue;
      this.connect(cluster).catch(() => undefined);
    }
  }

  forget(id: ClusterId): void {
    this.lastAttemptAt.delete(id);
  }

  private needsWalk(cluster: Cluster): boolean {
    if (this.inFlight.has(cluster.id)) return false;
    const state = cluster.entryHostId ? this.deps.entryHostState(cluster.entryHostId) : "missing";
    if (state === "online" || state === "pending") return false;
    const last = this.lastAttemptAt.get(cluster.id);
    return last === undefined || this.deps.now() - last >= CLUSTER_RETRY_MS;
  }

  private async walk(cluster: Cluster): Promise<string> {
    const token = await this.deps.getToken(cluster.id);
    if (!token) throw new ClusterTokenMissingError(cluster.id);
    const { result } = await dialInOrder({
      addresses: cluster.addresses,
      dial: (address) => this.deps.probe({ address, token }),
    });
    const previous = cluster.entryHostId;
    if (previous && previous !== result.hostId) await this.deps.forgetHost(previous);
    this.deps.recordEntryHost({ id: cluster.id, hostId: result.hostId });
    return result.hostId;
  }
}
