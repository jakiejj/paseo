import { useCallback, useMemo, useState, type ReactNode } from "react";
import { View, type StyleProp, type ViewStyle } from "react-native";
import {
  AssistantQuoteDraftContext,
  AssistantSelectionActionsContext,
  type AssistantQuoteDraftValue,
} from "./actions";
import { openQuoteDraft, type QuoteDraft } from "./quote";

interface AssistantSelectionCopySurfaceProps {
  children: ReactNode;
  style?: StyleProp<ViewStyle>;
  /**
   * Quote the selected reply text; given the selection's Markdown and the reply typed under the
   * quote (empty for a bare quote). Without it no Quote action shows.
   */
  onQuote?: (markdown: string, reply?: string) => void;
  /** Reply to the message the selection is in with an emoji and the quoted text. */
  onReact?: (messageId: string, emoji: string, markdown: string, occurrence?: number) => void;
}

/**
 * Native Quote opens a reply input in the message row the selection is in (`message.tsx`), where
 * native reaction chips also sit: the renderer exposes no line layout to place it beside the span.
 * One draft is open at a time; opening another replaces it.
 */
export function AssistantSelectionCopySurface({
  children,
  style,
  onQuote,
  onReact,
}: AssistantSelectionCopySurfaceProps) {
  const [draft, setDraft] = useState<QuoteDraft | null>(null);

  const openQuote = useCallback((markdown: string, messageId: string) => {
    setDraft(openQuoteDraft(markdown, messageId));
  }, []);
  const actions = useMemo(
    () => ({ openQuote: onQuote ? openQuote : undefined, onReact }),
    [onQuote, onReact, openQuote],
  );

  const cancel = useCallback(() => setDraft(null), []);
  const submit = useCallback(
    (reply: string) => {
      if (!draft || !onQuote) return;
      onQuote(draft.markdown, reply);
      setDraft(null);
    },
    [draft, onQuote],
  );
  const draftValue = useMemo<AssistantQuoteDraftValue | null>(
    () => (draft ? { draft, submit, cancel } : null),
    [draft, submit, cancel],
  );

  return (
    <AssistantSelectionActionsContext.Provider value={actions}>
      <AssistantQuoteDraftContext.Provider value={draftValue}>
        <View style={style}>{children}</View>
      </AssistantQuoteDraftContext.Provider>
    </AssistantSelectionActionsContext.Provider>
  );
}
