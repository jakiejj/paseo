import { useCallback } from "react";
import { View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import Mic from "lucide-react-native/icons/mic";
import TextQuote from "lucide-react-native/icons/text-quote";
import { useTranslation } from "react-i18next";
import { Button } from "@/components/ui/button";
import { QUICK_EMOJIS } from "./quote";

/** The bar's height, for placing it against the selection. */
export const SELECTION_BAR_HEIGHT = 32;
/** Half the width of the bar with Quote alone, and with the emoji row beside it. */
export const QUOTE_BAR_HALF_WIDTH = 44;
export const REACT_BAR_HALF_WIDTH = 150;
/** What the mic adds to the bar's half width: half an icon button and the gap before it. */
export const DICTATE_BUTTON_HALF_WIDTH = 18;

const styles = StyleSheet.create({
  bar: { flexDirection: "row", alignItems: "center", gap: 4 },
});

function EmojiButton({ emoji, onReact }: { emoji: string; onReact: (emoji: string) => void }) {
  const press = useCallback(() => onReact(emoji), [emoji, onReact]);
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
  onReact?: (emoji: string) => void;
  /** Quote the selection and dictate the reply. Without it no mic shows. */
  onDictate?: () => void;
}

/**
 * What selecting text in an agent's reply offers, on every platform: Quote, one button per quick
 * emoji, then the mic, which opens the quoted reply already recording. The surface places it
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
      {onReact
        ? QUICK_EMOJIS.map((emoji) => <EmojiButton key={emoji} emoji={emoji} onReact={onReact} />)
        : null}
      {onDictate ? (
        <Button
          size="sm"
          variant="ghost"
          leftIcon={Mic}
          onPress={onDictate}
          accessibilityLabel={t("message.actions.dictateQuoteReply")}
          testID="assistant-selection-dictate"
        />
      ) : null}
    </View>
  );
}
