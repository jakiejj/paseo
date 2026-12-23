// One generic store for every Rust daemon subscription (DESIGN.md D1, D10 stage 3). An entry is
// keyed by `(host, topic, params)`: it holds the topic's state, built from the snapshot and the
// deltas after it. Entries are refcounted; the first holder opens the subscription on the host's
// source and the last one closes it. A closed subscription that is still held reopens with
// backoff, and a new source for a host (a new client after reconnecting) reopens every held entry
// of that host. Hosts are independent: a cluster's app merges per-host entries itself (D11).

import type { TopicHandle, TopicSource } from "./source";

/** A topic's boundary parse failed; the store drops the subscription and starts it fresh. */
export class TopicParseError extends Error {
  constructor(
    readonly topic: string,
    message: string,
  ) {
    super(`${topic}: ${message}`);
    this.name = "TopicParseError";
  }
}

export interface TopicDefinition<State> {
  topic: string;
  /** Throws `TopicParseError` when `value` is not a snapshot of this topic. */
  snapshot(value: unknown): State;
  /** Throws `TopicParseError` when `value` is not a delta of this topic. */
  delta(state: State, value: unknown): State;
  /**
   * For topics that resume through their params instead of the subscription's `seq`
   * (`agent.timeline` and its `since_rev`). The store then never resumes with `from`.
   */
  resume?: TopicResume<State>;
}

export interface TopicResume<State> {
  /**
   * The value to start from: a bounded page loaded by a call, so the subscription after it asks
   * only for what is newer. Called when the entry has no value, and again to refetch it
   * authoritatively: the result then replaces `held`. Throws to retry the open with backoff.
   */
  load?(source: TopicSource, params: unknown, held: State | undefined): Promise<State>;
  /** The params to (re)send the subscription with, given what the entry holds. */
  params(params: unknown, state: State | undefined): unknown;
  /** Merges a snapshot taken with `params(params, state)` into `state`. */
  snapshot(state: State, value: unknown): State;
}

export type TopicState<State> =
  | { status: "loading"; error: Error | null }
  | { status: "live"; value: State }
  /** The last value, while the subscription is closed or the host is offline. */
  | { status: "stale"; value: State; error: Error | null };

export class TopicReleasedError extends Error {
  constructor(readonly topic: string) {
    super(`${topic} subscription released`);
    this.name = "TopicReleasedError";
  }
}

export const REOPEN_BASE_MS = 250;
export const REOPEN_MAX_MS = 30_000;
/**
 * How long each step of an open (the page load, then the subscription) may go unanswered before
 * the store refetches it authoritatively (a fresh page load, or no resume params for a topic
 * without one). A second stall of that refetch is an error: the state says so, and reopens
 * continue on the backoff without hiding it behind "catching up".
 */
export const TOPIC_STALL_MS = 5_000;

/** Each failed open doubles the allowance, so a link slower than the first one still gets there. */
function stallDelay(failures: number): number {
  return Math.min(REOPEN_MAX_MS, TOPIC_STALL_MS * 2 ** Math.min(failures, 10));
}

export class TopicStalledError extends Error {
  constructor(topic: string) {
    super(`${topic} did not answer`);
    this.name = "TopicStalledError";
  }
}

function reopenDelay(failures: number): number {
  return Math.min(REOPEN_MAX_MS, REOPEN_BASE_MS * 2 ** Math.min(failures, 10));
}

const LOADING: TopicState<never> = { status: "loading", error: null };

interface Waiter {
  resolve(): void;
  reject(error: Error): void;
}

interface Entry {
  host: string;
  params: unknown;
  definition: TopicDefinition<unknown>;
  refs: number;
  state: TopicState<unknown>;
  handle: TopicHandle | null;
  /** Identifies the open subscription; callbacks from an older one are ignored. */
  opening: object | null;
  failures: number;
  reopenTimer: ReturnType<typeof setTimeout> | null;
  /** Fires when a step of an open stays unanswered past `stallDelay`. */
  stallTimer: ReturnType<typeof setTimeout> | null;
  /**
   * The next open asks for the authoritative state: a resume the client could not apply, or an
   * open that stalled, loads its page afresh. Cleared when the entry is live again.
   */
  authoritative: boolean;
  waiters: Waiter[];
}

