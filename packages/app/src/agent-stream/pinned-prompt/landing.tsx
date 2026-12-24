import { useCallback, useSyncExternalStore, type ReactNode } from "react";
import { Platform, View } from "react-native";
import Animated, { FadeOut } from "react-native-reanimated";
import { StyleSheet } from "react-native-unistyles";
import type { PinnedPromptController } from "./model";

// Android skips entry and exit animations: react-native-reanimated#8422.
const fadeOut = Platform.OS === "android" ? undefined : FadeOut.duration(400);

/** Tints a prompt's row for a moment after a jump to it. */
export function PromptLanding({
  controller,
  messageId,
  children,
}: {
  controller: PinnedPromptController;
  messageId: string;
  children: ReactNode;
}) {
  const read = useCallback(() => controller.landedId() === messageId, [controller, messageId]);
  const isLanded = useSyncExternalStore(controller.subscribe, read, read);
  return (
    <View>
      {isLanded ? (
        <Animated.View
          exiting={fadeOut}
          style={styles.tint}
          pointerEvents="none"
          testID="prompt-landing"
        />
      ) : null}
      {children}
    </View>
  );
}

const styles = StyleSheet.create((theme) => ({
  tint: {
    position: "absolute",
    top: 0,
    right: 0,
    bottom: 0,
    left: 0,
    borderRadius: theme.borderRadius["2xl"],
    backgroundColor: theme.colors.surface2,
  },
}));
