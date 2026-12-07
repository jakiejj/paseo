import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { View, type StyleProp, type ViewStyle } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { useTranslation } from "react-i18next";
import { PressHighlight } from "@/components/ui/press-highlight";
import { isWeb } from "@/constants/platform";
import type { AnchoredReactionGroup } from "./assistant-reaction-anchors";

const QUOTE_FLASH_MS = 900;

export function AnchoredReaction({
  group,
  style,
  children,
}: {
  group: AnchoredReactionGroup;
  style?: StyleProp<ViewStyle>;
  children: ReactNode;
}) {
  const { t } = useTranslation();
  const [hovered, setHovered] = useState(false);
  const [focused, setFocused] = useState(false);
  const [flashed, setFlashed] = useState(false);
  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);

  useEffect(() => () => clearTimeout(timer.current), []);
  const showQuote = useCallback(() => {
    clearTimeout(timer.current);
    setFlashed(true);
    timer.current = setTimeout(() => setFlashed(false), QUOTE_FLASH_MS);
  }, []);

  const handleHoverIn = useCallback(() => setHovered(true), []);
  const handleHoverOut = useCallback(() => setHovered(false), []);
  const handleFocus = useCallback(() => setFocused(true), []);
  const handleBlur = useCallback(() => setFocused(false), []);

  const highlighted = hovered || focused || flashed;
  return (
    <>
      <View pointerEvents="none" style={styles.decoration} accessible={false}>
        {group.highlights.map(({ left, top, width, height }) => (
          <View key={`${left}:${top}`} style={[styles.line, { left, top, width, height }]}>
            {highlighted ? (
              <View style={styles.highlight} testID="assistant-reaction-highlight" />
            ) : null}
            <View style={styles.underline} testID="assistant-reaction-underline" />
          </View>
        ))}
      </View>
      <PressHighlight
        accessibilityRole="button"
        accessibilityLabel={t("message.actions.showReactionQuote", {
          reactions: group.emojis.join(" "),
        })}
        style={[style, styles.anchor, { left: group.left, top: group.top }]}
        highlightStyle={styles.pressed}
        testID="assistant-reaction-anchor"
        onHoverIn={handleHoverIn}
        onHoverOut={handleHoverOut}
        onFocus={isWeb ? handleFocus : undefined}
        onBlur={isWeb ? handleBlur : undefined}
        onPress={showQuote}
      >
        {children}
      </PressHighlight>
    </>
  );
}

const absoluteFill = { position: "absolute", top: 0, right: 0, bottom: 0, left: 0 } as const;

const styles = StyleSheet.create((theme) => ({
  decoration: { ...absoluteFill, zIndex: -1 },
  line: { position: "absolute" },
  highlight: {
    ...absoluteFill,
    backgroundColor: theme.colors.surface2,
    borderRadius: theme.borderRadius.sm,
  },
  underline: {
    position: "absolute",
    bottom: 1,
    left: 0,
    right: 0,
    height: 1,
    borderColor: theme.colors.foregroundMuted,
    borderStyle: "dotted",
    ...(isWeb ? { borderBottomWidth: 1 } : { borderWidth: 1 }),
  },
  anchor: { position: "absolute" },
  pressed: { backgroundColor: theme.colors.surface2 },
}));
