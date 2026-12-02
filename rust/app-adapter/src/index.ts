// Public entry of the adapter, mirroring the names the app imports from
// `@getpaseo/client`. The typed PaseoApi SDK is not ported: its namespaces
// throw "not supported by this host" when used.

import { DaemonClient } from "./daemon-client";
import { notSupported } from "./errors";
import type { PaseoApi } from "./old-client";

export {
  DaemonAuthenticationError,
  DaemonClient,
  DaemonConnectionError,
  DaemonRpcError,
  getDaemonAuthFailureReason,
  supportsUsageReports,
  type DaemonClientConfig,
} from "./daemon-client";
export { notSupported } from "./errors";

/**
 * Marks a bundle built with this adapter in place of `@getpaseo/client`. The app reads it by name
 * (the real client has no such export) to default a web page to the daemon that served it.
 */
export const RUST_DAEMON_ADAPTER = true;
export { createHostChannelTransport } from "./hosts";
export { registerZstdDecoder, type StreamDecoder, type StreamDecoderFactory } from "./inflate";
export type { OwnedSubscription, SubscriptionObserver, SubscriptionSnapshot } from "./owned";
export { defaultWebSocketFactory, nativeWebSocketFactory } from "./websocket-transport";

export type {
  DiffCompare,
  DiffEntry,
  DiffState,
  ResolvedShas,
  PaseoAgentBackgroundWorkItem,
} from "./old-client";

/**
 * The old typed SDK surface. At runtime every namespace call rejects as
 * unsupported (the adapter does not port the SDK); `dispose` resolves.
 */
export type { PaseoApi };

function unsupportedNamespace(path: string): unknown {
  return new Proxy(() => {}, {
    get: (_t, key) =>
      typeof key === "string" ? unsupportedNamespace(`${path}.${key}`) : undefined,
    apply: () => Promise.reject(notSupported(`PaseoApi ${path}`)),
  });
}

export function createPaseoApi(
  client: DaemonClient,
  _scopeOptions?: { signal?: AbortSignal },
): PaseoApi {
  const api: Record<string | symbol, unknown> = {};
  return new Proxy(api as unknown as PaseoApi, {
    // The app wraps `dispose`; keep what it stores.
    set: (_t, key, value) => {
      api[key] = value;
      return true;
    },
    get: (_t, key) => {
      if (key in api) return api[key];
      if (key === "dispose") return async () => {};
      if (key === "client") return client;
      if (key === "then" || typeof key !== "string") return undefined;
      return unsupportedNamespace(key);
    },
  });
}
