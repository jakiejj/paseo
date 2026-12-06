import { useCallback, useMemo, useReducer, useRef, type ReactNode } from "react";
import { View, type StyleProp, type ViewStyle } from "react-native";
import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import {
  AssistantQuoteDraftContext,
  AssistantSelectionActionsContext,
  type AssistantQuoteDraftValue,
} from "./actions";
import { reduceQuoteDraft } from "./quote";

interface AssistantSelectionCopySurfaceProps {
  children: ReactNode;
  client: DaemonClient | null;
  serverId: string;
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
 *
 * The draft closes on a touch that starts outside its input, and when the chat list starts to
 * scroll (`agent-stream/strategy-native.tsx`). Blur alone is not relied on: a list that keeps taps
 * never blurs the input. Touch-start bubbles from the input to this view, so the input marks the
 * touch as inside before this view reads it.
 */
export function AssistantSelectionCopySurface({
  children,
  style,
  onQuote,
  onReact,
}: AssistantSelectionCopySurfaceProps) {
  const [draft, dispatch] = useReducer(reduceQuoteDraft, null);
  const touchInsideDraftRef = useRef(false);

  const openQuote = useCallback((markdown: string, messageId: string) => {
    dispatch({ type: "open", markdown, messageId });
  }, []);
  const actions = useMemo(
    () => ({ openQuote: onQuote ? openQuote : undefined, onReact }),
    [onQuote, onReact, openQuote],
  );

  const cancel = useCallback(() => dispatch({ type: "close" }), []);
  const markInside = useCallback(() => {
    touchInsideDraftRef.current = true;
  }, []);
  const submit = useCallback(
    (reply: string) => {
      if (!draft || !onQuote) return;
      onQuote(draft.markdown, reply);
      dispatch({ type: "close" });
    },
    [draft, onQuote],
  );
  const draftValue = useMemo<AssistantQuoteDraftValue>(
    () => ({ draft, submit, cancel, markInside }),
    [draft, submit, cancel, markInside],
  );

  const handleTouchStart = useCallback(() => {
    if (!touchInsideDraftRef.current) cancel();
    touchInsideDraftRef.current = false;
  }, [cancel]);

  return (
    <AssistantSelectionActionsContext.Provider value={actions}>
      <AssistantQuoteDraftContext.Provider value={draftValue}>
        <View style={style} onTouchStart={handleTouchStart}>
          {children}
        </View>
      </AssistantQuoteDraftContext.Provider>
    </AssistantSelectionActionsContext.Provider>
  );
}
