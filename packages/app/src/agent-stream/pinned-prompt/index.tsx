import { useCallback, useEffect, useMemo, useState, useSyncExternalStore } from "react";
import { useTranslation } from "react-i18next";
import { Platform, StyleSheet as RNStyleSheet, Text, View, type FocusEvent } from "react-native";
import Animated, {
  FadeIn,
  FadeOut,
  useAnimatedStyle,
  useSharedValue,
  withTiming,
} from "react-native-reanimated";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import ArrowUp from "lucide-react-native/icons/arrow-up";
import ChevronDown from "lucide-react-native/icons/chevron-down";
import ChevronUp from "lucide-react-native/icons/chevron-up";
import { CHAT_COLUMN_RAIL_DATASET } from "@/chat-rail";
import { ToolbarButton } from "@/components/ui/pane-content-toolbar";
import { PressHighlight } from "@/components/ui/press-highlight";
import { ScrollView } from "@/components/ui/scroll-view";
import { isWeb } from "@/constants/platform";
import type { Theme } from "@/styles/theme";
import type { UserMessageItem } from "@/types/stream";
import { formatMessageTimestamp } from "@/utils/time";
import { useStreamTopOverlayInset } from "../top-overlay";
import type { PinnedPromptController } from "./model";

const mutedIcon = (theme: Theme) => ({
  color: theme.colors.foregroundMuted,
  size: theme.iconSize.md,
});
const JumpIcon = withUnistyles(ArrowUp, mutedIcon);
const OpenIcon = withUnistyles(ChevronDown, mutedIcon);
const CloseIcon = withUnistyles(ChevronUp, mutedIcon);

// Android skips entry and exit animations: react-native-reanimated#8422.
const fadeIn = Platform.OS === "android" ? undefined : FadeIn.duration(150);
const fadeOut = Platform.OS === "android" ? undefined : FadeOut.duration(150);

// Lower fills let a line of chat text behind the bar run into the prompt's own.
const DIMMED_FILL_OPACITY = 0.85;
const DIMMED_CONTENT_OPACITY = 0.7;
const SOLIDIFY_MS = 120;
const DIM_MS = 300;

interface PinnedPromptProps {
  controller: PinnedPromptController;
  contentMaxWidth: number | undefined;
  onJump: (messageId: string) => void;
}

/** The prompt the reader is under, floated over the top of the timeline. */
export function PinnedPrompt({ controller, contentMaxWidth, onJump }: PinnedPromptProps) {
  const prompt = useSyncExternalStore(controller.subscribe, controller.get, controller.get);
  const topInset = useStreamTopOverlayInset();
  const positionStyle = useMemo(() => [styles.position, { top: topInset }], [topInset]);
  const columnStyle = useMemo(
    () => [styles.column, { maxWidth: contentMaxWidth }],
    [contentMaxWidth],
  );
  if (!prompt) return null;
  return (
    <View style={positionStyle} dataSet={CHAT_COLUMN_RAIL_DATASET} pointerEvents="box-none">
      <View style={columnStyle} pointerEvents="box-none">
        <Animated.View entering={fadeIn} exiting={fadeOut} pointerEvents="box-none">
          <PinnedPromptCard prompt={prompt} controller={controller} onJump={onJump} />
        </Animated.View>
      </View>
    </View>
  );
}

/** Fades one layer of the bar to `dimmedOpacity` while it is dimmed. */
function useDimStyle(isDimmed: boolean, dimmedOpacity: number) {
  const target = isDimmed ? dimmedOpacity : 1;
  const opacity = useSharedValue(target);
  useEffect(() => {
    opacity.value = withTiming(target, { duration: isDimmed ? DIM_MS : SOLIDIFY_MS });
  }, [isDimmed, opacity, target]);
  // The dependency lets web builds without the worklets plugin subscribe to the shared value.
  return useAnimatedStyle(() => ({ opacity: opacity.value }), [opacity]);
}

// A mouse click leaves focus on the button, which would keep the prompt up after the pointer goes.
function isKeyboardFocus(event: FocusEvent): boolean {
  if (!isWeb) return true;
  const target: unknown = event.target;
  return target instanceof HTMLElement && target.matches(":focus-visible");
}

