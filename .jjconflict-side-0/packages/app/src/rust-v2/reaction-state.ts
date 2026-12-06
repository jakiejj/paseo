// The reaction chips this device added that the daemon has not sent back yet.

import { useSyncExternalStore } from "react";
import type { ReplyReaction } from "@/types/stream";

const pending = new Map<string, readonly ReplyReaction[]>();
const listeners = new Set<() => void>();
const NONE: readonly ReplyReaction[] = [];

function reactionKey(serverId: string, agentId: string, messageId: string): string {
  return `${serverId}\u0000${agentId}\u0000${messageId}`;
}

/** Two reactions are the same chip when they have the same emoji on the same span. */
function sameReaction(a: ReplyReaction, b: ReplyReaction): boolean {
  return (
    a.emoji === b.emoji &&
    a.anchor?.quote === b.anchor?.quote &&
    (a.anchor?.occurrence ?? 0) === (b.anchor?.occurrence ?? 0) &&
    Boolean(a.anchor) === Boolean(b.anchor)
  );
}

function publish(key: string, reactions: readonly ReplyReaction[]): void {
  if (reactions.length === 0) pending.delete(key);
  else pending.set(key, reactions);
  for (const listener of listeners) listener();
}

/** The daemon's chips, then the ones this device added that the daemon has not sent back yet. */
export function mergeReactions(
  stored: readonly ReplyReaction[] | undefined,
  optimistic: readonly ReplyReaction[],
): readonly ReplyReaction[] | undefined {
  const base = stored ?? NONE;
  const extra = optimistic.filter((reaction) => !base.some((r) => sameReaction(r, reaction)));
  if (extra.length === 0) return stored;
  return [...base, ...extra];
}

export function addPendingReaction(
  serverId: string,
  agentId: string,
  messageId: string,
  reaction: ReplyReaction,
): void {
  const key = reactionKey(serverId, agentId, messageId);
  const current = pending.get(key) ?? NONE;
  if (!current.some((r) => sameReaction(r, reaction))) publish(key, [...current, reaction]);
}

export function dropPendingReaction(
  serverId: string,
  agentId: string,
  messageId: string,
  reaction: ReplyReaction,
): void {
  const key = reactionKey(serverId, agentId, messageId);
  const current = pending.get(key);
  if (current) {
    publish(
      key,
      current.filter((r) => !sameReaction(r, reaction)),
    );
  }
}

export function pendingReactions(
  serverId: string,
  agentId: string,
  messageId: string,
): readonly ReplyReaction[] {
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
  stored: readonly ReplyReaction[] | undefined,
): readonly ReplyReaction[] | undefined {
  const key = messageId ? reactionKey(serverId, agentId, messageId) : "";
  const optimistic = useSyncExternalStore(
    subscribe,
    () => pending.get(key) ?? NONE,
    () => NONE,
  );
  return mergeReactions(stored, optimistic);
}
