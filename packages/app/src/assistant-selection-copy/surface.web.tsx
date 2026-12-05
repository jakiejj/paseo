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
import { View, type StyleProp, type ViewStyle } from "react-native";
import { TextQuote } from "lucide-react-native";
import { useTranslation } from "react-i18next";
import { Button } from "@/components/ui/button";
import { createAssistantSelectionClipboardContent } from "./content.web";
import { occurrenceOfSelection } from "./reaction-anchor.web";
import { QUICK_EMOJIS } from "./quote";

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
  style?: StyleProp<ViewStyle>;
  /** Quote the selected reply text; given the selection's Markdown. Without it no Quote action shows. */
  onQuote?: (markdown: string) => void;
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

/** The reply the whole selection sits in, or null when it spans replies. */
function selectedMessageId(range: Range): string | null {
  const node = range.commonAncestorContainer;
  const element = node instanceof Element ? node : node.parentElement;
  return element?.closest(MESSAGE_ID_SELECTOR)?.getAttribute("data-assistant-message-id") ?? null;
}

export function AssistantSelectionCopySurface({
  children,
  style,
  onQuote,
  onReact,
}: AssistantSelectionCopySurfaceProps) {
  const { t } = useTranslation();
  const hostRef = useRef<View>(null);
  const [anchor, setAnchor] = useState<QuoteAnchor | null>(null);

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

  const handleQuote = useCallback(() => {
    if (!anchor || !onQuote) return;
    onQuote(anchor.markdown);
    window.getSelection()?.removeAllRanges();
    setAnchor(null);
  }, [anchor, onQuote]);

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
