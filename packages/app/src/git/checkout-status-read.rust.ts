// Rust builds: one read of a checkout's status from the subscription store. It holds the
// workspace's `git.status` topic (watchCheckoutStatus) until the first value, so a status the
// workspace feed or an open panel already holds answers at once.

import type { CheckoutStatusResponse } from "@getpaseo/protocol/messages";
import { watchCheckoutStatus } from "./checkout-status-topic";
import type { CheckoutStatusClient } from "./checkout-status-read";

export type { CheckoutStatusClient } from "./checkout-status-read";

/** Matches the connection's default call timeout. */
const READ_TIMEOUT_MS = 60_000;

export function readCheckoutStatus(
  _client: CheckoutStatusClient,
  serverId: string,
  cwd: string,
): Promise<CheckoutStatusResponse["payload"]> {
  return new Promise((resolve, reject) => {
    let settled = false;
    let stop: (() => void) | null = null;
    const settle = (finish: () => void) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      // The first answer can arrive while watchCheckoutStatus is still starting.
      queueMicrotask(() => stop?.());
      finish();
    };
    const timer = setTimeout(
      () => settle(() => reject(new Error(`Timed out reading the git status of ${cwd}`))),
      READ_TIMEOUT_MS,
    );
    stop = watchCheckoutStatus(serverId, cwd, {
      status: (status) => settle(() => resolve(status)),
      missing: () => settle(() => reject(new Error(`No workspace at ${cwd}`))),
    });
  });
}
