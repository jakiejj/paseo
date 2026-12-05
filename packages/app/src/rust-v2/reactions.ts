// Quick emoji replies on an agent's reply (`agent.reaction.add`). The daemon stores the chip on
// the reply, so every device shows it; the device that tapped shows it at once from here, until
// the daemon's copy arrives.

import { useCallback } from "react";
import { useTranslation } from "react-i18next";
import { z } from "zod";
import { formatReactionReply } from "@/assistant-selection-copy/quote";
import { useToast } from "@/contexts/toast-context";
import { addPendingReaction, dropPendingReaction } from "./reaction-state";
import { callRust, toRustCallError, useRustSource } from "./source";

const reactionResultSchema = z.object({ prompt: z.object({ queued: z.boolean() }) });

/**
 * Reacts to a reply with an emoji and the quoted text it answers: the daemon sends the quote reply
 * as a prompt (queued behind a running turn, never steered in) and keeps the chip. Null off a Rust
 * daemon, where selecting text offers no emoji.
 */
export function useReactToReply(input: {
  serverId: string;
  agentId: string;
  readOnly: boolean;
}): ((messageId: string, emoji: string, markdown: string) => void) | null {
  const { serverId, agentId, readOnly } = input;
  const { t } = useTranslation();
  const toast = useToast();
  const source = useRustSource(serverId);
  const react = useCallback(
    (messageId: string, emoji: string, markdown: string) => {
      if (!source) return;
      addPendingReaction(serverId, agentId, messageId, emoji);
      callRust(
        source,
        "agent.reaction.add",
        { id: agentId, item: messageId, emoji, text: formatReactionReply(markdown, emoji) },
        reactionResultSchema,
      ).catch((error: unknown) => {
        dropPendingReaction(serverId, agentId, messageId, emoji);
        toast.error(t("rustV2.reaction.failed", { message: toRustCallError(error).message }));
      });
    },
    [agentId, serverId, source, t, toast],
  );
  return source && !readOnly ? react : null;
}
