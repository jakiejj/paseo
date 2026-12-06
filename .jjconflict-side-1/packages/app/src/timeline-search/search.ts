// The fan-out behind timeline search: one `agent.search` per connected host, merged as answers
// arrive, so a slow or offline host never holds back the others.

import type { TopicSource } from "@/subscriptions/source";
import {
  mergeTimelineSearchHits,
  type TimelineSearchHit,
  type TimelineSearchHostRef,
  toTimelineSearchHit,
  wireTimelineSearchHitsSchema,
} from "./model";

export interface TimelineSearchHost extends TimelineSearchHostRef {
  source: TopicSource;
}

export interface TimelineSearchFailure {
  serverId: string;
  hostLabel: string;
  message: string;
}

export interface TimelineSearchState {
  /** The query the hits answer; empty when idle. */
  query: string;
  hits: readonly TimelineSearchHit[];
  /** Hosts asked for `query` that have not answered yet. */
  pending: readonly string[];
  failures: readonly TimelineSearchFailure[];
}

export const IDLE_TIMELINE_SEARCH: TimelineSearchState = {
  query: "",
  hits: [],
  pending: [],
  failures: [],
};

/** Hits asked of each host, and kept after the merge. */
export const TIMELINE_SEARCH_LIMIT = 20;
export const TIMELINE_SEARCH_DEBOUNCE_MS = 150;

export interface TimelineSearchOptions {
  limit?: number;
  debounceMs?: number;
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export class TimelineSearch {
  private state: TimelineSearchState = IDLE_TIMELINE_SEARCH;
  private readonly listeners = new Set<() => void>();
  private readonly limit: number;
  private readonly debounceMs: number;
  /** Bumped by every `search`; answers for an older generation are dropped. */
  private generation = 0;
  private timer: ReturnType<typeof setTimeout> | null = null;

  constructor(options: TimelineSearchOptions = {}) {
    this.limit = options.limit ?? TIMELINE_SEARCH_LIMIT;
    this.debounceMs = options.debounceMs ?? TIMELINE_SEARCH_DEBOUNCE_MS;
  }

  getState(): TimelineSearchState {
    return this.state;
  }

  subscribe(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  /**
   * Asks every host for `query` after the debounce. The previous hits stay until the new answers
   * replace them, so the list does not blink empty on each keystroke. An empty query is idle (the
   * daemon refuses one).
   */
  search(query: string, hosts: readonly TimelineSearchHost[]): void {
    this.generation += 1;
    this.clearTimer();
    const trimmed = query.trim();
    if (!trimmed || hosts.length === 0) {
      this.publish({ ...IDLE_TIMELINE_SEARCH, query: trimmed });
      return;
    }
    const generation = this.generation;
    this.publish({
      query: trimmed,
      hits: this.state.hits,
      pending: hosts.map((host) => host.serverId),
      failures: [],
    });
    this.timer = setTimeout(() => {
      this.timer = null;
      this.fanOut(generation, trimmed, hosts);
    }, this.debounceMs);
  }

  /** Stops answers in flight from landing and goes idle. */
  reset(): void {
    this.generation += 1;
    this.clearTimer();
    this.publish(IDLE_TIMELINE_SEARCH);
  }

  private fanOut(generation: number, query: string, hosts: readonly TimelineSearchHost[]): void {
    const answered = new Map<string, readonly TimelineSearchHit[]>();
    const failures: TimelineSearchFailure[] = [];
    const settle = (host: TimelineSearchHost) => {
      if (generation !== this.generation) return;
      const pending = this.state.pending.filter((id) => id !== host.serverId);
      this.publish({
        query,
        hits: this.settledHits(answered, pending),
        pending,
        failures: [...failures],
      });
    };
    for (const host of hosts) {
      void this.ask(host, query).then((answer) => {
        if (answer.ok) answered.set(host.serverId, answer.hits);
        else failures.push(answer.failure);
        settle(host);
        return undefined;
      });
    }
  }

  /** Until the first host answers, the previous query's hits stand in. */
  private settledHits(
    answered: ReadonlyMap<string, readonly TimelineSearchHit[]>,
    pending: readonly string[],
  ): readonly TimelineSearchHit[] {
    if (answered.size > 0) return mergeTimelineSearchHits([...answered.values()], this.limit);
    return pending.length > 0 ? this.state.hits : [];
  }

  private async ask(
    host: TimelineSearchHost,
    query: string,
  ): Promise<
    { ok: true; hits: TimelineSearchHit[] } | { ok: false; failure: TimelineSearchFailure }
  > {
    try {
      const value = await host.source.call("agent.search", { query, limit: this.limit });
      const hits = wireTimelineSearchHitsSchema
        .parse(value)
        .map((wire) => toTimelineSearchHit(host, wire));
      return { ok: true, hits };
    } catch (error) {
      return {
        ok: false,
        failure: {
          serverId: host.serverId,
          hostLabel: host.hostLabel,
          message: errorMessage(error),
        },
      };
    }
  }

  private clearTimer(): void {
    if (this.timer === null) return;
    clearTimeout(this.timer);
    this.timer = null;
  }

  private publish(state: TimelineSearchState): void {
    this.state = state;
    for (const listener of this.listeners) listener();
  }
}
