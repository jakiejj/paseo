import {
  useCallback,
  useEffect,
  useMemo,
  useReducer,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { useWindowDimensions, View, type StyleProp, type ViewStyle } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";
import { StyleSheet } from "react-native-unistyles";
import {
  AssistantQuoteDraftContext,
  AssistantSelectionActionsContext,
  AssistantSelectionReportContext,
  type AssistantQuoteDraftValue,
  type NativeReplySelection,
  type ReportReplySelection,
} from "./actions";
import {
  reduceQuoteDraft,
  type QuoteEmojiAction,
  type QuoteReplySendAction,
  type QuoteSelection,
  type SubmitQuoteReply,
} from "./quote";
import {
  DICTATE_BUTTON_HALF_WIDTH,
  QUOTE_BAR_HALF_WIDTH,
  REACT_BAR_HALF_WIDTH,
  SELECTION_BAR_HEIGHT,
  SelectionActionBar,
} from "./selection-bar";
import { editMenuToAvoid, placeSelectionBar, type SelectionBox } from "./selection-bar-placement";

// The bar shows once the selection stops changing, as web reads it on pointer-up.
const SELECTION_SETTLE_MS = 250;
// Room for the selection's grabbers: the end one below the selection, the start one above it. The
// bar keeps clear of iOS's edit menu (Copy, Look Up, Share) separately, wherever the menu goes.
const BAR_BELOW_GAP = 14;
const BAR_ABOVE_CLEARANCE = SELECTION_BAR_HEIGHT + BAR_BELOW_GAP;

function sameTextRange(a: NativeReplySelection, b: NativeReplySelection): boolean {
  return (
    a.messageId === b.messageId &&
    a.markdown === b.markdown &&
    a.range.start === b.range.start &&
    a.range.end === b.range.end
  );
}

function sameSelection(a: NativeReplySelection, b: NativeReplySelection): boolean {
  return (
    sameTextRange(a, b) &&
    a.rect.x === b.rect.x &&
    a.rect.y === b.rect.y &&
    a.rect.width === b.rect.width &&
    a.rect.height === b.rect.height
  );
}

function covers(menu: SelectionBox, bar: ShownBar): boolean {
  return (
    menu.left < bar.left + bar.width &&
    bar.left < menu.right &&
    menu.top < bar.top + SELECTION_BAR_HEIGHT &&
    bar.top < menu.bottom
  );
}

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
  /** The host the agent runs on: the quoted-reply input's dictation transcribes there. */
  serverId: string;
  style?: StyleProp<ViewStyle>;
  /**
   * Quote the selected reply text; given the selection's Markdown and the reply typed under the
   * quote (empty for a bare quote). Without it no Quote action shows.
   */
  onQuote?: QuoteSelection;
  /** Reply to the message the selection is in with an emoji and the quoted text. */
  onReact?: (
    messageId: string,
    emoji: string,
    markdown: string,
    occurrence?: number,
    sendAction?: QuoteReplySendAction,
  ) => void;
}

