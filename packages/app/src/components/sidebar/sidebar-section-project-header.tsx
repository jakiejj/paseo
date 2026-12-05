// A project's header inside Favorites or Recent. It folds that project's rows in that section. A
// folded header shows the indicator of its most recently active workspace.

import { useCallback, useMemo } from "react";
import { StyleSheet } from "react-native-unistyles";
import { Text, View } from "react-native";
import { isWeb } from "@/constants/platform";
import { PressHighlight } from "@/components/ui/press-highlight";
import { ProjectLeadingVisual } from "@/components/sidebar/project-leading-visual";
import { SidebarFoldedIdleDot } from "@/components/sidebar/sidebar-folded-idle-dot";
import { getSidebarRowBackdrop } from "@/components/sidebar/sidebar-row-backdrop";
import type { FoldedHeaderIndicator } from "@/components/sidebar/folded-project-status";
import { density } from "@/styles/density";
import type { Theme } from "@/styles/theme";
import type { FoldableSidebarSection } from "@/stores/sidebar-collapsed-sections-store/state";

export function SidebarSectionProjectHeader({
  section,
  projectViewKey,
  displayName,
  iconDataUri,
  folded,
  foldedIndicator,
  onToggleProjectFold,
  testID,
}: {
  section: FoldableSidebarSection;
  projectViewKey: string;
  displayName: string;
  iconDataUri: string | null;
  folded: boolean;
  /** What a folded header shows; null while expanded. */
  foldedIndicator: FoldedHeaderIndicator | null;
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
          statusBucket={foldedIndicator?.kind === "badge" ? foldedIndicator.bucket : null}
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
      {foldedIndicator?.kind === "idle" ? (
        <SidebarFoldedIdleDot
          activityAt={foldedIndicator.activityAt}
          testID={`sidebar-section-project-idle-${projectViewKey}`}
        />
      ) : null}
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
