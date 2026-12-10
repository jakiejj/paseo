import { useCallback, useMemo } from "react";
import { useTranslation } from "react-i18next";
import { View, type StyleProp, type ViewStyle } from "react-native";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import ArrowUp from "lucide-react-native/icons/arrow-up";
import PanelLeft from "lucide-react-native/icons/panel-left";
import { usePathname } from "expo-router";
import { WINDOW_NO_DRAG_DATASET } from "@/components/desktop/titlebar-drag-region";
import { HeaderToggleButton, headerIconSlotStyle } from "./header-toggle-button";
import { selectIsAgentListOpen, usePanelStore } from "@/stores/panel-store";
import { useIsCompactFormFactor } from "@/constants/layout";
import { getShortcutOs } from "@/utils/shortcut-platform";
import { useHasWindowChromeObstruction, useOwnsWindowChromeCorner } from "@/utils/desktop-window";
import { useEffectiveOverlay, useLeadingPresentation } from "@/shell-layout/provider";
import {
  extraMutedIconColorMapping,
  iconButtonChromeGlyphSize,
  mutedIconColorMapping,
} from "@/components/ui/icon-button-chrome";
import {
  NavigationHistoryButtons,
  NavigationHistoryButtonsPlaceholder,
} from "@/navigation/history/navigation-history-buttons";
import { isSettingsPathname } from "@/navigation/history/model";
import { exitSettingsNow } from "@/navigation/history/runtime";
import { useShortcutKeys } from "@/keyboard";
import type { ShortcutKey } from "@/utils/format-shortcut";

const ThemedPanelLeft = withUnistyles(PanelLeft);
const ThemedArrowUp = withUnistyles(ArrowUp);

const NO_SHORTCUT_KEYS: ShortcutKey[] = [];

interface SidebarMenuToggleProps {
  style?: StyleProp<ViewStyle>;
  tooltipSide?: "left" | "right" | "top" | "bottom";
  testID?: string;
  nativeID?: string;
}

const MOBILE_MENU_LINE_WIDTH = 16;
const MOBILE_MENU_LINE_SHORT_WIDTH = 8;
const MOBILE_MENU_LINE_HEIGHT = 1.5;

function MobileMenuIcon({ extraMuted }: { extraMuted: boolean }) {
  const color = extraMuted ? styles.mobileMenuLineExtraMuted : styles.mobileMenuLineMuted;
  const lineStyle = useMemo(() => [styles.mobileMenuLine, color], [color]);
  const shortLineStyle = useMemo(
    () => [styles.mobileMenuLine, styles.mobileMenuLineShort, color],
    [color],
  );
  return (
    <View style={styles.mobileMenuIcon} pointerEvents="none">
      <View style={lineStyle} />
      <View style={lineStyle} />
      <View style={shortLineStyle} />
    </View>
  );
}

function SidebarMenuToggleButton({
  isMobile,
  extraMutedIdleIcon = false,
  resolvedStyle,
  tooltipSide = "right",
  testID = "menu-button",
  nativeID = "menu-button",
  dataSet,
}: Omit<SidebarMenuToggleProps, "style"> & {
  isMobile: boolean;
  extraMutedIdleIcon?: boolean;
  resolvedStyle: StyleProp<ViewStyle>;
  dataSet?: Record<string, string>;
}) {
  const { t } = useTranslation();
  const isOpen = usePanelStore((state) => selectIsAgentListOpen(state, { isCompact: isMobile }));
  const toggleAgentListForLayout = usePanelStore((state) => state.toggleAgentListForLayout);
  const toggleShortcutKeys = useMemo(
    () => (getShortcutOs() === "mac" ? ["mod", "B"] : ["mod", "."]),
    [],
  );

  const handlePress = useCallback(() => {
    toggleAgentListForLayout({ isCompact: isMobile });
  }, [toggleAgentListForLayout, isMobile]);

  const accessibilityState = useMemo(() => ({ expanded: isOpen }), [isOpen]);

  return (
    <HeaderToggleButton
      onPress={handlePress}
      tooltipLabel={t("shell.menu.toggleSidebar")}
      tooltipKeys={toggleShortcutKeys}
      tooltipSide={tooltipSide}
      testID={testID}
      nativeID={nativeID}
      dataSet={dataSet}
      style={resolvedStyle}
      accessible
      accessibilityRole="button"
      accessibilityLabel={isOpen ? t("shell.menu.close") : t("shell.menu.open")}
      accessibilityState={accessibilityState}
    >
      {isMobile ? (
        <MobileMenuIcon extraMuted={extraMutedIdleIcon} />
      ) : (
        <ThemedPanelLeft
          size={iconButtonChromeGlyphSize("large")}
          uniProps={extraMutedIdleIcon ? extraMutedIconColorMapping : mutedIconColorMapping}
        />
      )}
    </HeaderToggleButton>
  );
}

/**
 * Up arrow that leaves Settings for the place before it. Wide layouts only; compact keeps
 * its own Back. It sits where the sidebar toggle sits on other screens.
 */
