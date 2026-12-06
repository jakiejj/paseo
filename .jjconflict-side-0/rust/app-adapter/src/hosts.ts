// The app builds one DaemonClient per connected host. For a cluster member it
// passes `createHostChannelTransport(origin, serverId, ...)` as the transport
// factory. In the Rust protocol that member is reached over the origin's own
// socket by setting `host` on each message, so this returns a marker the
// DaemonClient constructor recognises instead of a real transport.

import { type DaemonClient, ROUTE, type RouteMarker } from "./daemon-client";
import { DaemonConnectionError } from "./errors";
import type { DaemonTransportFactory } from "./transport-types";

export function createHostChannelTransport(
  origin: DaemonClient,
  serverId: string,
  _clientId?: string,
  _logger?: unknown,
): DaemonTransportFactory {
  const factory = (() => {
    throw new DaemonConnectionError("A routed host shares its origin's connection");
  }) as unknown as DaemonTransportFactory & { [ROUTE]: RouteMarker };
  factory[ROUTE] = { origin, host: serverId };
  return factory;
}