function PinnedPromptCard({
  prompt,
  controller,
  onJump,
}: {
  prompt: UserMessageItem;
  controller: PinnedPromptController;
  onJump: (messageId: string) => void;
}) {
  const { t } = useTranslation();
  const isDimmed = useSyncExternalStore(
    controller.subscribe,
    controller.isDimmed,
    controller.isDimmed,
  );
  const fillStyle = useDimStyle(isDimmed, DIMMED_FILL_OPACITY);
  const contentStyle = useDimStyle(isDimmed, DIMMED_CONTENT_OPACITY);
  const [isHovered, setIsHovered] = useState(false);
  const [isFocused, setIsFocused] = useState(false);
  const [openPromptId, setOpenPromptId] = useState<string | null>(null);
  const isOpen = openPromptId === prompt.id;
  // Another prompt took the bar over, so scrolling back does not open the first one again.
  if (openPromptId !== null && !isOpen) setOpenPromptId(null);

  const isHeld = isHovered || isFocused || isOpen;
  useEffect(() => {
    controller.setHeld(isHeld);
  }, [controller, isHeld]);
  // Unmounting under the pointer sends no leave event.
  useEffect(() => () => controller.setHeld(false), [controller]);

  const handlePointerEnter = useCallback(() => setIsHovered(true), []);
  const handlePointerLeave = useCallback(() => setIsHovered(false), []);
  const handleFocus = useCallback((event: FocusEvent) => setIsFocused(isKeyboardFocus(event)), []);
  const handleBlur = useCallback(() => setIsFocused(false), []);
  const handleJump = useCallback(() => {
    setOpenPromptId(null);
    onJump(prompt.id);
  }, [onJump, prompt.id]);
  const handleToggle = useCallback(
    () => setOpenPromptId((current) => (current === prompt.id ? null : prompt.id)),
    [prompt.id],
  );

  const text = prompt.text.trim();
  const line = text.replace(/\s+/g, " ") || t("agentStream.pinnedPromptAttachments");
  const time = useMemo(() => formatMessageTimestamp(prompt.timestamp), [prompt.timestamp]);
  const ToggleIcon = isOpen ? CloseIcon : OpenIcon;

  return (
    <View
      style={styles.card}
      onPointerEnter={handlePointerEnter}
      onPointerLeave={handlePointerLeave}
      testID="pinned-prompt"
    >
      <Animated.View style={[layout.fill, fillStyle]} pointerEvents="none">
        <View style={styles.backdrop} />
        <View style={styles.surface} />
      </Animated.View>
      {isOpen ? (
        <ScrollView style={styles.body} contentContainerStyle={styles.bodyContent}>
          <Text style={styles.bodyText} selectable testID="pinned-prompt-body">
            {text}
          </Text>
        </ScrollView>
      ) : null}
      <Animated.View style={contentStyle}>
        <View style={styles.bar}>
          <PressHighlight
            style={styles.jump}
            highlightStyle={styles.active}
            onPress={handleJump}
            onFocus={handleFocus}
            onBlur={handleBlur}
            accessibilityRole="button"
            accessibilityLabel={`${t("agentStream.goToPrompt")}: ${line}`}
            testID="pinned-prompt-jump"
          >
            <JumpIcon />
            <Text style={isOpen ? styles.mutedLine : styles.line} numberOfLines={1}>
              {isOpen ? t("agentStream.goToPrompt") : line}
            </Text>
            <Text style={styles.time}>{time}</Text>
          </PressHighlight>
          {text ? (
            <ToolbarButton
              label={t(isOpen ? "turnSummary.showLess" : "turnSummary.showMore")}
              onPress={handleToggle}
              onFocus={handleFocus}
              onBlur={handleBlur}
              style={styles.toggle}
              testID="pinned-prompt-toggle"
            >
              <ToggleIcon />
            </ToolbarButton>
          ) : null}
        </View>
      </Animated.View>
    </View>
  );
}

// Plain React Native styles: Reanimated animates these nodes, which must not carry theme-driven
// Unistyles (docs/unistyles.md).
const layout = RNStyleSheet.create({
  fill: { position: "absolute", top: 0, left: 0, right: 0, bottom: 0 },
});

const styles = StyleSheet.create((theme) => ({
  position: {
    position: "absolute",
    left: 0,
    right: 0,
    alignItems: "center",
    paddingHorizontal: { xs: theme.spacing[3], md: theme.spacing[4] },
  },
  column: {
    width: "100%",
    paddingTop: theme.spacing[2],
  },
  // Keeps the content inside the surface's border.
  card: {
    padding: theme.borderWidth[1],
  },
  // Covers the strip of timeline between the top edge and the card.
  backdrop: {
    position: "absolute",
    top: -theme.spacing[2],
    left: 0,
    right: 0,
    height: theme.spacing[6],
    backgroundColor: theme.colors.surface0,
  },
  surface: {
    flex: 1,
    backgroundColor: theme.colors.surface2,
    borderWidth: theme.borderWidth[1],
    borderColor: theme.colors.borderAccent,
    borderRadius: theme.borderRadius.xl,
    ...theme.shadow.md,
  },
  bar: {
    flexDirection: "row",
    minHeight: { xs: 44, md: 36 },
    padding: 2,
  },
  jump: {
    flex: 1,
    minWidth: 0,
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    paddingHorizontal: theme.spacing[2],
    borderRadius: theme.borderRadius.lg,
  },
  toggle: {
    alignSelf: "center",
  },
  active: {
    backgroundColor: theme.colors.surface3,
  },
  line: {
    flex: 1,
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
  },
  mutedLine: {
    flex: 1,
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.base,
  },
  time: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
  body: {
    maxHeight: 240,
  },
  bodyContent: {
    paddingHorizontal: theme.spacing[4],
    paddingTop: theme.spacing[3],
    paddingBottom: theme.spacing[1],
  },
  bodyText: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
    lineHeight: theme.fontSize.base * 1.5,
  },
}));
