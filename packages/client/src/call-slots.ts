// The daemon refuses a call with `limit_exceeded` once a connection has 64 calls in flight
// (rust/crates/core/src/server.rs MAX_CALLS_IN_FLIGHT). A client that sets `maxCallsInFlight` keeps
// its calls under that bound, so a burst (a connect that fetches many workspaces, agents and hosts)
// waits in the client instead of being refused.
/** Sends of a call the daemon still refuses for its limit, before the refusal is thrown. */
export const CALL_LIMIT_RETRY_ATTEMPTS = 8;

/** Counting slots: `acquire` waits while `size` holders are out, then resolves with a release. */
export class CallSlots {
  private free: number;
  private readonly waiting: Array<() => void> = [];

  constructor(size: number) {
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
