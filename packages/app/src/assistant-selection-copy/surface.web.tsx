import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ClipboardEvent,
  type CSSProperties,
  type MouseEvent as ReactMouseEvent,
  type ReactNode,
} from "react";
import { View, type StyleProp, type TextInputKeyPressEvent, type ViewStyle } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { QuoteReplyInput } from "./quote-reply-input";
import type {
  QuoteEmojiAction,
  QuoteReplySendAction,
  QuoteSelection,
  SubmitQuoteReply,
} from "./quote";
import { createAssistantSelectionClipboardContent } from "./content.web";
import { createPromptSelectionText } from "./prompt-selection.web";
import { ANCHOR_GAP, lastLine, lineBoxes, occurrenceOfSelection } from "./reaction-anchor.web";
import {
  DICTATE_BUTTON_HALF_WIDTH,
  QUOTE_BAR_HALF_WIDTH,
  REACT_BAR_HALF_WIDTH,
  SELECTION_BAR_HEIGHT,
  SelectionActionBar,
} from "./selection-bar";
import { placeSelectionBar } from "./selection-bar-placement";

// Where a quote's reply input sits: after the span's last line, as a reaction's chips do.
const QUOTE_REPLY_WIDTH = 320;
let nextQuoteHighlightId = 0;

const styles = StyleSheet.create((theme) => ({
  quoteReply: {
    position: "absolute",
    zIndex: 10,
    width: QUOTE_REPLY_WIDTH,
    maxWidth: "100%",
  },
  // Lighter than a find match: the span stays readable while its reply is typed.
  quoteSpan: {
    backgroundColor: theme.colors.surface2,
    color: theme.colors.foreground,
  },
}));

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

interface QuoteAnchor {
  markdown: string;
  /** The one reply the selection is inside, when it is; emoji replies need it. */
  messageId: string | null;
  /** Which match of `markdown` in that reply the selection is; a reaction sits on it. */
  occurrence: number | undefined;
  top: number;
  left: number;
}

const DISPLAY_CONTENTS: CSSProperties = { display: "contents" };
// Room the bar needs above the selection before it flips below it.
const SELECTION_BAR_CLEARANCE = 36;
const MESSAGE_ID_SELECTOR = "[data-assistant-message-id]";

/** A quote whose reply is being typed: the span it quotes stays live, and the input sits at its end. */
interface QuoteDraft {
  markdown: string;
  range: Range;
  highlight: string;
  left: number;
  top: number;
  /** Opened from the bar's mic: the reply input starts recording at once. */
  dictate: boolean;
}

/** Where the reply input goes for `range`, relative to `host`; null when the span has no line boxes. */
function draftPlacement(range: Range, host: HTMLElement): Pick<QuoteDraft, "left" | "top"> | null {
  const last = lastLine(lineBoxes(range));
  if (!last) return null;
  const box = host.getBoundingClientRect();
  return {
    left: Math.max(0, Math.min(last.right - box.left + ANCHOR_GAP, box.width - QUOTE_REPLY_WIDTH)),
    top: last.top - box.top,
  };
}

interface QuoteReplyInputProps {
  serverId: string;
  startDictation: boolean;
  left: number;
  top: number;
  onSubmit: SubmitQuoteReply;
  onCancel: () => void;
}

/** One line that grows with its text. Enter sends; Mod+Enter appends to the composer; Shift+Enter adds a line; Escape or a click outside cancels. */
function PositionedQuoteReplyInput({
  serverId,
  startDictation,
  left,
  top,
  onSubmit,
  onCancel,
}: QuoteReplyInputProps) {
  const wrapRef = useRef<View>(null);

  useEffect(() => {
    const onPointerDown = (event: MouseEvent) => {
      const el = wrapRef.current as unknown as HTMLElement | null;
      if (el && event.target instanceof Node && !el.contains(event.target)) onCancel();
    };
    document.addEventListener("mousedown", onPointerDown);
    return () => document.removeEventListener("mousedown", onPointerDown);
  }, [onCancel]);

  const handleKeyPress = useCallback(
    (event: TextInputKeyPressEvent, reply: string, submit: SubmitQuoteReply) => {
      const native = event.nativeEvent as TextInputKeyPressEvent["nativeEvent"] & {
        shiftKey?: boolean;
        metaKey?: boolean;
        ctrlKey?: boolean;
        isComposing?: boolean;
      };
      if (native.isComposing) return;
      if (native.key === "Escape") {
        event.preventDefault();
        onCancel();
        return;
      }
      if (native.key !== "Enter" || native.shiftKey) return;
      event.preventDefault();
      void submit(reply, native.metaKey || native.ctrlKey ? "composer" : undefined);
    },
    [onCancel],
  );

  return (
    <View ref={wrapRef} style={[styles.quoteReply, { left, top }]}>
      <QuoteReplyInput
        serverId={serverId}
        startDictation={startDictation}
        onSubmit={onSubmit}
        onCancel={onCancel}
        onKeyPress={handleKeyPress}
      />
    </View>
  );
}

