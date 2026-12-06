import type { SessionOutboundMessage } from "@getpaseo/protocol/messages";

export type SubscriptionSnapshot<T> = T & { subscriptionId: string };

export interface SubscriptionObserver<T> {
  snapshot(snapshot: T): void;
  update(message: SessionOutboundMessage): void;
  binary?(payload: Uint8Array): void;
  error?(error: unknown): void;
}

export interface OwnedSubscription<T> {
  readonly subscriptionId: string | null;
  readonly ready: Promise<SubscriptionSnapshot<T>>;
  subscribe(observer: SubscriptionObserver<SubscriptionSnapshot<T>>): () => void;
  release(): Promise<void>;
}

/**
 * The producer side of an OwnedSubscription. The old client re-delivers the
 * latest snapshot to late observers and after reconnects; this keeps that.
 */
export interface OwnedController<T> {
  readonly subscription: OwnedSubscription<T>;
  readonly released: boolean;
  snapshot(value: T): void;
  update(message: unknown): void;
  fail(error: unknown): void;
}

let nextLocalId = 0;

export function createOwned<T>(
  onRelease: () => void | Promise<void>,
  signal?: AbortSignal,
): OwnedController<T> {
  const id = `adapter-sub-${++nextLocalId}`;
  const observers = new Set<SubscriptionObserver<SubscriptionSnapshot<T>>>();
  let current: SubscriptionSnapshot<T> | null = null;
  let failure: { error: unknown } | null = null;
  let settled = false;
  let released = false;
  let resolve!: (v: SubscriptionSnapshot<T>) => void;
  let reject!: (e: unknown) => void;
  const ready = new Promise<SubscriptionSnapshot<T>>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  // A rejected `ready` nobody awaits must not crash the app.
  ready.catch(() => undefined);

  const release = async () => {
    if (released) return;
    released = true;
    observers.clear();
    if (!settled) {
      settled = true;
      reject(new Error("Subscription released"));
    }
    await onRelease();
  };
  signal?.addEventListener("abort", () => void release(), { once: true });

  const subscription: OwnedSubscription<T> = {
    get subscriptionId() {
      return released ? null : id;
    },
    ready,
    subscribe(observer) {
      observers.add(observer);
      if (current) observer.snapshot(current);
      else if (failure) observer.error?.(failure.error);
      return () => observers.delete(observer);
    },
    release,
  };

  return {
    subscription,
    get released() {
      return released;
    },
    snapshot(value) {
      if (released) return;
      current = { ...(value as object), subscriptionId: id } as SubscriptionSnapshot<T>;
      if (!settled) {
        settled = true;
        resolve(current);
      }
      for (const o of Array.from(observers)) o.snapshot(current);
    },
    update(message) {
      if (released) return;
      for (const o of Array.from(observers)) o.update(message as SessionOutboundMessage);
    },
    fail(error) {
      if (released) return;
      failure = { error };
      if (!settled) {
        settled = true;
        reject(error);
      }
      for (const o of Array.from(observers)) o.error?.(error);
    },
  };
}

/** A subscription that fails right away, for features this host does not have. */
export function failedOwned<T>(error: unknown): OwnedSubscription<T> {
  const c = createOwned<T>(() => undefined);
  c.fail(error);
  return c.subscription;
}