export function ExitSettingsButton({
  extraMutedIdleIcon = false,
  style,
  tooltipSide = "right",
}: {
  extraMutedIdleIcon?: boolean;
  style?: StyleProp<ViewStyle>;
  tooltipSide?: SidebarMenuToggleProps["tooltipSide"];
}) {
  const { t } = useTranslation();
  const exitKeys = useShortcutKeys("paseo/settings.toggle")?.[0] ?? NO_SHORTCUT_KEYS;
  const label = t("shell.navigation.exitSettings");
  return (
    <HeaderToggleButton
      onPress={exitSettingsNow}
      tooltipLabel={label}
      tooltipKeys={exitKeys}
      tooltipSide={tooltipSide}
      testID="exit-settings-button"
      nativeID="exit-settings-button"
      style={style}
      accessible
      accessibilityRole="button"
      accessibilityLabel={label}
    >
      <ThemedArrowUp
        size={iconButtonChromeGlyphSize("large")}
        strokeWidth={1.5}
        uniProps={extraMutedIdleIcon ? extraMutedIconColorMapping : mutedIconColorMapping}
      />
    </HeaderToggleButton>
  );
}

export function SidebarMenuToggle({ style, ...props }: SidebarMenuToggleProps = {}) {
  const isMobile = useIsCompactFormFactor();
  const ownsTopLeft = useOwnsWindowChromeCorner("top-left");
  const hasTopLeftWindowControls = useHasWindowChromeObstruction("top-left");
  const leftSidebarPresentation = useLeadingPresentation();
  const isOverlayOpen = useEffectiveOverlay() === "leading";
  const resolvedStyle = useMemo(
    () => [isMobile ? styles.leadingToggleCompact : styles.leadingToggleWide, style],
    [isMobile, style],
  );
  const placeholderStyle = useMemo(
    () => [headerIconSlotStyle.slot, resolvedStyle],
    [resolvedStyle],
  );

  if (!isMobile && !ownsTopLeft) {
    return null;
  }

  if (isMobile) {
    return <SidebarMenuToggleButton {...props} isMobile resolvedStyle={resolvedStyle} />;
  }

  // Without left window controls, the sidebar's own top bar owns the toggle while docked or open.
  if (!isMobile && !hasTopLeftWindowControls && leftSidebarPresentation === "dock") {
    return null;
  }

  if (
    !isMobile &&
    (hasTopLeftWindowControls || (leftSidebarPresentation === "overlay" && isOverlayOpen))
  ) {
    return (
      <View pointerEvents="none" style={styles.desktopRow}>
        <View style={placeholderStyle}>
          <View style={styles.desktopMenuIconSpace} />
        </View>
        <NavigationHistoryButtonsPlaceholder />
      </View>
    );
  }

  return (
    <View style={styles.desktopRow}>
      <SidebarMenuToggleButton {...props} isMobile={false} resolvedStyle={resolvedStyle} />
      <NavigationHistoryButtons tooltipSide={props.tooltipSide ?? "right"} />
    </View>
  );
}

export function WindowSidebarMenuToggle({ style, ...props }: SidebarMenuToggleProps = {}) {
  const inSettings = isSettingsPathname(usePathname());
  const resolvedStyle = useMemo(() => [styles.leadingToggleWide, style], [style]);
  return (
    // The row sits outside a drag container, so its controls reserve their own no-drag area.
    <View style={styles.desktopRow} dataSet={WINDOW_NO_DRAG_DATASET}>
      {inSettings ? (
        <ExitSettingsButton
          extraMutedIdleIcon
          style={resolvedStyle}
          tooltipSide={props.tooltipSide}
        />
      ) : (
        <SidebarMenuToggleButton
          {...props}
          isMobile={false}
          extraMutedIdleIcon
          dataSet={WINDOW_NO_DRAG_DATASET}
          resolvedStyle={resolvedStyle}
        />
      )}
      <NavigationHistoryButtons tooltipSide={props.tooltipSide ?? "right"} extraMutedIcons />
    </View>
  );
}

const styles = StyleSheet.create((theme) => ({
  leadingToggleCompact: {
    marginLeft: 0,
  },
  leadingToggleWide: {
    marginLeft: -theme.spacing[2],
  },
  desktopRow: {
    flexDirection: "row",
    alignItems: "center",
  },
  mobileMenuIcon: {
    width: MOBILE_MENU_LINE_WIDTH,
    height: 12,
    justifyContent: "space-between",
    alignItems: "flex-start",
  },
  desktopMenuIconSpace: {
    width: theme.iconSize.md,
    height: theme.iconSize.md,
  },
  mobileMenuLine: {
    width: MOBILE_MENU_LINE_WIDTH,
    height: MOBILE_MENU_LINE_HEIGHT,
    borderRadius: theme.borderRadius.full,
  },
  mobileMenuLineMuted: {
    backgroundColor: theme.colors.foregroundMuted,
  },
  mobileMenuLineExtraMuted: {
    backgroundColor: theme.colors.foregroundExtraMuted,
  },
  mobileMenuLineShort: {
    width: MOBILE_MENU_LINE_SHORT_WIDTH,
  },
}));
