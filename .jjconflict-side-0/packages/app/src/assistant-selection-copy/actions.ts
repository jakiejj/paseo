import { createContext, useContext, useMemo } from "react";
import { useTranslation } from "react-i18next";
import type { TextContextMenuItem as ContextMenuItem } from "react-native-enriched-markdown";
import { occurrenceAtOffset, QUICK_EMOJIS } from "./quote";

/** What selecting text in an agent's reply can do. A missing action is not offered. */
export interface AssistantSelectionActions {
  /** Append the selection to the composer as a quote. */
  onQuote?: (markdown: string) => void;
  /**
   * Reply to the message the selection is in with an emoji and the quoted text. `occurrence` is
   * which match of the quote the selection is, when the surface could tell.
   */
  onReact?: (messageId: string, emoji: string, markdown: string, occurrence?: number) => void;
}

export const AssistantSelectionActionsContext = createContext<AssistantSelectionActions | null>(
  null,
);

interface SelectionMenuLabels {
  quote: string;
}

/**
 * The native selection menu's items: Quote, then one item per quick emoji. The event's `text` is
 * what the text view reports as selected. `source` is the reply's Markdown; with it the emoji
 * replies carry the occurrence of the selection, as the web surface does.
 */
export function buildSelectionMenu(
  actions: AssistantSelectionActions | null,
  messageId: string | undefined,
  labels: SelectionMenuLabels,
  source?: string,
): ContextMenuItem[] | undefined {
  if (!actions) return undefined;
  const items: ContextMenuItem[] = [];
  const { onQuote, onReact } = actions;
  if (onQuote) {
    items.push({
      text: labels.quote,
      onPress: ({ text }) => {
        if (text.trim()) onQuote(text);
      },
    });
  }
  if (onReact && messageId) {
    for (const emoji of QUICK_EMOJIS) {
      items.push({
        text: emoji,
        onPress: ({ text, selection }) => {
          if (!text.trim()) return;
          const occurrence =
            source === undefined ? undefined : occurrenceAtOffset(source, text, selection.start);
          onReact(messageId, emoji, text, occurrence);
        },
      });
    }
  }
  return items.length > 0 ? items : undefined;
}

/** The selection menu for the reply `messageId`; undefined where the surface offers no actions. */
export function useAssistantSelectionMenu(
  messageId: string | undefined,
  source?: string,
): ContextMenuItem[] | undefined {
  const { t } = useTranslation();
  const actions = useContext(AssistantSelectionActionsContext);
  const quote = t("message.actions.quote");
  return useMemo(
    () => buildSelectionMenu(actions, messageId, { quote }, source),
    [actions, messageId, quote, source],
  );
}
