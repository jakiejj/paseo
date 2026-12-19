// Quick emoji replies on an agent's reply (`agent.reaction.add`). The daemon stores the chip on
// the reply, so every device shows it; the device that tapped shows it at once from here, until
// the daemon's copy arrives.

import { useCallback } from "react";
import { useTranslation } from "react-i18next";
import { z } from "zod";
import {
  normalizeQuoteText,
  type QuoteReplySendAction,
  type QuoteSelection,
} from "@/assistant-selection-copy/quote";
import { useToast } from "@/contexts/toast-context";
import type { ReplyReaction } from "@/types/stream";
import { addPendingReaction, dropPendingReaction } from "./reaction-state";
import { callRust, toRustCallError, useRustSource } from "./source";

const reactionResultSchema = z.object({ item: z.object({ id: z.string() }) });

/** Store the anchor first. Only the shared quote handler sends the message. */
export function useReactToReply(input: {
  serverId: string;
  agentId: string;
  readOnly: boolean;
  onQuote: QuoteSelection;
}):
  | ((
      messageId: string,
      emoji: string,
      markdown: string,
      occurrence?: number,
      sendAction?: QuoteReplySendAction,
    ) => void)
  | null {
  const { serverId, agentId, readOnly, onQuote } = input;
  const { t } = useTranslation();
  const toast = useToast();
  const source = useRustSource(serverId);
  const react = useCallback(
    (
      messageId: string,
      emoji: string,
      markdown: string,
      occurrence?: number,
      sendAction: QuoteReplySendAction = "default",
    ) => {
      if (!source) return;
      const quote = normalizeQuoteText(markdown);
      const reaction: ReplyReaction = quote
        ? { emoji, anchor: { quote: markdown.trim(), occurrence: occurrence ?? 0 }, pending: true }
        : { emoji, pending: true };
      addPendingReaction(serverId, agentId, messageId, reaction);
      void callRust(
        source,
        "agent.reaction.add",
        {
          id: agentId,
          item: messageId,
          emoji,
          ...(reaction.anchor ? { anchor: reaction.anchor } : {}),
        },
        reactionResultSchema,
      )
        .then(() =>
          sendAction === "alternate"
            ? onQuote(markdown, emoji, undefined, sendAction)
            : onQuote(markdown, emoji),
        )
        .catch((error: unknown) => {
          dropPendingReaction(serverId, agentId, messageId, reaction);
          toast.error(t("rustV2.reaction.failed", { message: toRustCallError(error).message }));
        });
    },
    [agentId, onQuote, serverId, source, t, toast],
  );
  return source && !readOnly ? react : null;
}
