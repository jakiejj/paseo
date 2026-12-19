import { recordFeatureUse } from "@/feature-usage";
import { createContext, useContext, useMemo } from "react";
import { useTranslation } from "react-i18next";
import type {
  TextContextMenuItem as ContextMenuItem,
  TextSelectionChangeEvent,
} from "react-native-enriched-markdown";
import {
  occurrenceAtOffset,
  QUICK_EMOJIS,
  type QuoteDraft,
  type QuoteReplySendAction,
  type SubmitQuoteReply,
} from "./quote";

/** What selecting text in an agent's reply can do. A missing action is not offered. */
export interface AssistantSelectionActions {
  /** Open the reply input under the message the selection is in, quoting the selection. */
  openQuote?: (markdown: string, messageId: string) => void;
  /**
   * Reply to the message the selection is in with an emoji and the quoted text. `occurrence` is
   * which match of the quote the selection is, when the surface could tell.
   */
  onReact?: (
    messageId: string,
    emoji: string,
    markdown: string,
    occurrence?: number,
    sendAction?: QuoteReplySendAction,
  ) => void;
}

export const AssistantSelectionActionsContext = createContext<AssistantSelectionActions | null>(
  null,
);

/** The quote draft state and what its reply input does. Native only; web places its input itself. */
export interface AssistantQuoteDraftValue {
  draft: QuoteDraft | null;
  /** The host the agent runs on: the draft's dictation transcribes there. */
  serverId: string;
  /** Append the quote and `reply` to the composer; an empty reply appends the bare quote. */
  submit: SubmitQuoteReply;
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

/** Selected text of one reply, reported by the native text view, with its box in window coordinates. */
export interface NativeReplySelection {
  messageId: string;
  markdown: string;
  occurrence: number | undefined;
  range: TextSelectionChangeEvent["selection"];
  rect: { x: number; y: number; width: number; height: number };
  /** iOS's edit menu, as `TextSelectionChangeEvent.editMenu` reports it. */
  editMenu?: TextSelectionChangeEvent["editMenu"];
}

/**
 * Where a reply reports its text selection on native; null clears that reply's selection, so a
 * reply losing its selection after another gained one leaves the other's bar. The surface shows
 * the bar for the last selection. Unset on web, which reads the DOM selection itself.
 */
export type ReportReplySelection = (
  messageId: string,
  selection: NativeReplySelection | null,
) => void;

export const AssistantSelectionReportContext = createContext<ReportReplySelection | null>(null);

/**
 * The selection a native text view reported, or null when nothing usable is selected. `source` is
 * the reply's Markdown; with it the selection carries its occurrence, as the menu items do.
 */
export function replySelectionFromEvent(
  event: TextSelectionChangeEvent,
  messageId: string,
  source?: string,
): NativeReplySelection | null {
  const { text, selection, rect, editMenu } = event;
  if (!text.trim() || rect.width <= 0 || rect.height <= 0) return null;
  return {
    messageId,
    markdown: text,
    occurrence:
      source === undefined ? undefined : occurrenceAtOffset(source, text, selection.start),
    range: selection,
    rect,
    ...(editMenu === undefined ? {} : { editMenu }),
  };
}

/**
 * The selection-change handler for the reply `messageId` (native). Undefined where the surface
 * offers no actions; then the text view keeps its own menu.
 */
export function useAssistantSelectionChange(
  messageId: string | undefined,
  source?: string,
): ((event: TextSelectionChangeEvent) => void) | undefined {
  const actions = useContext(AssistantSelectionActionsContext);
  const report = useContext(AssistantSelectionReportContext);
  const offersActions = Boolean(actions?.openQuote || actions?.onReact);
  return useMemo(() => {
    if (!report || !messageId || !offersActions) return undefined;
    return (event: TextSelectionChangeEvent) =>
      report(messageId, replySelectionFromEvent(event, messageId, source));
  }, [messageId, offersActions, report, source]);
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
      onPress: ({ text }) => {
        if (text.trim()) openQuote(text, messageId);
      },
    });
  }
  if (onReact && messageId) {
    recordFeatureUse("message.reaction");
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
