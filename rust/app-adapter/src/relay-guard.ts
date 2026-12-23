import { isRelayClientWebSocketUrl } from "@getpaseo/protocol/daemon-endpoints";
import type { DaemonTransport } from "./transport-types";

// The relay is untrusted: it may see routing and ciphertext, never a token, an invitation or any
// other header. The app's encrypted transport (packages/app/src/rust-host/relay) opens the relay
// socket itself and hands this client a URL inside the tunnel, so a relay URL that reaches this
// client is always a mistake.

const ROUTING_PARAMS = new Set(["serverId", "role", "v"]);

/** The iOS socket factory spells these out for an IPv6 relay; both only repeat the URL. */
function repeatsUrl(name: string, value: string, url: URL): boolean {
  const lower = name.toLowerCase();
  if (lower === "host") return value === url.host;
  return (
    lower === "origin" && value === `${url.protocol === "wss:" ? "https" : "http"}://${url.host}`
  );
}

const REFUSAL = "Relay connections need the encrypted transport";

/** Whether `config` asks this client to dial a relay itself. */
export function dialsRelayDirectly(config: { url: string; e2ee?: { enabled?: boolean } }): boolean {
  return config.e2ee?.enabled === true || isRelayClientWebSocketUrl(config.url);
}

/**
 * Whether `factory` is the app's encrypted relay transport, which marks itself `relayed`. Its URL
 * is the daemon's own inside the tunnel, so the URL alone reads as a loopback connection.
 */
export function isRelayedFactory(factory: object | undefined): boolean {
  return (factory as { relayed?: unknown } | undefined)?.relayed === true;
}

/** A transport factory that opens nothing. */
export function refuseRelay(): DaemonTransport {
  throw new Error(REFUSAL);
}

export function assertNotRelay(url: string): void {
  if (isRelayClientWebSocketUrl(url)) refuseRelay();
}

/** Every socket this module's factories open passes here, the encrypted transport's included. */
export function assertRelayRoutingOnly(
  url: string,
  options?: { headers?: Record<string, string>; protocols?: string[] },
): void {
  if (!isRelayClientWebSocketUrl(url)) return;
  const parsed = new URL(url);
  const onlyRouting =
    !parsed.username &&
    !parsed.password &&
    Array.from(parsed.searchParams.keys()).every((name) => ROUTING_PARAMS.has(name)) &&
    Object.entries(options?.headers ?? {}).every(([name, value]) =>
      repeatsUrl(name, value, parsed),
    ) &&
    (options?.protocols ?? []).length === 0;
  if (!onlyRouting) throw new Error("A relay socket carries routing only");
}
