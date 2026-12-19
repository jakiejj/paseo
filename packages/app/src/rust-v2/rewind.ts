// Rewind on the Rust daemon: `agent.rewind {id, rev}` retires the rows after the message's rev in
// place. The agent keeps its id and tab; the timeline drops the retired rows through its `remove`
// deltas; the message's text goes back into the composer (when the composer is empty).

import { useMutation } from "@tanstack/react-query";
import { useRewindComposerRestore } from "@/components/rewind/composer-restore";
import type { TopicSource } from "@/subscriptions/source";
import { rewindPoints } from "./model";
import { callRust } from "./source";
import { rewindResultSchema, rewindUndoneSchema, timelinePageSchema } from "./wire";

export interface RustRewindTarget {
  source: TopicSource;
  agentId: string;
  messageId: string;
  /** The error when the message has no history before it to rewind to. */
  noRewindPointMessage: string;
}

export function useRustRewind({
  source,
  agentId,
  messageId,
  noRewindPointMessage,
}: RustRewindTarget) {
  const composerRestore = useRewindComposerRestore();
  return useMutation({
    mutationFn: async (): Promise<{ text: string }> => {
      const page = await callRust(
        source,
        "agent.timeline.page",
        { id: agentId, limit: 500 },
        timelinePageSchema,
      );
      const point = rewindPoints(page.items).find((entry) => entry.itemId === messageId);
      if (!point) throw new Error(noRewindPointMessage);
      await callRust(source, "agent.rewind", { id: agentId, rev: point.rev }, rewindResultSchema);
      return { text: point.text };
    },
    onSuccess: ({ text }) => {
      composerRestore?.completeRewind({ text });
    },
  });
}

/** Undo the agent's latest rewind: its rows come back and its session resumes. */
export async function undoRustRewind(source: TopicSource, agentId: string): Promise<void> {
  await callRust(source, "agent.rewind.undo", { id: agentId }, rewindUndoneSchema);
}