/**
 * Selecting text in a reply shows the selection bar (Quote and the quick emojis) next to the
 * selection, as on web. The text view reports its selection (`AssistantSelectionReportContext`);
 * the bar sits below it, or on whichever side keeps it clear of iOS's own edit menu, which the
 * text view also reports. A binary whose text view does not report selections keeps Quote and the
 * emojis in that edit menu instead.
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
  serverId,
  style,
  onQuote,
  onReact,
}: AssistantSelectionCopySurfaceProps) {
  const [draft, dispatch] = useReducer(reduceQuoteDraft, null);
  const touchInsideDraftRef = useRef(false);

  const openQuote = useCallback((markdown: string, messageId: string, dictate?: boolean) => {
    dispatch({ type: "open", markdown, messageId, dictate });
  }, []);
  const actions = useMemo(
    () => ({ openQuote: onQuote ? openQuote : undefined, onReact }),
    [onQuote, onReact, openQuote],
  );

  const hostRef = useRef<View>(null);
  const [bar, setBar] = useState<ShownBar | null>(null);
  const barRef = useRef<ShownBar | null>(null);
  barRef.current = bar;
  // The window's safe area bounds where iOS can put its edit menu.
  const insets = useSafeAreaInsets();
  const windowSize = useWindowDimensions();
  const safeAreaRef = useRef({ top: 0, bottom: 0 });
  safeAreaRef.current = { top: insets.top, bottom: windowSize.height - insets.bottom };
  // The reply whose selection the bar is for, and that selection, ahead of the settle timer.
  const selectionRef = useRef<NativeReplySelection | null>(null);
  const reactedSelectionRef = useRef<NativeReplySelection | null>(null);
  const settleTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const hideBar = useCallback(() => {
    if (settleTimerRef.current) clearTimeout(settleTimerRef.current);
    settleTimerRef.current = null;
    selectionRef.current = null;
    setBar(null);
  }, []);
  useEffect(() => hideBar, [hideBar]);

  const halfWidth =
    (onReact ? REACT_BAR_HALF_WIDTH : QUOTE_BAR_HALF_WIDTH) +
    (onQuote ? DICTATE_BUTTON_HALF_WIDTH : 0);
  // Places the bar clear of the edit menu. `onlyIfCovered` keeps a shown bar where it is unless the
  // menu now covers it: a bar that moves back as the menu hides could slip from under a tap.
  const showBar = useCallback(
    (selection: NativeReplySelection, onlyIfCovered = false) => {
      hostRef.current?.measureInWindow((x, y, width, height) => {
        if (selectionRef.current !== selection) return;
        const { rect } = selection;
        const box = {
          top: rect.y - y,
          bottom: rect.y + rect.height - y,
          left: rect.x - x,
          right: rect.x + rect.width - x,
        };
        const host = { width, height };
        const safeArea = safeAreaRef.current;
        const avoid = editMenuToAvoid({
          selection: box,
          host,
          bounds: { top: safeArea.top - y, bottom: safeArea.bottom - y },
          origin: { x, y },
          reported: selection.editMenu,
        });
        const shown = barRef.current;
        if (onlyIfCovered && shown && !covers(avoid, shown)) {
          setBar({ ...shown, selection });
          return;
        }
        const placement = placeSelectionBar({
          selection: box,
          host,
          halfWidth,
          barHeight: SELECTION_BAR_HEIGHT,
          above: BAR_ABOVE_CLEARANCE,
          below: BAR_BELOW_GAP,
          prefer: "below",
          avoid,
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
        if (reactedSelectionRef.current?.messageId === messageId)
          reactedSelectionRef.current = null;
        if (selectionRef.current?.messageId === messageId) hideBar();
        return;
      }
      // iOS can report the same text again when dismissing its menu or measuring a new layout.
      const reacted = reactedSelectionRef.current;
      if (reacted && sameTextRange(reacted, selection)) return;
      reactedSelectionRef.current = null;
      // The same selection again: the edit menu showed or hid.
      const current = selectionRef.current;
      if (current && sameSelection(current, selection)) {
        selectionRef.current = selection;
        // Only a menu the view found moves a shown bar; a hidden one leaves it in place.
        if (barRef.current && selection.editMenu?.rect) showBar(selection, true);
        return;
      }
      if (settleTimerRef.current) clearTimeout(settleTimerRef.current);
      selectionRef.current = selection;
      setBar(null);
      settleTimerRef.current = setTimeout(() => {
        settleTimerRef.current = null;
        const settled = selectionRef.current;
        if (settled) showBar(settled);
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
  const dictateSelection = useCallback(() => {
    if (!bar) return;
    openQuote(bar.selection.markdown, bar.selection.messageId, true);
    hideBar();
  }, [bar, hideBar, openQuote]);
  const reactToSelection = useCallback(
    (emoji: string, sendAction?: QuoteEmojiAction) => {
      if (!bar || !onReact) return;
      reactedSelectionRef.current = bar.selection;
      const { messageId, markdown, occurrence } = bar.selection;
      hideBar();
      if (sendAction === "composer") void onQuote?.(markdown, emoji, "composer");
      else if (sendAction === "alternate")
        onReact(messageId, emoji, markdown, occurrence, sendAction);
      else onReact(messageId, emoji, markdown, occurrence);
    },
    [bar, hideBar, onQuote, onReact],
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
    async (reply, destination, sendAction) => {
      if (!draft || !onQuote) return;
      if (sendAction === "alternate") {
        await onQuote(draft.markdown, reply, destination, sendAction);
      } else if (destination) {
        await onQuote(draft.markdown, reply, destination);
      } else {
        await onQuote(draft.markdown, reply);
      }
      dispatch({ type: "submitted", draft });
    },
    [draft, onQuote],
  );
  const draftValue = useMemo<AssistantQuoteDraftValue>(
    () => ({ draft, serverId, submit, cancel, markInside }),
    [draft, serverId, submit, cancel, markInside],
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
                  onDictate={onQuote ? dictateSelection : undefined}
                />
              </View>
            ) : null}
          </View>
        </AssistantQuoteDraftContext.Provider>
      </AssistantSelectionReportContext.Provider>
    </AssistantSelectionActionsContext.Provider>
  );
}
