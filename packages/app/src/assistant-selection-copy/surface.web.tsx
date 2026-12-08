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
import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import { View, type StyleProp, type TextInputKeyPressEvent, type ViewStyle } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import TextQuote from "lucide-react-native/icons/text-quote";
import { useTranslation } from "react-i18next";
import { Button } from "@/components/ui/button";
import { QuoteReplyInput } from "./quote-reply-input";
import { createAssistantSelectionClipboardContent } from "./content.web";
import { ANCHOR_GAP, lastLine, lineBoxes, occurrenceOfSelection } from "./reaction-anchor.web";
import { QUICK_EMOJIS } from "./quote";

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

const barStyle = { flexDirection: "row", alignItems: "center", gap: 4 } as const;

function EmojiButton({ emoji, onReact }: { emoji: string; onReact: (emoji: string) => void }) {
  const press = useCallback(() => onReact(emoji), [emoji, onReact]);
  return (
    <Button size="sm" variant="ghost" onPress={press} accessibilityLabel={emoji}>
      {emoji}
    </Button>
  );
}

interface AssistantSelectionCopySurfaceProps {
  children: ReactNode;
  client: DaemonClient | null;
  serverId: string;
  style?: StyleProp<ViewStyle>;
  /**
   * Quote the selected reply text; given the selection's Markdown and the reply typed under the
   * quote (empty for a bare quote). Without it no Quote action shows.
   */
  onQuote?: (markdown: string, reply?: string) => void | Promise<void>;
  /** Reply to the message the selection is in with an emoji and the quoted text. */
  onReact?: (messageId: string, emoji: string, markdown: string, occurrence?: number) => void;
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
// Room the Quote button needs above the selection before it flips below it.
const QUOTE_BUTTON_CLEARANCE = 36;
const QUOTE_BUTTON_HALF_WIDTH = 44;
// With the emoji row beside Quote, the bar is wider.
const REACT_BAR_HALF_WIDTH = 150;
const MESSAGE_ID_SELECTOR = "[data-assistant-message-id]";

/** A quote whose reply is being typed: the span it quotes stays live, and the input sits at its end. */
interface QuoteDraft {
  markdown: string;
  range: Range;
  highlight: string;
  left: number;
  top: number;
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
  client: DaemonClient | null;
  serverId: string;
  left: number;
  top: number;
  onSubmit: (reply: string) => void | Promise<void>;
  onCancel: () => void;
}

/** One line that grows with its text. Enter quotes with the reply; Shift+Enter adds a line; Escape or a click outside cancels. */
function PositionedQuoteReplyInput({
  client,
  serverId,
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
    (event: TextInputKeyPressEvent, reply: string, submit: (reply: string) => void) => {
      const native = event.nativeEvent as TextInputKeyPressEvent["nativeEvent"] & {
        shiftKey?: boolean;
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
      submit(reply);
    },
    [onCancel],
  );

  return (
    <View ref={wrapRef} style={[styles.quoteReply, { left, top }]}>
      <QuoteReplyInput
        client={client}
        serverId={serverId}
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
  client,
  serverId,
  style,
  onQuote,
  onReact,
}: AssistantSelectionCopySurfaceProps) {
  const { t } = useTranslation();
  const hostRef = useRef<View>(null);
  const [anchor, setAnchor] = useState<QuoteAnchor | null>(null);
  const [draft, setDraft] = useState<QuoteDraft | null>(null);
  const [highlightName] = useState(() => `paseo-quote-span-${++nextQuoteHighlightId}`);

  const handleCopy = useCallback((event: ClipboardEvent<HTMLDivElement>) => {
    const content = createAssistantSelectionClipboardContent(window.getSelection());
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
      const above = rect.top - box.top - QUOTE_BUTTON_CLEARANCE;
      const center = rect.left - box.left + rect.width / 2;
      const halfWidth = onReact ? REACT_BAR_HALF_WIDTH : QUOTE_BUTTON_HALF_WIDTH;
      setAnchor({
        markdown: content.plainText,
        messageId: selectedMessageId(range),
        occurrence: occurrenceOfSelection(range, content.plainText),
        top: above >= 0 ? above : rect.bottom - box.top + 4,
        left: Math.min(Math.max(center, halfWidth), Math.max(box.width - halfWidth, halfWidth)),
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
  const handleQuote = useCallback(() => {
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
    setDraft({ markdown: anchor.markdown, range, highlight: highlightName, ...placement });
  }, [anchor, onQuote, highlightName]);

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
  const submitDraft = useCallback(
    async (reply: string) => {
      if (!draft || !onQuote) return;
      await onQuote(draft.markdown, reply);
      setDraft((current) => (current?.range === draft.range ? null : current));
    },
    [draft, onQuote],
  );

  const handleReact = useCallback(
    (emoji: string) => {
      if (!anchor?.messageId || !onReact) return;
      onReact(anchor.messageId, emoji, anchor.markdown, anchor.occurrence);
      window.getSelection()?.removeAllRanges();
      setAnchor(null);
    },
    [anchor, onReact],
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
              client={client}
              serverId={serverId}
              left={draft.left}
              top={draft.top}
              onSubmit={submitDraft}
              onCancel={cancelDraft}
            />
          </>
        ) : null}
        {anchor ? (
          <div onMouseDown={keepSelection} style={anchorStyle}>
            <View style={barStyle}>
              {onQuote ? (
                <Button size="sm" leftIcon={TextQuote} onPress={handleQuote}>
                  {t("message.actions.quote")}
                </Button>
              ) : null}
              {onReact && anchor.messageId
                ? QUICK_EMOJIS.map((emoji) => (
                    <EmojiButton key={emoji} emoji={emoji} onReact={handleReact} />
                  ))
                : null}
            </View>
          </div>
        ) : null}
      </View>
    </div>
  );
}
