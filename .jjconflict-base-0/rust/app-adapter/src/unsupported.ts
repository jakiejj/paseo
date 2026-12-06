// Fills every old DaemonClient method the adapter does not implement, so app
// code that reaches one gets a "not supported by this host" error at call time
// instead of `undefined is not a function` (or a failure at import).

import { notSupported } from "./errors";
import { OLD_CLIENT_METHODS } from "./old-methods";
import { failedOwned } from "./owned";

function hasMember(proto: object, name: string): boolean {
  for (let p: object | null = proto; p && p !== Object.prototype; p = Object.getPrototypeOf(p)) {
    if (Object.getOwnPropertyDescriptor(p, name)) return true;
  }
  return false;
}

export function unsupportedMember(name: string): (...args: unknown[]) => unknown {
  // Feature probes answer "no" so the app hides the feature rather than erroring.
  if (name.startsWith("supports")) return () => false;
  if (name.startsWith("observe")) return () => failedOwned(notSupported(name));
  // Fire-and-forget senders return void in the old client; throwing would crash callers.
  if (name.startsWith("send")) return () => undefined;
  return () => Promise.reject(notSupported(name));
}

export function installUnsupported(proto: object): string[] {
  const installed: string[] = [];
  for (const name of OLD_CLIENT_METHODS) {
    if (hasMember(proto, name)) continue;
    Object.defineProperty(proto, name, {
      value: unsupportedMember(name),
      writable: true,
      configurable: true,
    });
    installed.push(name);
  }
  return installed;
}
