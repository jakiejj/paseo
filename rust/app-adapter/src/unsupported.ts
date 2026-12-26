// Fills every old DaemonClient method the adapter does not implement, so app
// code that reaches one gets a "not supported by this host" error at call time
// instead of `undefined is not a function` (or a failure at import).

import { notSupported } from "./errors";
import { OLD_CLIENT_METHODS } from "./old-methods";
import { failedOwned } from "./owned";

function unsupportedMember(name: string): (...args: unknown[]) => unknown {
  if (name.startsWith("observe")) return () => failedOwned(notSupported(name));
  switch (name) {
    // This shared fire-and-forget callback cannot surface a failed promise.
    case "sendBrowserAutomationExecuteResponse":
    // The app calls this when the signed-in account changes. RS has no synced partitions to reset.
    case "resetSyncPartitions":
      return () => undefined;
    case "sendHeartbeat":
    case "agentQueue":
    case "requireConnectedHosts":
    case "subscribeHostFrames":
    case "cancelHostRoute":
    case "closeHostRoute":
    case "onAgentAttentionRequired":
    case "onTerminalStreamEvent":
    case "subscribeAgentTimeline":
    case "fetchAgentTimelinePages":
      return () => {
        throw notSupported(name);
      };
    default:
      return () => Promise.reject(notSupported(name));
  }
}

/**
 * Methods the app checks for before it calls them, so they stay undefined. A stand-in would pass
 * the check and then throw: queueing a message failed with "sync is not supported by this host".
 */
const OPTIONAL = new Set(["sync"]);

export function installUnsupported(proto: object): void {
  for (const name of OLD_CLIENT_METHODS) {
    if (name in proto) continue;
    Object.defineProperty(proto, name, {
      value: OPTIONAL.has(name) ? undefined : unsupportedMember(name),
      writable: true,
      configurable: true,
    });
  }
}
