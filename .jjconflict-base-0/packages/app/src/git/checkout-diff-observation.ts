// A checkout's diff, again after every change. The TypeScript daemon's builds stream it with
// `observeDiff`; Rust builds resolve checkout-diff-observation.rust.ts, which diffs with `git.diff`
// whenever the workspace's `git.status` topic in the subscription store moves.

import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import type { DiffState } from "@getpaseo/client";

export type CheckoutDiffClient = Pick<DaemonClient, "observeDiff">;

export interface CheckoutDiffCompare {
  cwd: string;
  base: { kind: "rev"; rev: string };
  head: { kind: "rev"; rev: string } | { kind: "worktree" };
  mergeBase: boolean;
  ignoreWhitespace?: boolean;
}

export interface CheckoutDiffObserver {
  /** Each new diff of the checkout. */
  diff(state: DiffState): void;
  /** The observation ended; observe again to retry. */
  error(error: unknown): void;
}

/** Observes the diff until the returned function is called. */
export function observeCheckoutDiff(
  client: CheckoutDiffClient,
  _serverId: string,
  compare: CheckoutDiffCompare,
  observer: CheckoutDiffObserver,
): () => void {
  const subscription = client.observeDiff(compare);
  const unsubscribe = subscription.subscribe({
    snapshot: (state) => observer.diff(state),
    update: () => {},
    error: (error) => observer.error(error),
  });
  return () => {
    unsubscribe();
    void subscription.release().catch(console.error);
  };
}
