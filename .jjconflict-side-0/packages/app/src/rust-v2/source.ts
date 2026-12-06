// How the v2 UI reaches a Rust host: the subscription store's source for the host, else the one
// the session's client exposes. Both are null on the TypeScript daemon, which hides every v2 surface.

import { useMemo, useSyncExternalStore } from "react";
import type { z } from "zod";
import { isRustDaemonAdapterBuild } from "@/rust-host/adapter-build";
import { useHostRuntimeClient } from "@/runtime/host-runtime";
import { getTopicSource, type TopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";

export function useRustSource(serverId: string | null | undefined): TopicSource | null {
  const host = serverId?.trim() ?? "";
  const client = useHostRuntimeClient(host);
  const stored = useSyncExternalStore(
    (listener) => subscriptions.subscribe(listener),
    () => (host ? subscriptions.getSource(host) : null),
  );
  return useMemo(() => {
    if (!isRustDaemonAdapterBuild || !host) return null;
    return stored ?? (client ? getTopicSource(client) : null);
  }, [client, host, stored]);
}

/** A call whose result is parsed at the boundary. */
export async function callRust<T>(
  source: TopicSource,
  method: string,
  params: unknown,
  schema: z.ZodType<T>,
): Promise<T> {
  return schema.parse(await source.call(method, params));
}

export interface RustCallError {
  /** The daemon's error code (`conflict`, `unavailable`, ...), or null for a transport failure. */
  code: string | null;
  message: string;
  data: unknown;
}

/** The daemon's `{code, message, data}` from a rejected call (the adapter's DaemonRpcError). */
export function toRustCallError(error: unknown): RustCallError {
  if (!(error instanceof Error)) return { code: null, message: String(error), data: undefined };
  const code = Reflect.get(error, "code");
  return {
    code: typeof code === "string" ? code : null,
    message: error.message,
    data: Reflect.get(error, "data"),
  };
}
