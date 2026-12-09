import { Text } from "react-native";
import { useTranslation } from "react-i18next";
import { StyleSheet } from "react-native-unistyles";
import { PressHighlight } from "@/components/ui/press-highlight";
import { COMPOSER_PADDING_HORIZONTAL } from "@/composer/input/toolbar-rails";

const styles = StyleSheet.create((theme) => ({
  row: {
    paddingHorizontal: COMPOSER_PADDING_HORIZONTAL,
    paddingVertical: theme.spacing[1],
  },
  pressed: {
    backgroundColor: theme.colors.surface1,
  },
  text: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
}));

/**
 * Says a permission or question is waiting and that sending skips it. Pressing it scrolls the
 * timeline to the waiting card. Shown only while one is pending, so the composer stays usable.
 */
export function PendingInputNotice({ onPress }: { onPress?: () => void }) {
  const { t } = useTranslation();
  return (
    <PressHighlight
      accessibilityRole="button"
      onPress={onPress}
      style={styles.row}
      highlightStyle={styles.pressed}
      testID="composer-pending-input-notice"
    >
      <Text style={styles.text}>{t("composer.pendingInput.notice")}</Text>
    </PressHighlight>
  );
}
