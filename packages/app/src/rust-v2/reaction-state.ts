// The reaction chips this device added that the daemon has not sent back yet.

import { useSyncExternalStore } from "react";

const pending = new Map<string, readonly string[]>();
const listeners = new Set<() => void>();
const NONE: readonly string[] = [];

function reactionKey(serverId: string, agentId: string, messageId: string): string {
  return `${serverId}\u0000${agentId}\u0000${messageId}`;
}

function publish(key: string, emojis: readonly string[]): void {
  if (emojis.length === 0) pending.delete(key);
  else pending.set(key, emojis);
  for (const listener of listeners) listener();
}

/** The daemon's chips, then the ones this device added that the daemon has not sent back yet. */
export function mergeReactions(
  stored: readonly string[] | undefined,
  optimistic: readonly string[],
): readonly string[] | undefined {
  const base = stored ?? NONE;
  const extra = optimistic.filter((emoji) => !base.includes(emoji));
  if (extra.length === 0) return stored;
  return [...base, ...extra];
}

export function addPendingReaction(
  serverId: string,
  agentId: string,
  messageId: string,
  emoji: string,
): void {
  const key = reactionKey(serverId, agentId, messageId);
  const current = pending.get(key) ?? NONE;
  if (!current.includes(emoji)) publish(key, [...current, emoji]);
}

export function dropPendingReaction(
  serverId: string,
  agentId: string,
  messageId: string,
  emoji: string,
): void {
  const key = reactionKey(serverId, agentId, messageId);
  const current = pending.get(key);
  if (current) {
    publish(
      key,
      current.filter((e) => e !== emoji),
    );
  }
}

export function pendingReactions(
  serverId: string,
  agentId: string,
  messageId: string,
): readonly string[] {
  return pending.get(reactionKey(serverId, agentId, messageId)) ?? NONE;
}

export function clearPendingReactions(): void {
  pending.clear();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/** The reply's chips: the daemon's plus this device's own taps. */
export function useReplyReactions(
  serverId: string,
  agentId: string,
  messageId: string | undefined,
  stored: readonly string[] | undefined,
): readonly string[] | undefined {
  const key = messageId ? reactionKey(serverId, agentId, messageId) : "";
  const optimistic = useSyncExternalStore(
    subscribe,
    () => pending.get(key) ?? NONE,
    () => NONE,
  );
  return mergeReactions(stored, optimistic);
}
