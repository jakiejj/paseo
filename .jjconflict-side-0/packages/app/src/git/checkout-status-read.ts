// One read of a checkout's status. The TypeScript daemon's builds call `getCheckoutStatus`; Rust
// builds resolve checkout-status-read.rust.ts, which reads it from the subscription store.

import type { CheckoutStatusResponse } from "@getpaseo/protocol/messages";

export interface CheckoutStatusClient {
  getCheckoutStatus: (cwd: string) => Promise<CheckoutStatusResponse["payload"]>;
}

export async function readCheckoutStatus(
  client: CheckoutStatusClient,
  _serverId: string,
  cwd: string,
): Promise<CheckoutStatusResponse["payload"]> {
  return await client.getCheckoutStatus(cwd);
}
