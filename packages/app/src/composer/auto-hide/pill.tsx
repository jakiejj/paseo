import ChevronDown from "lucide-react-native/icons/chevron-down";
import Mic from "lucide-react-native/icons/mic";
import Paperclip from "lucide-react-native/icons/paperclip";
import { useCallback, useMemo } from "react";
import {
  StyleSheet as RNStyleSheet,
  Text,
  View,
  type StyleProp,
  type ViewStyle,
} from "react-native";
import Animated, { useAnimatedStyle, useSharedValue } from "react-native-reanimated";
import { useSafeAreaInsets } from "react-native-safe-area-context";
import { StyleSheet } from "react-native-unistyles";
import { useTranslation } from "react-i18next";
import { ToolbarButton } from "@/components/ui/pane-content-toolbar";
import { PressHighlight } from "@/components/ui/press-highlight";
import { useIconButtonChromeGlyphSize } from "@/components/ui/icon-button-chrome";
import { resolveComposerBottomPlacement } from "@/composer/dock/internal/capacity";
import { SPACING } from "@/styles/theme";
import { useComposerAutoHidePill, type ComposerAutoHidePillState } from "./index";

/** How far the pill rises as it fades in. */
const PILL_RISE = SPACING[2];
const ATTACHMENT_GLYPH_SIZE = 12;

/**
 * The hidden composer's stand-in, in the thumb zone: jump to the latest messages, dictate, or
 * write. Only its fills are see-through, so the timeline shows behind it while the glyphs and the
 * label keep their contrast; the fills turn solid while a button is pressed.
 */
export function ComposerAutoHidePill() {
  const pill = useComposerAutoHidePill();
  return pill ? <Pill pill={pill} /> : null;
}

function Pill({ pill }: { pill: ComposerAutoHidePillState }) {
  const { t } = useTranslation();
  const insets = useSafeAreaInsets();
  const glyphSize = useIconButtonChromeGlyphSize("large");
  const { progress, pillTransparency, visibility, attachmentCount, store } = pill;
  const messageLabel = t("composer.autoHide.message");
  const attachmentsLabel =
    attachmentCount > 0 ? t("composer.autoHide.attachments", { count: attachmentCount }) : null;
  const pressed = useSharedValue(0);
  const isInteractive = visibility === "hidden";
  const bottom = resolveComposerBottomPlacement({
    safeAreaBottom: insets.bottom,
    contentSpacing: SPACING[4],
  }).restingPadding;
  // Held sideways, a phone's rounded corner or notch can sit at the right edge.
  const right = SPACING[4] + insets.right;
  const placement = useMemo(() => ({ bottom, right }), [bottom, right]);
  // The dependencies let web builds without the worklets plugin subscribe to the shared values.
  const fade = useAnimatedStyle(
    () => ({
      opacity: progress.value,
      transform: [{ translateY: (1 - progress.value) * PILL_RISE }],
    }),
    [progress],
  );
  const fill = useAnimatedStyle(
    () => ({ opacity: pressed.value === 1 ? 1 : 1 - pillTransparency }),
    [pressed, pillTransparency],
  );
  const pressIn = useCallback(() => {
    pressed.value = 1;
  }, [pressed]);
  const pressOut = useCallback(() => {
    pressed.value = 0;
  }, [pressed]);

  return (
    <Animated.View
      style={[pillLayout.frame, placement, fade]}
      pointerEvents={isInteractive ? "box-none" : "none"}
      accessibilityElementsHidden={!isInteractive}
      importantForAccessibility={isInteractive ? "auto" : "no-hide-descendants"}
      testID="composer-auto-hide-pill"
    >
      <View style={styles.row}>
        <PillFill fill={fill} style={styles.surfaceFill} testID="composer-auto-hide-pill-fill" />
        <View style={styles.chip}>
          <PillFill fill={fill} style={styles.latestFill} />
          <ToolbarButton
            round
            size="large"
            label={t("composer.autoHide.latest")}
            onPress={store.revealAndJumpToLatest}
            onPressIn={pressIn}
            onPressOut={pressOut}
            testID="composer-auto-hide-latest"
          >
            <ChevronDown size={glyphSize} color={styles.glyph.color} />
          </ToolbarButton>
        </View>
        <ToolbarButton
          round
          size="large"
          label={t("composer.voice.startDictation")}
          onPress={store.revealAndDictate}
          onPressIn={pressIn}
          onPressOut={pressOut}
          testID="composer-auto-hide-dictate"
        >
          <Mic size={glyphSize} color={styles.glyph.color} />
        </ToolbarButton>
        <View style={styles.messageChip}>
          <PillFill fill={fill} style={styles.messageFill} />
          <PressHighlight
            accessibilityRole="button"
            accessibilityLabel={
              attachmentsLabel ? `${messageLabel}, ${attachmentsLabel}` : messageLabel
            }
            style={styles.message}
            highlightStyle={styles.messagePressed}
            onPress={store.revealAndFocus}
            onPressIn={pressIn}
            onPressOut={pressOut}
            testID="composer-auto-hide-message"
          >
            <Text style={styles.messageLabel}>{messageLabel}</Text>
            {attachmentCount > 0 ? <AttachmentBadge count={attachmentCount} /> : null}
          </PressHighlight>
        </View>
      </View>
    </Animated.View>
  );
}

