// A project's header inside Favorites or Recent. It folds that project's rows in that section. A
// folded header shows the project's one status indicator, the same badge a folded project row in
// Show more shows.

import { useCallback, useMemo } from "react";
import { StyleSheet } from "react-native-unistyles";
import { Text, View } from "react-native";
import { isWeb } from "@/constants/platform";
import { PressHighlight } from "@/components/ui/press-highlight";
import { ProjectLeadingVisual } from "@/components/sidebar/project-leading-visual";
import { getSidebarRowBackdrop } from "@/components/sidebar/sidebar-row-backdrop";
import { density } from "@/styles/density";
import type { Theme } from "@/styles/theme";
import type { SidebarStateBucket } from "@/utils/sidebar-agent-state";
import type { FoldableSidebarSection } from "@/stores/sidebar-collapsed-sections-store/state";

export function SidebarSectionProjectHeader({
  section,
  projectViewKey,
  displayName,
  iconDataUri,
  folded,
  statusBucket,
  onToggleProjectFold,
  testID,
}: {
  section: FoldableSidebarSection;
  projectViewKey: string;
  displayName: string;
  iconDataUri: string | null;
  folded: boolean;
  /** The folded project's aggregate status; ignored while the rows show. */
  statusBucket: SidebarStateBucket;
  onToggleProjectFold: (section: FoldableSidebarSection, projectViewKey: string) => void;
  testID: string;
}) {
  const onToggle = useCallback(
    () => onToggleProjectFold(section, projectViewKey),
    [onToggleProjectFold, section, projectViewKey],
  );
  const accessibilityState = useMemo(() => ({ expanded: !folded }), [folded]);
  return (
    <PressHighlight
      onPress={onToggle}
      accessibilityRole={isWeb ? undefined : "button"}
      accessibilityLabel={displayName}
      accessibilityState={accessibilityState}
      style={styles.row}
      testID={testID}
    >
      <View style={styles.leading}>
        <ProjectLeadingVisual
          displayName={displayName}
          iconDataUri={iconDataUri}
          statusBucket={folded ? statusBucket : null}
          projectViewKey={projectViewKey}
          backdrop={getSidebarRowBackdrop({
            isDragging: false,
            isHighlighted: false,
            selected: false,
            isHovered: false,
          })}
          chevron={folded ? "expand" : "collapse"}
          showChevron
        />
      </View>
      <Text style={styles.title} numberOfLines={1}>
        {displayName}
      </Text>
    </PressHighlight>
  );
}

const styles = StyleSheet.create((theme: Theme) => ({
  row: {
    minHeight: density.rowHeight,
    paddingVertical: theme.spacing[1],
    paddingHorizontal: theme.spacing[2],
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    borderRadius: theme.borderRadius.lg,
  },
  leading: {
    flexShrink: 0,
  },
  title: {
    flex: 1,
    minWidth: 0,
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.base,
  },
}));
