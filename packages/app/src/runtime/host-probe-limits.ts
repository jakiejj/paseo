// Probes through a routed origin share the origin's one socket, and the daemon answers more than
// 64 calls in flight on a connection with `limit_exceeded`. A refused probe says nothing about the
// member it probes, so it is retried soon rather than reported as the member being offline.

import { DaemonRpcError } from "@getpaseo/client/internal/daemon-client";

/** Routed probes through one origin at a time: a reconnect burst stays under the daemon's limit. */
export const ROUTED_PROBES_PER_ORIGIN = 8;

const LIMIT_RETRY_BASE_MS = 2_000;
const LIMIT_RETRY_MAX_MS = 30_000;

export function isLimitExceededError(error: unknown): boolean {
  return error instanceof DaemonRpcError && error.code === "limit_exceeded";
}

/** Retry delay after the `attempt`-th refusal in a row (0-based): 2s, 4s, ... capped at 30s. */
export function limitRetryDelayMs(attempt: number): number {
  return Math.min(LIMIT_RETRY_BASE_MS * 2 ** attempt, LIMIT_RETRY_MAX_MS);
}

/** Counting slots: `acquire` waits while `size` holders are out, then resolves with a release. */
export class SlotLimiter {
  private free: number;
  private readonly waiting: Array<() => void> = [];

  constructor(private readonly size: number) {
    this.free = size;
  }

  acquire(): Promise<() => void> {
    if (this.free > 0) {
      this.free -= 1;
      return Promise.resolve(this.releaseOnce());
    }
    return new Promise((resolve) => {
      this.waiting.push(() => resolve(this.releaseOnce()));
    });
  }

  private releaseOnce(): () => void {
    let released = false;
    return () => {
      if (released) return;
      released = true;
      const next = this.waiting.shift();
      if (next) next();
      else this.free += 1;
    };
  }
}

/**
 * The slot a probe holds while it runs: a routed member's probe takes its origin's slot, any other
 * probe takes none. Resolves with the release.
 */
export async function acquireProbeSlot(connection: {
  type: string;
  originServerId?: string;
}): Promise<() => void> {
  if (connection.type !== "routed" || !connection.originServerId) return () => undefined;
  return routedProbeSlots.acquire(connection.originServerId);
}

/** One limiter per routed origin, shared by every member routed through it. */
class KeyedSlots {
  private readonly limiters = new Map<string, SlotLimiter>();

  constructor(private readonly size: number) {}

  acquire(key: string): Promise<() => void> {
    let limiter = this.limiters.get(key);
    if (!limiter) {
      limiter = new SlotLimiter(this.size);
      this.limiters.set(key, limiter);
    }
    return limiter.acquire();
  }
}

export const routedProbeSlots = new KeyedSlots(ROUTED_PROBES_PER_ORIGIN);

/**
 * Runs `attempt` again while the origin refuses it with `limit_exceeded`, waiting as a probe retry
 * does. A refusal means the origin is busy, not that the member is gone, so the member stays
 * connecting until the origin has room. Any other error, or the last refusal, is thrown.
 */
export async function retryWhileLimited<T>(
  attempt: () => Promise<T>,
  options: { maxAttempts: number; wait?: (ms: number) => Promise<void> },
): Promise<T> {
  const wait = options.wait ?? ((ms: number) => new Promise<void>((done) => setTimeout(done, ms)));
  for (let tryNumber = 0; ; tryNumber += 1) {
    try {
      return await attempt();
    } catch (error) {
      if (!isLimitExceededError(error) || tryNumber + 1 >= options.maxAttempts) throw error;
      await wait(limitRetryDelayMs(tryNumber));
    }
  }
}
