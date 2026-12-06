// React access to one (host, topic, params) entry of the subscription store.

import { useEffect, useMemo, useSyncExternalStore } from "react";
import { subscriptions, type TopicDefinition, type TopicState } from "@/subscriptions/store";
import { subscriptionHostKey } from "@/subscriptions/host-key";
import type { TopicSource } from "@/subscriptions/source";

const IDLE: TopicState<never> = { status: "loading", error: null };

function subscribeStore(listener: () => void): () => void {
  return subscriptions.subscribe(listener);
}

/**
 * Holds the entry while mounted and returns its state. `params: null` holds nothing (a feature
 * that is off). The host's source must be in the store (`subscriptions.setSource`); a source found
 * on the client only is put there first. Entries are keyed like the agent feed's
 * (subscriptions/host-key.ts), so a cluster member shares them.
 */
export function useRustTopic<State>(
  serverId: string,
  source: TopicSource | null,
  definition: TopicDefinition<State>,
  params: Record<string, unknown> | null,
): TopicState<State> {
  const paramsKey = params ? JSON.stringify(params) : null;
  // eslint-disable-next-line react-hooks/exhaustive-deps -- keyed by value, not identity
  const stableParams = useMemo(() => params, [paramsKey]);
  const host = useMemo(() => subscriptionHostKey(serverId), [serverId]);
  useEffect(() => {
    if (!source || !stableParams) return undefined;
    if (!subscriptions.getSource(host)) subscriptions.setSource(host, source);
    return subscriptions.acquire(host, definition, stableParams);
  }, [definition, host, source, stableParams]);
  return useSyncExternalStore(subscribeStore, () =>
    stableParams ? subscriptions.read(host, definition, stableParams) : IDLE,
  );
}

/** The topic's value when it has one (live or stale). */
export function topicValue<State>(state: TopicState<State>): State | null {
  return state.status === "loading" ? null : state.value;
}
