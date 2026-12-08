import { useCallback } from "react";
import { useTranslation } from "react-i18next";
import { View } from "react-native";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import ChevronLeft from "lucide-react-native/icons/chevron-left";
import ChevronRight from "lucide-react-native/icons/chevron-right";
import { HeaderToggleButton, headerIconSlotStyle } from "@/components/headers/header-toggle-button";
import {
  extraMutedIconColorMapping,
  iconButtonChromeGlyphSize,
  mutedIconColorMapping,
} from "@/components/ui/icon-button-chrome";
import { useShortcutKeys } from "@/keyboard";
import type { ShortcutKey } from "@/utils/format-shortcut";
import { traverseNavigationHistoryNow } from "./runtime";
import { useCanTraverseNavigationHistory } from "./use-navigation-history";

const ThemedChevronLeft = withUnistyles(ChevronLeft);
const ThemedChevronRight = withUnistyles(ChevronRight);

const NO_KEYS: ShortcutKey[] = [];

interface NavigationHistoryButtonsProps {
  tooltipSide?: "left" | "right" | "top" | "bottom";
  /** The window-owned row draws its icons quieter, like its sidebar toggle. */
  extraMutedIcons?: boolean;
}

/** Back and Forward through the places visited this session. Wide layouts only. */
export function NavigationHistoryButtons({
  tooltipSide = "bottom",
  extraMutedIcons = false,
}: NavigationHistoryButtonsProps) {
  const { t } = useTranslation();
  const { canGoBack, canGoForward } = useCanTraverseNavigationHistory();
  const backKeys = useShortcutKeys("paseo/navigation.back")?.[0] ?? NO_KEYS;
  const forwardKeys = useShortcutKeys("paseo/navigation.forward")?.[0] ?? NO_KEYS;
  const iconColor = extraMutedIcons ? extraMutedIconColorMapping : mutedIconColorMapping;

  const handleBack = useCallback(() => {
    traverseNavigationHistoryNow("back");
  }, []);
  const handleForward = useCallback(() => {
    traverseNavigationHistoryNow("forward");
  }, []);

  return (
    <View style={styles.row}>
      <HeaderToggleButton
        onPress={handleBack}
        disabled={!canGoBack}
        tooltipLabel={t("shell.navigation.back")}
        tooltipKeys={backKeys}
        tooltipSide={tooltipSide}
        testID="navigation-back-button"
        accessibilityRole="button"
        accessibilityLabel={t("shell.navigation.back")}
      >
        <ThemedChevronLeft
          size={iconButtonChromeGlyphSize("large")}
          strokeWidth={1.5}
          uniProps={iconColor}
        />
      </HeaderToggleButton>
      <HeaderToggleButton
        onPress={handleForward}
        disabled={!canGoForward}
        tooltipLabel={t("shell.navigation.forward")}
        tooltipKeys={forwardKeys}
        tooltipSide={tooltipSide}
        testID="navigation-forward-button"
        accessibilityRole="button"
        accessibilityLabel={t("shell.navigation.forward")}
      >
        <ThemedChevronRight
          size={iconButtonChromeGlyphSize("large")}
          strokeWidth={1.5}
          uniProps={iconColor}
        />
      </HeaderToggleButton>
    </View>
  );
}

/** Holds the buttons' width in a header whose real buttons float in the window row. */
export function NavigationHistoryButtonsPlaceholder() {
  return (
    <View pointerEvents="none" style={styles.row}>
      <View style={headerIconSlotStyle.slot} />
      <View style={headerIconSlotStyle.slot} />
    </View>
  );
}

const styles = StyleSheet.create({
  row: {
    flexDirection: "row",
    alignItems: "center",
  },
});
