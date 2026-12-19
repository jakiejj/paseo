import { useCallback } from "react";
import { View, type GestureResponderEvent } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import Mic from "lucide-react-native/icons/mic";
import TextQuote from "lucide-react-native/icons/text-quote";
import { useTranslation } from "react-i18next";
import { Button } from "@/components/ui/button";
import { QUICK_EMOJIS, quoteReplySendActionFromPress, type QuoteReplySendAction } from "./quote";

/** The bar's height, for placing it against the selection. */
export const SELECTION_BAR_HEIGHT = 32;
/** Half the width of the bar with Quote alone, and with the emoji row beside it. */
export const QUOTE_BAR_HALF_WIDTH = 44;
export const REACT_BAR_HALF_WIDTH = 145;
/** What the mic adds to the bar's half width: half an icon button and half the adjacent gap. */
export const DICTATE_BUTTON_HALF_WIDTH = 17;

const styles = StyleSheet.create({
  bar: { flexDirection: "row", alignItems: "center", gap: 2 },
});

function EmojiButton({
  emoji,
  onReact,
}: {
  emoji: string;
  onReact: (emoji: string, sendAction?: QuoteReplySendAction) => void;
}) {
  const press = useCallback(
    (event: GestureResponderEvent) => {
      const sendAction = quoteReplySendActionFromPress(event);
      if (sendAction === "alternate") onReact(emoji, sendAction);
      else onReact(emoji);
    },
    [emoji, onReact],
  );
  return (
    <Button size="sm" variant="ghost" onPress={press} accessibilityLabel={emoji}>
      {emoji}
    </Button>
  );
}

interface SelectionActionBarProps {
  /** Quote the selection. Without it no Quote action shows. */
  onQuote?: () => void;
  /** Reply with an emoji and the selection. Without it no emoji shows. */
  onReact?: (emoji: string, sendAction?: QuoteReplySendAction) => void;
  /** Quote the selection and dictate the reply. Without it no mic shows. */
  onDictate?: () => void;
}

/**
 * What selecting text in an agent's reply offers, on every platform: Quote, the mic to start recording
 * a quoted reply, then one button per quick emoji. The surface places the bar
 * against the selection.
 */
export function SelectionActionBar({ onQuote, onReact, onDictate }: SelectionActionBarProps) {
  const { t } = useTranslation();
  return (
    <View style={styles.bar} testID="assistant-selection-bar">
      {onQuote ? (
        <Button size="sm" leftIcon={TextQuote} onPress={onQuote}>
          {t("message.actions.quote")}
        </Button>
      ) : null}
      {onDictate ? (
        <Button
          size="sm"
          variant="secondary"
          leftIcon={Mic}
          onPress={onDictate}
          accessibilityLabel={t("message.actions.dictateQuoteReply")}
          testID="assistant-selection-dictate"
        />
      ) : null}
      {onReact
        ? QUICK_EMOJIS.map((emoji) => <EmojiButton key={emoji} emoji={emoji} onReact={onReact} />)
        : null}
    </View>
  );
}
