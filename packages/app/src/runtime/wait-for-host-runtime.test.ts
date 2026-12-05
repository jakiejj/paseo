import { describe, expect, it } from "vitest";
import { waitForHostRuntime, type HostRuntimeWaitDeps } from "./wait-for-host-runtime";

function fakeDeps(initiallyKnown: boolean) {
  let known = initiallyKnown;
  const listeners = new Set<() => void>();
  const timers = new Map<number, () => void>();
  let nextTimer = 1;
  let discoveries = 0;
  const deps: HostRuntimeWaitDeps = {
    hasRuntime: () => known,
    subscribe: (listener) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    startDiscovery: () => {
      discoveries += 1;
    },
    setTimer: (callback) => {
      const id = nextTimer++;
      timers.set(id, callback);
      return id;
    },
    clearTimer: (handle) => {
      timers.delete(handle as number);
    },
  };
  return {
    deps,
    discoveries: () => discoveries,
    /** The host shows up through discovery. */
    becomeKnown: () => {
      known = true;
      for (const listener of listeners) listener();
    },
    /** The timeout fires. */
    expireTimer: () => {
      for (const [id, callback] of timers) {
        timers.delete(id);
        callback();
      }
    },
    pendingListeners: () => listeners.size,
  };
}

describe("waitForHostRuntime", () => {
  it("resolves at once when the runtime already exists, without discovery", async () => {
    const fake = fakeDeps(true);
    await expect(waitForHostRuntime(fake.deps, 15_000)).resolves.toBe(true);
    expect(fake.discoveries()).toBe(0);
  });

  it("opens once a routed host is discovered before the timeout", async () => {
    const fake = fakeDeps(false);
    const pending = waitForHostRuntime(fake.deps, 15_000);
    expect(fake.discoveries()).toBe(1);
    fake.becomeKnown();
    await expect(pending).resolves.toBe(true);
    expect(fake.pendingListeners()).toBe(0);
  });

  it("reports a host that never appears as missing after the timeout, and stops listening", async () => {
    const fake = fakeDeps(false);
    const pending = waitForHostRuntime(fake.deps, 15_000);
    fake.expireTimer();
    await expect(pending).resolves.toBe(false);
    expect(fake.pendingListeners()).toBe(0);
  });
});
