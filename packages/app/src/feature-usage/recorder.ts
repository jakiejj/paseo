// Batches feature counts and sends them to the host. Counts are held in memory while the host is
// unreachable, up to `maxIds` distinct ids; further new ids are dropped.

export interface FeatureUsageCount {
  id: string;
  n: number;
}

export interface FeatureUsagePayload {
  counts: FeatureUsageCount[];
  /** The full registry, sent with the first call of each connection. */
  registry?: readonly string[];
}

export type FeatureUsageSend = (payload: FeatureUsagePayload) => Promise<unknown>;

export interface FeatureUsageRecorderOptions {
  send: FeatureUsageSend;
  registry: readonly string[];
  /** Flush this long after the first unsent count. */
  flushMs?: number;
  /** Flush early once this many distinct ids are waiting. */
  batchSize?: number;
  /** Most distinct ids held while offline. */
  maxIds?: number;
}

export class FeatureUsageRecorder {
  private readonly counts = new Map<string, number>();
  private readonly send: FeatureUsageSend;
  private readonly registry: readonly string[];
  private readonly flushMs: number;
  private readonly batchSize: number;
  private readonly maxIds: number;
  private registrySent = false;
  private timer: ReturnType<typeof setTimeout> | null = null;
  private disposed = false;
  private chain: Promise<void> = Promise.resolve();

  constructor(options: FeatureUsageRecorderOptions) {
    this.send = options.send;
    this.registry = options.registry;
    this.flushMs = options.flushMs ?? 30_000;
    this.batchSize = options.batchSize ?? 50;
    this.maxIds = options.maxIds ?? 500;
  }

  record(id: string): void {
    if (this.disposed) return;
    const current = this.counts.get(id);
    if (current === undefined && this.counts.size >= this.maxIds) return;
    this.counts.set(id, (current ?? 0) + 1);
    if (this.counts.size >= this.batchSize) {
      void this.flush();
      return;
    }
    this.schedule();
  }

  /** Send everything waiting. Counts stay buffered if the send fails. Flushes run one at a time. */
  flush(): Promise<void> {
    this.chain = this.chain.then(() => this.sendWaiting());
    return this.chain;
  }

  private async sendWaiting(): Promise<void> {
    this.clearTimer();
    if (this.counts.size === 0) return;
    const sent = new Map(this.counts);
    const payload: FeatureUsagePayload = {
      counts: [...sent].map(([id, n]) => ({ id, n })),
      ...(this.registrySent ? {} : { registry: this.registry }),
    };
    try {
      await this.send(payload);
    } catch {
      this.schedule();
      return;
    }
    this.registrySent = true;
    for (const [id, n] of sent) {
      const left = (this.counts.get(id) ?? 0) - n;
      if (left > 0) this.counts.set(id, left);
      else this.counts.delete(id);
    }
    if (this.counts.size > 0) this.schedule();
  }

  /** A new connection has not yet received the registry. */
  resetConnection(): void {
    this.registrySent = false;
  }

  dispose(): void {
    this.clearTimer();
    this.disposed = true;
  }

  /** Counts not yet sent, for tests and diagnostics. */
  pending(): Record<string, number> {
    return Object.fromEntries(this.counts);
  }

  private schedule(): void {
    if (this.timer !== null || this.disposed) return;
    this.timer = setTimeout(() => {
      this.timer = null;
      void this.flush();
    }, this.flushMs);
  }

  private clearTimer(): void {
    if (this.timer !== null) clearTimeout(this.timer);
    this.timer = null;
  }
}
