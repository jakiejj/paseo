import {
  addCluster,
  type Cluster,
  type ClusterId,
  type ClusterInput,
  recordEntryHost,
  removeCluster,
  updateCluster,
} from "./model";
import {
  type ClusterStorageBackends,
  deleteClusterToken,
  loadClusters,
  loadClusterToken,
  saveClusters,
  saveClusterToken,
} from "./persistence";

export type ClusterListState =
  | { status: "loading"; clusters: readonly Cluster[] }
  | { status: "ready"; clusters: readonly Cluster[] };

export interface ClusterEdit extends ClusterInput {
  id: ClusterId;
  /** A new token, or null to keep the stored one. */
  token: string | null;
}

/**
 * The persisted cluster list. Every change is written before the promise resolves, and writes
 * run one at a time in call order, so a later edit never lands under an earlier one.
 */
export class ClusterList {
  private state: ClusterListState = { status: "loading", clusters: [] };
  private readonly listeners = new Set<() => void>();
  private readonly backends: ClusterStorageBackends;
  private readonly createId: () => ClusterId;
  private readonly now: () => string;
  private writeTail: Promise<void> = Promise.resolve();
  private hydration: Promise<void> | null = null;

  constructor(input: {
    backends: ClusterStorageBackends;
    createId: () => ClusterId;
    now?: () => string;
  }) {
    this.backends = input.backends;
    this.createId = input.createId;
    this.now = input.now ?? (() => new Date().toISOString());
  }

  getState(): ClusterListState {
    return this.state;
  }

  subscribe(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  hydrate(): Promise<void> {
    this.hydration ??= this.load();
    return this.hydration;
  }

  private async load(): Promise<void> {
    const clusters = await loadClusters(this.backends.list);
    this.publish({ status: "ready", clusters });
  }

  getCluster(id: ClusterId): Cluster | null {
    return this.state.clusters.find((cluster) => cluster.id === id) ?? null;
  }

  getToken(id: ClusterId): Promise<string | null> {
    return loadClusterToken(this.backends.tokens, id);
  }

  async add(input: ClusterInput & { token: string }): Promise<Cluster> {
    await this.hydrate();
    const id = this.createId();
    const clusters = addCluster(this.state.clusters, { ...input, id, now: this.now() });
    await this.write(clusters, async () => {
      await saveClusterToken(this.backends.tokens, { id, token: input.token });
    });
    const added = this.getCluster(id);
    if (!added) throw new Error(`Cluster ${id} was removed while it was being added`);
    return added;
  }

  async update(edit: ClusterEdit): Promise<void> {
    await this.hydrate();
    const clusters = updateCluster(this.state.clusters, { ...edit, now: this.now() });
    const token = edit.token;
    await this.write(clusters, async () => {
      if (token !== null) await saveClusterToken(this.backends.tokens, { id: edit.id, token });
    });
  }

  async remove(id: ClusterId): Promise<void> {
    await this.hydrate();
    await this.write(removeCluster(this.state.clusters, id), async () => {
      await deleteClusterToken(this.backends.tokens, id);
    });
  }

  async recordEntryHost(input: { id: ClusterId; hostId: string }): Promise<void> {
    const clusters = recordEntryHost(this.state.clusters, input);
    if (clusters === this.state.clusters) return;
    await this.write(clusters, async () => undefined);
  }

  private write(clusters: readonly Cluster[], alsoWrite: () => Promise<void>): Promise<void> {
    this.publish({ status: "ready", clusters });
    const write = this.writeTail.then(async () => {
      await alsoWrite();
      return saveClusters(this.backends.list, clusters);
    });
    this.writeTail = write.catch(() => undefined);
    return write;
  }

  private publish(state: ClusterListState): void {
    this.state = state;
    for (const listener of this.listeners) listener();
  }
}