/** Params in a key-order-independent form, so `{a, b}` and `{b, a}` share an entry. */
function canonical(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(canonical).join(",")}]`;
  if (value !== null && typeof value === "object") {
    const keys = Object.keys(value).sort();
    const fields = keys.map((k) => `${JSON.stringify(k)}:${canonical(Reflect.get(value, k))}`);
    return `{${fields.join(",")}}`;
  }
  return JSON.stringify(value) ?? "null";
}

function entryKey(host: string, topic: string, params: unknown): string {
  return `${host}\u0000${topic}\u0000${canonical(params)}`;
}

function valueOf<State>(state: TopicState<State>): State | undefined {
  return state.status === "loading" ? undefined : state.value;
}

export class SubscriptionStore {
  private readonly sources = new Map<string, TopicSource>();
  /** Stops watching each source's reconnects. */
  private readonly unwatch = new Map<string, () => void>();
  private readonly entries = new Map<string, Entry>();
  private readonly listeners = new Set<() => void>();

  /** The host's connection, or null while it is offline. Held entries move to the new source. */
  setSource(host: string, source: TopicSource | null): void {
    if ((this.sources.get(host) ?? null) === source) {
      // Offline before any source arrived (the client was disposed first): settle the waiters.
      if (!source) this.rejectHostWaiters(host);
      return;
    }
    this.unwatch.get(host)?.();
    this.unwatch.delete(host);
    if (source) {
      this.sources.set(host, source);
      const stop = source.onConnected?.(() => this.reopenFailed(host, source));
      if (stop) this.unwatch.set(host, stop);
    } else this.sources.delete(host);
    let changed = false;
    for (const entry of this.entries.values()) {
      if (entry.host !== host) continue;
      this.closeHandle(entry);
      this.markNotLive(entry, null);
      changed = true;
      if (!source) {
        this.rejectWaiters(entry, new TopicReleasedError(entry.definition.topic));
        continue;
      }
      entry.failures = 0;
      this.open(entry, source);
    }
    if (changed) this.notify();
  }

  getSource(host: string): TopicSource | null {
    return this.sources.get(host) ?? null;
  }

  /** Hold `(host, topic, params)`; the returned function releases it. */
  acquire<State>(host: string, definition: TopicDefinition<State>, params: unknown): () => void {
    const key = entryKey(host, definition.topic, params);
    let entry = this.entries.get(key);
    if (!entry) {
      entry = {
        host,
        params,
        definition: definition as TopicDefinition<unknown>,
        refs: 0,
        state: LOADING,
        handle: null,
        opening: null,
        failures: 0,
        reopenTimer: null,
        stallTimer: null,
        authoritative: false,
        waiters: [],
      };
      this.entries.set(key, entry);
    }
    entry.refs += 1;
    const source = this.sources.get(host);
    if (source && !entry.handle && !entry.reopenTimer) this.open(entry, source);
    const held = entry;
    let released = false;
    return () => {
      if (released) return;
      released = true;
      held.refs -= 1;
      if (held.refs > 0) return;
      this.closeHandle(held);
      this.entries.delete(key);
      this.rejectWaiters(held, new TopicReleasedError(held.definition.topic));
    };
  }

  read<State>(
    host: string,
    definition: TopicDefinition<State>,
    params: unknown,
  ): TopicState<State> {
    const entry = this.entries.get(entryKey(host, definition.topic, params));
    return (entry?.state ?? LOADING) as TopicState<State>;
  }

  /**
   * Resolves when the held entry is live. Rejects when it closes before that, when it is released,
   * when its connection stalls, or when the host goes offline (`setSource(host, null)`, also
   * before any source arrived). A dropped socket that is reconnecting keeps it waiting.
   */
  whenLive<State>(
    host: string,
    definition: TopicDefinition<State>,
    params: unknown,
  ): Promise<void> {
    const entry = this.entries.get(entryKey(host, definition.topic, params));
    if (!entry) return Promise.reject(new TopicReleasedError(definition.topic));
    if (entry.state.status === "live") return Promise.resolve();
    return new Promise((resolve, reject) => entry.waiters.push({ resolve, reject }));
  }

  /**
   * Replaces a held entry's value, as when an older page of history loads. Does nothing while
   * the entry has no value. A `TopicParseError` from `next` drops the subscription as a bad delta
   * would.
   */
  update<State>(
    host: string,
    definition: TopicDefinition<State>,
    params: unknown,
    next: (state: State) => State,
  ): void {
    const entry = this.entries.get(entryKey(host, definition.topic, params));
    if (!entry) return;
    const previous = valueOf(entry.state) as State | undefined;
    if (previous === undefined) return;
    const status = entry.state.status;
    const error = entry.state.status === "stale" ? entry.state.error : null;
    if (!this.apply(entry, () => next(previous))) return;
    // A page applied while the subscription is down keeps the entry stale.
    if (status === "stale") entry.state = { status, value: valueOf(entry.state), error };
    this.notify();
  }

  /** Called after any entry changes; read the entries you care about. */
  subscribe(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  private open(entry: Entry, source: TopicSource): void {
    this.armStall(entry, source);
    const load = entry.definition.resume?.load;
    if (load && (entry.authoritative || valueOf(entry.state) === undefined)) {
      this.loadThenOpen(entry, source, load);
      return;
    }
    this.subscribeEntry(entry, source);
  }

  /** Loads the entry's value by a call, then subscribes for what is newer. */
  private loadThenOpen(
    entry: Entry,
    source: TopicSource,
    load: (source: TopicSource, params: unknown, held: unknown) => Promise<unknown>,
  ): void {
    const opening = {};
    entry.opening = opening;
    // Stands in for the subscription while the call runs, so nothing opens a second one.
    entry.handle = {
      close: () => {
        if (entry.opening === opening) entry.opening = null;
      },
    };
    void (async () => {
      let value: unknown;
      try {
        value = await load(source, entry.params, valueOf(entry.state));
      } catch (thrown) {
        if (entry.opening !== opening) return;
        // Anything thrown retries: rethrowing here would leave the placeholder handle in place,
        // and the entry would never open.
        const error = thrown instanceof Error ? thrown : new Error(String(thrown));
        entry.handle = null;
        entry.opening = null;
        this.markNotLive(entry, error);
        this.rejectWaiters(entry, error);
        this.scheduleReopen(entry);
        this.notify();
        return;
      }
      if (entry.opening !== opening) return;
      entry.state = { status: "stale", value, error: null };
      this.armStall(entry, source);
      this.subscribeEntry(entry, source);
    })();
  }

  private subscribeEntry(entry: Entry, source: TopicSource): void {
    const opening = {};
    entry.opening = opening;
    const current = () => entry.opening === opening;
    const resume = entry.definition.resume;
    // Read on every (re)send, so a reconnect resumes from what the entry holds then. A topic with a
    // page load is already on fresh state here: sending it without the resume point would ask for
    // its whole collection, which a slow link cannot deliver before the stall clock runs out.
    const params = resume
      ? () =>
          entry.authoritative && !resume.load
            ? entry.params
            : resume.params(entry.params, valueOf(entry.state))
      : entry.params;
    entry.handle = source.subscribe(
      entry.definition.topic,
      params,
      {
        snapshot: (answer, info) => {
          if (!current()) return;
          // JSON has no undefined: an answer that is not a resume and carries no snapshot had a
          // null one, which a cluster route drops on the way (`workspace.setup` before any run).
          const value = answer === undefined ? null : answer;
          const previous = valueOf(entry.state);
          if (info.resumed && previous !== undefined) {
            entry.state = { status: "live", value: previous };
          } else if (resume && previous !== undefined) {
            if (!this.apply(entry, () => resume.snapshot(previous, value))) return;
          } else if (!this.apply(entry, () => entry.definition.snapshot(value))) return;
          entry.failures = 0;
          this.goLive(entry);
          const waiters = entry.waiters;
          entry.waiters = [];
          for (const waiter of waiters) waiter.resolve();
          this.notify();
        },
        delta: (value) => {
          if (!current()) return;
          const previous = valueOf(entry.state);
          // Deltas only follow a snapshot; one without a base cannot be applied.
          if (previous === undefined) return;
          if (this.apply(entry, () => entry.definition.delta(previous, value))) this.notify();
        },
        interrupted: () => {
          if (!current()) return;
          // The connection owns resubscription. Keep the view and wait for its next answer.
          this.markNotLive(entry, null);
          this.notify();
        },
        stalled: (error) => {
          if (!current()) return;
          this.markNotLive(entry, error);
          this.rejectWaiters(entry, error);
          this.notify();
        },
        closed: (error) => {
          if (!current()) return;
          entry.handle = null;
          entry.opening = null;
          this.markNotLive(entry, error);
          this.rejectWaiters(entry, error);
          this.scheduleReopen(entry);
          this.notify();
        },
      },
      resume ? { resume: false } : undefined,
    );
  }

  /** Runs a parse; a bad payload drops the subscription and reopens it fresh, authoritatively. */
  private apply(entry: Entry, next: () => unknown): boolean {
    try {
      entry.state = { status: "live", value: next() };
      this.goLive(entry);
      return true;
    } catch (error) {
      if (!(error instanceof TopicParseError)) throw error;
      this.closeHandle(entry);
      entry.authoritative = true;
      this.markNotLive(entry, error);
      this.rejectWaiters(entry, error);
      this.scheduleReopen(entry);
      this.notify();
      return false;
    }
  }

  /**
   * The host's connection is back: entries waiting out a reopen backoff open now, with the
   * backoff reset. Open ones are left alone; the connection resubscribes them itself.
   */
  private reopenFailed(host: string, source: TopicSource): void {
    if (this.sources.get(host) !== source) return;
    for (const entry of this.entries.values()) {
      if (entry.host === host) this.retryEntry(entry, source);
    }
  }

  /** Retry a failed shared hold without disrupting other listeners or a live connection. */
  retry<State>(host: string, definition: TopicDefinition<State>, params: unknown): void {
    const entry = this.entries.get(entryKey(host, definition.topic, params));
    const source = this.sources.get(host);
    if (entry && source) this.retryEntry(entry, source);
  }

  private retryEntry(entry: Entry, source: TopicSource): void {
    if (entry.handle || entry.refs === 0) return;
    if (entry.reopenTimer) clearTimeout(entry.reopenTimer);
    entry.reopenTimer = null;
    entry.failures = 0;
    this.open(entry, source);
  }

  private scheduleReopen(entry: Entry): void {
    if (entry.refs === 0 || entry.reopenTimer) return;
    const delay = reopenDelay(entry.failures);
    entry.failures += 1;
    entry.reopenTimer = setTimeout(() => {
      entry.reopenTimer = null;
      const source = this.sources.get(entry.host);
      if (entry.refs > 0 && !entry.handle && source) this.open(entry, source);
    }, delay);
  }

  private goLive(entry: Entry): void {
    entry.authoritative = false;
    if (entry.stallTimer) clearTimeout(entry.stallTimer);
    entry.stallTimer = null;
  }

  /** Starts the stall clock for an open that has not gone live (restarts it on each step). */
  private armStall(entry: Entry, source: TopicSource): void {
    // Only a resumable topic has a catch-up to fall back from; a collection waits as it always did.
    if (!entry.definition.resume) return;
    if (entry.stallTimer) clearTimeout(entry.stallTimer);
    entry.stallTimer = setTimeout(() => {
      entry.stallTimer = null;
      this.stalled(entry, source);
    }, stallDelay(entry.failures));
  }

  /**
   * An open that did not answer in time. The first stall refetches authoritatively; a stall of
   * that refetch ends in an error state, so catch-up can not stay "catching up" forever.
   */
  private stalled(entry: Entry, source: TopicSource): void {
    if (
      entry.refs === 0 ||
      entry.state.status === "live" ||
      this.sources.get(entry.host) !== source
    )
      return;
    const topic = entry.definition.topic;
    const error = new TopicStalledError(topic);
    if (entry.authoritative) {
      console.warn(
        `[TopicStore] ${topic} stalled again after an authoritative refetch; giving up for now`,
        {
          host: entry.host,
        },
      );
      this.closeHandle(entry);
      this.markNotLive(entry, error);
      this.rejectWaiters(entry, error);
      this.scheduleReopen(entry);
      this.notify();
      return;
    }
    console.warn(`[TopicStore] ${topic} did not answer in time; refetching it authoritatively`, {
      host: entry.host,
    });
    entry.authoritative = true;
    this.closeHandle(entry);
    this.open(entry, source);
  }

  private closeHandle(entry: Entry): void {
    if (entry.reopenTimer) clearTimeout(entry.reopenTimer);
    entry.reopenTimer = null;
    if (entry.stallTimer) clearTimeout(entry.stallTimer);
    entry.stallTimer = null;
    entry.opening = null;
    const handle = entry.handle;
    entry.handle = null;
    handle?.close();
  }

  private markNotLive(entry: Entry, error: Error | null): void {
    const value = valueOf(entry.state);
    entry.state =
      value === undefined ? { status: "loading", error } : { status: "stale", value, error };
  }

  private rejectWaiters(entry: Entry, error: Error): void {
    const waiters = entry.waiters;
    entry.waiters = [];
    for (const waiter of waiters) waiter.reject(error);
  }

  private rejectHostWaiters(host: string): void {
    for (const entry of this.entries.values()) {
      if (entry.host === host)
        this.rejectWaiters(entry, new TopicReleasedError(entry.definition.topic));
    }
  }

  private notify(): void {
    for (const listener of Array.from(this.listeners)) listener();
  }
}

/** The app's store: every host's subscriptions. */
export const subscriptions = new SubscriptionStore();
