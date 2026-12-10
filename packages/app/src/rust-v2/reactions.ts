// Quick emoji replies on an agent's reply (`agent.reaction.add`). The daemon stores the chip on
// the reply, so every device shows it; the device that tapped shows it at once from here, until
// the daemon's copy arrives.

import { useCallback } from "react";
import { useTranslation } from "react-i18next";
import { z } from "zod";
import { formatReactionReply, normalizeQuoteText } from "@/assistant-selection-copy/quote";
import { useToast } from "@/contexts/toast-context";
import type { ReplyReaction } from "@/types/stream";
import { addPendingReaction, dropPendingReaction } from "./reaction-state";
import { callRust, toRustCallError, useRustSource } from "./source";

const reactionResultSchema = z.object({ prompt: z.object({ queued: z.boolean() }) });

/**
 * Reacts to a reply with an emoji and the quoted text it answers: the daemon sends the quote reply
 * as a prompt (queued behind a running turn, never steered in) and keeps the chip. `occurrence` is
 * which match of the quote in the reply the chip sits on, when the web surface could tell. Null
 * off a Rust daemon, where selecting text offers no emoji.
 */
export function useReactToReply(input: {
  serverId: string;
  agentId: string;
  readOnly: boolean;
}): ((messageId: string, emoji: string, markdown: string, occurrence?: number) => void) | null {
  const { serverId, agentId, readOnly } = input;
  const { t } = useTranslation();
  const toast = useToast();
  const source = useRustSource(serverId);
  const react = useCallback(
    (messageId: string, emoji: string, markdown: string, occurrence?: number) => {
      if (!source) return;
      const quote = normalizeQuoteText(markdown);
      const reaction: ReplyReaction = quote
        ? { emoji, anchor: { quote: markdown.trim(), occurrence: occurrence ?? 0 }, pending: true }
        : { emoji, pending: true };
      addPendingReaction(serverId, agentId, messageId, reaction);
      callRust(
        source,
        "agent.reaction.add",
        {
          id: agentId,
          item: messageId,
          emoji,
          text: formatReactionReply(markdown, emoji),
          ...(reaction.anchor ? { anchor: reaction.anchor } : {}),
        },
        reactionResultSchema,
      ).catch((error: unknown) => {
        dropPendingReaction(serverId, agentId, messageId, reaction);
        toast.error(t("rustV2.reaction.failed", { message: toRustCallError(error).message }));
      });
    },
    [agentId, serverId, source, t, toast],
  );
  return source && !readOnly ? react : null;
}