/** The reply the whole selection sits in, or null when it spans replies. */
function selectedMessageId(range: Range): string | null {
  const node = range.commonAncestorContainer;
  const element = node instanceof Element ? node : node.parentElement;
  return element?.closest(MESSAGE_ID_SELECTOR)?.getAttribute("data-assistant-message-id") ?? null;
}

export function AssistantSelectionCopySurface({
  children,
  serverId,
  style,
  onQuote,
  onReact,
}: AssistantSelectionCopySurfaceProps) {
  const hostRef = useRef<View>(null);
  const [anchor, setAnchor] = useState<QuoteAnchor | null>(null);
  const [draft, setDraft] = useState<QuoteDraft | null>(null);
  const [highlightName] = useState(() => `paseo-quote-span-${++nextQuoteHighlightId}`);

  const handleCopy = useCallback((event: ClipboardEvent<HTMLDivElement>) => {
    const selection = window.getSelection();
    const promptText = createPromptSelectionText(selection);
    if (promptText !== null) {
      event.preventDefault();
      event.clipboardData.setData("text/plain", promptText);
      return;
    }

    const content = createAssistantSelectionClipboardContent(selection);
    if (!content) {
      return;
    }

    event.preventDefault();
    event.clipboardData.setData("text/plain", content.plainText);
    event.clipboardData.setData("text/html", content.html);
  }, []);

  // Read once the selection settles (pointer or keyboard up), not on every `selectionchange`:
  // turning the selection into Markdown walks the rendered message.
  const readSelection = useCallback(() => {
    if (!onQuote && !onReact) return;
    requestAnimationFrame(() => {
      const host = hostRef.current as unknown as HTMLElement | null;
      const selection = window.getSelection();
      if (!host || !selection || selection.rangeCount !== 1 || selection.isCollapsed) {
        setAnchor(null);
        return;
      }
      const range = selection.getRangeAt(0);
      if (!host.contains(range.commonAncestorContainer)) {
        setAnchor(null);
        return;
      }
      const content = createAssistantSelectionClipboardContent(selection);
      if (!content?.plainText.trim()) {
        setAnchor(null);
        return;
      }
      const rect = range.getBoundingClientRect();
      const box = host.getBoundingClientRect();
      const placement = placeSelectionBar({
        selection: {
          top: rect.top - box.top,
          bottom: rect.bottom - box.top,
          left: rect.left - box.left,
          right: rect.right - box.left,
        },
        host: { width: box.width, height: box.height },
        halfWidth:
          (onReact ? REACT_BAR_HALF_WIDTH : QUOTE_BAR_HALF_WIDTH) +
          (onQuote ? DICTATE_BUTTON_HALF_WIDTH : 0),
        barHeight: SELECTION_BAR_HEIGHT,
        above: SELECTION_BAR_CLEARANCE,
        below: 4,
        prefer: "above",
      });
      setAnchor({
        markdown: content.plainText,
        messageId: selectedMessageId(range),
        occurrence: occurrenceOfSelection(range, content.plainText),
        top: placement.top,
        left: placement.center,
      });
    });
  }, [onQuote, onReact]);

  // The button is placed against the selection as it was; any later change of the selection,
  // or a scroll that moves the text under it, takes it away.
  useEffect(() => {
    if (!anchor) return;
    const host = hostRef.current as unknown as HTMLElement | null;
    const clear = () => setAnchor(null);
    const onSelectionChange = () => {
      const selection = window.getSelection();
      if (!selection || selection.isCollapsed) clear();
    };
    document.addEventListener("selectionchange", onSelectionChange);
    host?.addEventListener("scroll", clear, true);
    return () => {
      document.removeEventListener("selectionchange", onSelectionChange);
      host?.removeEventListener("scroll", clear, true);
    };
  }, [anchor]);

  const anchorStyle = useMemo<CSSProperties | undefined>(
    () =>
      anchor
        ? {
            position: "absolute",
            top: anchor.top,
            left: anchor.left,
            transform: "translateX(-50%)",
            zIndex: 10,
          }
        : undefined,
    [anchor],
  );

  // Pressing the button must not collapse the selection before the press lands.
  const keepSelection = useCallback((event: ReactMouseEvent<HTMLDivElement>) => {
    event.preventDefault();
  }, []);

  // Quote opens the reply input at the span. The span is kept as a live range, so the highlight and
  // the input follow it; the native selection is dropped in favour of that highlight.
  const openDraft = useCallback(
    (dictate: boolean) => {
      if (!anchor || !onQuote) return;
      const host = hostRef.current as unknown as HTMLElement | null;
      const selection = window.getSelection();
      const range =
        selection && selection.rangeCount === 1 ? selection.getRangeAt(0).cloneRange() : null;
      const placement = host && range ? draftPlacement(range, host) : null;
      selection?.removeAllRanges();
      setAnchor(null);
      if (!range || !placement) {
        onQuote(anchor.markdown);
        return;
      }
      setDraft({
        markdown: anchor.markdown,
        range,
        highlight: highlightName,
        ...placement,
        dictate,
      });
    },
    [anchor, onQuote, highlightName],
  );
  const handleQuote = useCallback(() => openDraft(false), [openDraft]);
  const handleDictate = useCallback(() => openDraft(true), [openDraft]);

  const draftRange = draft?.range;
  const draftHighlight = draft?.highlight;

  // Mark the quoted span while its reply is typed, and keep the input at the span when the list
  // scrolls or the window resizes. A span that no longer lays out takes the draft with it.
  useEffect(() => {
    if (!draftRange || !draftHighlight || !("highlights" in CSS)) return;
    CSS.highlights.set(draftHighlight, new Highlight(draftRange));
    return () => {
      CSS.highlights.delete(draftHighlight);
    };
  }, [draftRange, draftHighlight]);

  useEffect(() => {
    const host = hostRef.current as unknown as HTMLElement | null;
    if (!draftRange || !host) return;
    const relayout = () => {
      const placement = draftPlacement(draftRange, host);
      setDraft((current) => {
        if (!current || current.range !== draftRange) return current;
        return placement ? { ...current, ...placement } : null;
      });
    };
    host.addEventListener("scroll", relayout, true);
    window.addEventListener("resize", relayout);
    return () => {
      host.removeEventListener("scroll", relayout, true);
      window.removeEventListener("resize", relayout);
    };
  }, [draftRange]);

  const cancelDraft = useCallback(() => setDraft(null), []);
  const submitDraft = useCallback<SubmitQuoteReply>(
    async (reply, destination, sendAction) => {
      if (!draft || !onQuote) return;
      if (sendAction === "alternate") {
        await onQuote(draft.markdown, reply, destination, sendAction);
      } else if (destination) {
        await onQuote(draft.markdown, reply, destination);
      } else {
        await onQuote(draft.markdown, reply);
      }
      setDraft((current) => (current?.range === draft.range ? null : current));
    },
    [draft, onQuote],
  );

  const handleReact = useCallback(
    (emoji: string, sendAction?: QuoteEmojiAction) => {
      if (!anchor?.messageId || !onReact) return;
      if (sendAction === "composer") {
        void onQuote?.(anchor.markdown, emoji, "composer");
      } else if (sendAction === "alternate") {
        onReact(anchor.messageId, emoji, anchor.markdown, anchor.occurrence, sendAction);
      } else {
        onReact(anchor.messageId, emoji, anchor.markdown, anchor.occurrence);
      }
      window.getSelection()?.removeAllRanges();
      setAnchor(null);
    },
    [anchor, onQuote, onReact],
  );

  return (
    <div
      onCopy={handleCopy}
      onMouseUp={readSelection}
      onKeyUp={readSelection}
      style={DISPLAY_CONTENTS}
    >
      <View ref={hostRef} style={style}>
        {children}
        {draft ? (
          <>
            <style>{`::highlight(${draft.highlight}) { background-color: ${styles.quoteSpan.backgroundColor}; color: ${styles.quoteSpan.color}; }`}</style>
            <PositionedQuoteReplyInput
              serverId={serverId}
              left={draft.left}
              top={draft.top}
              startDictation={draft.dictate}
              onSubmit={submitDraft}
              onCancel={cancelDraft}
            />
          </>
        ) : null}
        {anchor ? (
          <div onMouseDown={keepSelection} style={anchorStyle}>
            <SelectionActionBar
              onQuote={onQuote ? handleQuote : undefined}
              onReact={onReact && anchor.messageId ? handleReact : undefined}
              onDictate={onQuote ? handleDictate : undefined}
            />
          </div>
        ) : null}
      </View>
    </div>
  );
}
