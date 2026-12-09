import {
  useCallback,
  useEffect,
  useMemo,
  useReducer,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { View, type StyleProp, type ViewStyle } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import {
  AssistantQuoteDraftContext,
  AssistantSelectionActionsContext,
  AssistantSelectionReportContext,
  type AssistantQuoteDraftValue,
  type NativeReplySelection,
  type ReportReplySelection,
} from "./actions";
import { reduceQuoteDraft, type QuoteSelection, type SubmitQuoteReply } from "./quote";
import {
  QUOTE_BAR_HALF_WIDTH,
  REACT_BAR_HALF_WIDTH,
  SELECTION_BAR_HEIGHT,
  SelectionActionBar,
} from "./selection-bar";
import { placeSelectionBar } from "./selection-bar-placement";

// The bar shows once the selection stops changing, as web reads it on pointer-up.
const SELECTION_SETTLE_MS = 250;
// Below the selection the bar clears the end grabber. iOS puts its edit menu (Copy, Look Up)
// above the selection, so a bar that has to go above clears that menu too.
const BAR_BELOW_GAP = 14;
const BAR_ABOVE_CLEARANCE = SELECTION_BAR_HEIGHT + 60;

const styles = StyleSheet.create({
  barSlot: {
    position: "absolute",
    zIndex: 10,
    alignItems: "center",
  },
});

interface ShownBar {
  selection: NativeReplySelection;
  top: number;
  left: number;
  width: number;
}

interface AssistantSelectionCopySurfaceProps {
  children: ReactNode;
  style?: StyleProp<ViewStyle>;
  /**
   * Quote the selected reply text; given the selection's Markdown and the reply typed under the
   * quote (empty for a bare quote). Without it no Quote action shows.
   */
  onQuote?: QuoteSelection;
  /** Reply to the message the selection is in with an emoji and the quoted text. */
  onReact?: (messageId: string, emoji: string, markdown: string, occurrence?: number) => void;
}

/**
 * Selecting text in a reply shows the selection bar (Quote and the quick emojis) next to the
 * selection, as on web. The text view reports its selection (`AssistantSelectionReportContext`);
 * the bar sits below it, since iOS keeps its own edit menu above. A binary whose text view does
 * not report selections keeps Quote and the emojis in that edit menu instead.
 *
 * Native Quote opens a reply input below the message containing the selection.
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

  const hostRef = useRef<View>(null);
  const [bar, setBar] = useState<ShownBar | null>(null);
  // The reply whose selection the bar is for, and that selection, ahead of the settle timer.
  const selectionRef = useRef<NativeReplySelection | null>(null);
  const settleTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const hideBar = useCallback(() => {
    if (settleTimerRef.current) clearTimeout(settleTimerRef.current);
    settleTimerRef.current = null;
    selectionRef.current = null;
    setBar(null);
  }, []);
  useEffect(() => hideBar, [hideBar]);

  const halfWidth = onReact ? REACT_BAR_HALF_WIDTH : QUOTE_BAR_HALF_WIDTH;
  const showBar = useCallback(
    (selection: NativeReplySelection) => {
      hostRef.current?.measureInWindow((x, y, width, height) => {
        if (selectionRef.current !== selection) return;
        const { rect } = selection;
        const placement = placeSelectionBar({
          selection: {
            top: rect.y - y,
            bottom: rect.y + rect.height - y,
            left: rect.x - x,
            right: rect.x + rect.width - x,
          },
          host: { width, height },
          halfWidth,
          barHeight: SELECTION_BAR_HEIGHT,
          above: BAR_ABOVE_CLEARANCE,
          below: BAR_BELOW_GAP,
          prefer: "below",
        });
        setBar({
          selection,
          top: placement.top,
          left: placement.center - halfWidth,
          width: halfWidth * 2,
        });
      });
    },
    [halfWidth],
  );

  const reportSelection = useCallback<ReportReplySelection>(
    (messageId, selection) => {
      if (!selection) {
        if (selectionRef.current?.messageId === messageId) hideBar();
        return;
      }
      if (settleTimerRef.current) clearTimeout(settleTimerRef.current);
      selectionRef.current = selection;
      setBar(null);
      settleTimerRef.current = setTimeout(() => {
        settleTimerRef.current = null;
        showBar(selection);
      }, SELECTION_SETTLE_MS);
    },
    [hideBar, showBar],
  );
  const reportsSelection = onQuote || onReact ? reportSelection : null;

  const quoteSelection = useCallback(() => {
    if (!bar) return;
    openQuote(bar.selection.markdown, bar.selection.messageId);
    hideBar();
  }, [bar, hideBar, openQuote]);
  const reactToSelection = useCallback(
    (emoji: string) => {
      if (!bar || !onReact) return;
      const { messageId, markdown, occurrence } = bar.selection;
      onReact(messageId, emoji, markdown, occurrence);
      hideBar();
    },
    [bar, hideBar, onReact],
  );

  // Closing the draft (a tap outside it, the list starting to scroll) takes the bar too: the bar
  // is placed against the text where it was.
  const cancel = useCallback(() => {
    dispatch({ type: "close" });
    hideBar();
  }, [hideBar]);
  const markInside = useCallback(() => {
    touchInsideDraftRef.current = true;
  }, []);
  const submit = useCallback<SubmitQuoteReply>(
    async (reply, intent) => {
      if (!draft || !onQuote) return;
      await onQuote(draft.markdown, reply, intent);
      dispatch({ type: "submitted", draft });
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
      <AssistantSelectionReportContext.Provider value={reportsSelection}>
        <AssistantQuoteDraftContext.Provider value={draftValue}>
          <View ref={hostRef} collapsable={false} style={style} onTouchStart={handleTouchStart}>
            {children}
            {bar ? (
              <View
                pointerEvents="box-none"
                onTouchStart={markInside}
                style={[styles.barSlot, { top: bar.top, left: bar.left, width: bar.width }]}
              >
                <SelectionActionBar
                  onQuote={onQuote ? quoteSelection : undefined}
                  onReact={onReact ? reactToSelection : undefined}
                />
              </View>
            ) : null}
          </View>
        </AssistantQuoteDraftContext.Provider>
      </AssistantSelectionReportContext.Provider>
    </AssistantSelectionActionsContext.Provider>
  );
}
