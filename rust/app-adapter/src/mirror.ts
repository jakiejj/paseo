// A refcounted local copy of one collection topic (`agents`, `workspaces`,
// `projects`, `attention`, `terminals`, `hosts`). Several old observe* calls
// read the same Rust topic, so each DaemonClient keeps one subscription per
// topic and fans changes out.

import type { Connection, SubHandle } from "./connection";
import { DaemonConnectionError, type DaemonRpcError } from "./errors";
import type { CollectionDelta } from "./wire";

/** Backoff for reopening a topic the daemon closed while it is still held. */
export const REOPEN_BASE_MS = 250;
export const REOPEN_MAX_MS = 30_000;

export function reopenDelay(failures: number): number {
  return Math.min(REOPEN_MAX_MS, REOPEN_BASE_MS * 2 ** Math.min(failures, 10));
}

export type CollectionChange<T> =
  | { kind: "reset" }
  | { kind: "upsert"; item: T; prev: T | undefined }
  | { kind: "remove"; id: string; prev: T | undefined };

export class Collection<T extends { id: string }> {
  readonly items = new Map<string, T>();
  private refs = 0;
  private sub: SubHandle | null = null;
  private synced = false;
  private failure: DaemonRpcError | null = null;
  private waiters: { resolve(): void; reject(e: unknown): void }[] = [];
  private reopenTimer: ReturnType<typeof setTimeout> | null = null;
  /** `closed` messages since the last snapshot, for the reopen backoff. */
  private failures = 0;
  private readonly listeners = new Set<(change: CollectionChange<T>) => void>();

  constructor(
    private readonly conn: Connection,
    readonly topic: string,
    private readonly host?: string,
  ) {}

  acquire(): () => void {
    this.refs += 1;
    if (!this.sub && !this.reopenTimer) this.open();
    let released = false;
    return () => {
      if (released) return;
      released = true;
      this.refs -= 1;
      if (this.refs === 0) {
        this.sub?.close();
        this.sub = null;
        this.synced = false;
        this.failures = 0;
        if (this.reopenTimer) clearTimeout(this.reopenTimer);
        this.reopenTimer = null;
        // Nobody holds the topic, so no snapshot is coming for these.
        this.rejectWaiters(new DaemonConnectionError(`${this.topic} subscription released`));
      }
    };
  }

  private rejectWaiters(error: unknown): void {
    const waiters = this.waiters;
    this.waiters = [];
    for (const w of waiters) w.reject(error);
  }

  whenSynced(): Promise<void> {
    if (this.synced) return Promise.resolve();
    const dead = this.conn.deadError();
    if (dead) return Promise.reject(dead);
    // While a reopen is pending, wait for its snapshot instead.
    if (this.failure && !this.sub && !this.reopenTimer) return Promise.reject(this.failure);
    return new Promise((resolve, reject) => this.waiters.push({ resolve, reject }));
  }

  get isSynced(): boolean {
    return this.synced;
  }

  onChange(listener: (change: CollectionChange<T>) => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  /** Acquire, wait for the snapshot, read, release. For one-shot fetches. */
  async read<R>(fn: (items: Map<string, T>) => R): Promise<R> {
    const release = this.acquire();
    try {
      await this.whenSynced();
      return fn(this.items);
    } finally {
      release();
    }
  }

  private open(): void {
    this.failure = null;
    this.sub = this.conn.subscribe(
      this.topic,
      {},
      {
        snapshot: (value) => {
          if (Array.isArray(value)) {
            this.items.clear();
            for (const item of value as T[]) this.items.set(item.id, item);
            this.emit({ kind: "reset" });
          }
          this.synced = true;
          this.failures = 0;
          const waiters = this.waiters;
          this.waiters = [];
          for (const w of waiters) w.resolve();
        },
        delta: (value) => {
          const delta = value as CollectionDelta<T>;
          if (delta.op === "upsert") {
            const prev = this.items.get(delta.item.id);
            this.items.set(delta.item.id, delta.item);
            this.emit({ kind: "upsert", item: delta.item, prev });
          } else if (delta.op === "remove") {
            const prev = this.items.get(delta.id);
            this.items.delete(delta.id);
            this.emit({ kind: "remove", id: delta.id, prev });
          }
        },
        closed: (error) => {
          this.sub = null;
          this.synced = false;
          this.failure = error;
          this.rejectWaiters(error);
          // Still held (a routed host went away, the daemon restarted the topic): reopen,
          // or every observer keeps stale data while the connection looks fine.
          if (this.refs > 0) this.scheduleReopen();
        },
        stalled: (error) => this.rejectWaiters(error),
      },
      { host: this.host },
    );
  }

  private scheduleReopen(): void {
    // A closed client never answers a reopen.
    if (this.reopenTimer || this.conn.getState().status === "disposed") return;
    const delay = reopenDelay(this.failures);
    this.failures += 1;
    this.reopenTimer = setTimeout(() => {
      this.reopenTimer = null;
      if (this.refs > 0 && !this.sub) this.open();
    }, delay);
  }

  private emit(change: CollectionChange<T>): void {
    for (const l of Array.from(this.listeners)) l(change);
  }
}
