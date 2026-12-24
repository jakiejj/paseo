import { i18n } from "@/i18n/i18next";
import type { RustHostClient } from "../client";

/** The host dials the relay when it is turned on; a device can join only after that. */
const RELAY_WAIT_MS = 15_000;
const POLL_MS = 250;

export async function waitFor<T>(read: () => T | null | Promise<T | null>, timeoutMs: number) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const value = await read();
    if (value !== null || Date.now() >= deadline) return value;
    await new Promise((resolve) => setTimeout(resolve, POLL_MS));
  }
}

/** Turns the host's relay on if it is off, and waits until the host has joined it. */
export async function turnRelayOn(client: RustHostClient): Promise<void> {
  if (!(await client.getRelayStatus()).enabled) await client.setRelayEnabled(true);
  let last: string | null | undefined;
  const connected = await waitFor(async () => {
    const status = await client.getRelayStatus();
    last = status.error;
    return status.state === "connected" ? status : null;
  }, RELAY_WAIT_MS);
  if (connected) return;
  const { endpoint } = await client.getRelayStatus();
  throw new Error(last ?? i18n.t("rustRelay.disconnected", { endpoint }));
}
