/**
 * Waits for a host runtime to appear, for a link to a host this app learns about through
 * cluster discovery. Resolves `true` as soon as the runtime exists, `false` after `timeoutMs`.
 */
export interface HostRuntimeWaitDeps {
  hasRuntime: () => boolean;
  subscribe: (listener: () => void) => () => void;
  /** Asks the connected hosts for a fresh discovery pass, so a missing host gets added. */
  startDiscovery: () => void;
  setTimer: (callback: () => void, ms: number) => unknown;
  clearTimer: (handle: unknown) => void;
}

export function waitForHostRuntime(deps: HostRuntimeWaitDeps, timeoutMs: number): Promise<boolean> {
  if (deps.hasRuntime()) return Promise.resolve(true);
  return new Promise((resolve) => {
    let unsubscribe: (() => void) | null = null;
    let timer: unknown = null;
    const finish = (found: boolean) => {
      if (timer !== null) deps.clearTimer(timer);
      unsubscribe?.();
      resolve(found);
    };
    timer = deps.setTimer(() => finish(false), timeoutMs);
    unsubscribe = deps.subscribe(() => {
      if (deps.hasRuntime()) finish(true);
    });
    if (deps.hasRuntime()) {
      finish(true);
      return;
    }
    deps.startDiscovery();
  });
}
