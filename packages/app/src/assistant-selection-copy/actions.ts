import { createContext, useContext, useMemo } from "react";
import { useTranslation } from "react-i18next";
import type { TextContextMenuItem as ContextMenuItem } from "react-native-enriched-markdown";
import { occurrenceAtOffset, QUICK_EMOJIS, type QuoteDraft } from "./quote";

/** What selecting text in an agent's reply can do. A missing action is not offered. */
export interface AssistantSelectionActions {
  /** Open the reply input under the message the selection is in, quoting the selection. */
  openQuote?: (markdown: string, messageId: string, occurrence?: number) => void;
  /**
   * Reply to the message the selection is in with an emoji and the quoted text. `occurrence` is
   * which match of the quote the selection is, when the surface could tell.
   */
  onReact?: (messageId: string, emoji: string, markdown: string, occurrence?: number) => void;
}

export const AssistantSelectionActionsContext = createContext<AssistantSelectionActions | null>(
  null,
);

/** The quote draft state and what its reply input does. Native only; web places its input itself. */
export interface AssistantQuoteDraftValue {
  draft: QuoteDraft | null;
  /** Append the quote and `reply` to the composer; an empty reply appends the bare quote. */
  submit: (reply: string) => void;
  /** Close the draft without appending. Called on a tap outside the input and on scroll-begin. */
  cancel: () => void;
  /** Called from the draft's input on touch-start so the surface knows the tap was inside it. */
  markInside: () => void;
}

export const AssistantQuoteDraftContext = createContext<AssistantQuoteDraftValue | null>(null);

/** The quote draft open under the message `messageId`, or null when none is open there. */
export function useAssistantQuoteDraft(
  messageId: string | undefined,
): AssistantQuoteDraftValue | null {
  const value = useContext(AssistantQuoteDraftContext);
  return value?.draft && messageId === value.draft.messageId ? value : null;
}

/** The quote draft state, for a list that must close the draft when it starts to scroll. */
export function useAssistantQuoteDraftValue(): AssistantQuoteDraftValue | null {
  return useContext(AssistantQuoteDraftContext);
}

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
  const { openQuote, onReact } = actions;
  if (openQuote && messageId) {
    items.push({
      text: labels.quote,
      onPress: ({ text, selection }) => {
        if (!text.trim()) return;
        const occurrence =
          source === undefined ? undefined : occurrenceAtOffset(source, text, selection.start);
        openQuote(text, messageId, occurrence);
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