/** The attachments that folded away with the composer, so the reader knows they are still there. */
function AttachmentBadge({ count }: { count: number }) {
  return (
    <View style={styles.attachmentBadge} testID="composer-auto-hide-attachments">
      <Paperclip size={ATTACHMENT_GLYPH_SIZE} color={styles.attachmentBadgeText.color} />
      <Text style={styles.attachmentBadgeText}>{count}</Text>
    </View>
  );
}

/** A see-through fill behind pill content. Reanimated fades the wrapper; the theme paints inside. */
function PillFill({
  fill,
  style,
  testID,
}: {
  fill: ReturnType<typeof useAnimatedStyle<ViewStyle>>;
  style: StyleProp<ViewStyle>;
  testID?: string;
}) {
  return (
    <Animated.View style={[pillLayout.fill, fill]} pointerEvents="none" testID={testID}>
      <View style={[pillLayout.fill, style]} />
    </Animated.View>
  );
}

// Plain React Native styles: Reanimated animates these nodes, which must not carry theme-driven
// Unistyles (docs/unistyles.md).
const pillLayout = RNStyleSheet.create({
  frame: { position: "absolute" },
  fill: { position: "absolute", top: 0, left: 0, right: 0, bottom: 0 },
});

const styles = StyleSheet.create((theme) => ({
  row: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[0.5],
    padding: theme.spacing[1],
  },
  surfaceFill: {
    borderRadius: theme.borderRadius.full,
    borderWidth: theme.borderWidth[1],
    borderColor: theme.colors.borderAccent,
    backgroundColor: theme.colors.surface2,
    ...theme.shadow.md,
  },
  chip: {
    borderRadius: theme.borderRadius.full,
  },
  latestFill: {
    borderRadius: theme.borderRadius.full,
    backgroundColor: theme.colors.surface3,
  },
  glyph: {
    color: theme.colors.foreground,
  },
  messageChip: {
    alignSelf: "stretch",
  },
  messageFill: {
    borderRadius: theme.borderRadius.full,
    borderWidth: theme.borderWidth[1],
    borderColor: theme.colors.border,
    backgroundColor: theme.colors.surface0,
  },
  message: {
    flex: 1,
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    paddingHorizontal: theme.spacing[3.5],
    borderRadius: theme.borderRadius.full,
  },
  messagePressed: {
    backgroundColor: theme.colors.surface1,
  },
  // Full foreground, not the placeholder's muted tone: the label sits over the timeline's text.
  messageLabel: {
    fontSize: theme.fontSize.base,
    color: theme.colors.foreground,
  },
  attachmentBadge: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[0.5],
    paddingHorizontal: theme.spacing[1.5],
    paddingVertical: theme.spacing[0.5],
    borderRadius: theme.borderRadius.full,
    backgroundColor: theme.colors.accent,
  },
  attachmentBadgeText: {
    fontSize: theme.fontSize.sm,
    fontWeight: "600",
    color: theme.colors.accentForeground,
  },
}));
