// The row's star: a separate pressable beside the row that toggles `favorite` without opening the
// workspace. It is always visible when starred, and on native and compact layouts. On desktop it
// shows on hover. Its slot keeps its width either way, so showing it never moves the title.
// While a pointer row shows its hover actions, the star moves into them (`concealed` empties this
// slot): those actions overlay the title from the right and are wider than the time they cover, so
// they would otherwise land on top of the star.

import { useMemo } from "react";
import { View } from "react-native";
import { useTranslation } from "react-i18next";
import Star from "lucide-react-native/icons/star";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import { PressHighlight } from "@/components/ui/press-highlight";
import { useIsCompactFormFactor } from "@/constants/layout";
import { isNative, isWeb } from "@/constants/platform";
import type { Theme } from "@/styles/theme";
import { useWorkspaceFavoriteAction } from "@/rust-v2/favorite";

const foregroundMutedColorMapping = (theme: Theme) => ({
  color: theme.colors.foregroundMuted,
});
const starredColorMapping = (theme: Theme) => ({
  color: theme.colors.foreground,
  fill: theme.colors.foreground,
});

const ThemedStar = withUnistyles(Star);

const STAR_SIZE = 14;
const SLOT_SIZE = 18;
const SLOT_GAP = 8;
/** The width the star and its gap take up left of the next action. */
export const FAVORITE_BUTTON_FOOTPRINT = SLOT_SIZE + SLOT_GAP;

/** Null on hosts that cannot store favorites, so their rows keep the layout they had. */
export function SidebarWorkspaceFavoriteButton({
  workspaceKey,
  serverId,
  workspaceId,
  favorite,
  hovered,
  concealed = false,
}: {
  workspaceKey: string;
  serverId: string | undefined;
  workspaceId: string | undefined;
  favorite: boolean;
  hovered: boolean;
  /** The star is drawn among the hover actions instead; keep only this slot's width. */
  concealed?: boolean;
}) {
  const { t } = useTranslation();
  const isCompact = useIsCompactFormFactor();
  const action = useWorkspaceFavoriteAction(serverId, workspaceId, favorite);
  const isFavorite = action?.isFavorite ?? false;
  const accessibilityState = useMemo(() => ({ selected: isFavorite }), [isFavorite]);
  if (!action) return null;
  if (concealed) return <View style={styles.slot} />;
  const revealed = isFavorite || hovered || isNative || isCompact;
  const label = action.isFavorite
    ? t("rustV2.workspaceList.unfavorite")
    : t("rustV2.workspaceList.favorite");
  return (
    <View
      style={[styles.slot, !revealed && styles.hidden]}
      pointerEvents={revealed ? "auto" : "none"}
    >
      <PressHighlight
        hitSlop={4}
        style={styles.button}
        onPress={action.toggle}
        accessibilityRole={isWeb ? undefined : "button"}
        accessibilityLabel={label}
        accessibilityState={accessibilityState}
        testID={`sidebar-workspace-favorite-button-${workspaceKey}`}
      >
        {() => (
          <ThemedStar
            size={STAR_SIZE}
            uniProps={action.isFavorite ? starredColorMapping : foregroundMutedColorMapping}
          />
        )}
      </PressHighlight>
    </View>
  );
}

const styles = StyleSheet.create(() => ({
  slot: {
    width: SLOT_SIZE,
    height: SLOT_SIZE,
    marginRight: SLOT_GAP,
    alignItems: "center",
    justifyContent: "center",
    flexShrink: 0,
  },
  hidden: {
    opacity: 0,
  },
  button: {
    width: SLOT_SIZE,
    height: SLOT_SIZE,
    alignItems: "center",
    justifyContent: "center",
    borderRadius: 4,
  },
}));
