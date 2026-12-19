import type { ReactElement, RefObject } from "react";
import { Text, View } from "react-native";
import type { LucideIcon } from "lucide-react-native";
import { StyleSheet } from "react-native-unistyles";
import { DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { DensityIcon } from "@/components/ui/density-icon";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { density } from "@/styles/density";
import { getStatusDotColor } from "@/utils/status-dot-color";
import { SidebarFooterIconHighlight } from "./sidebar-footer-icon-highlight";

/**
 * A footer icon that opens a menu. Sized and drawn like the footer's other icon buttons; the
 * tooltip stays out of the way while the menu is open.
 */
export function SidebarFooterMenuTrigger({
  icon,
  label,
  menuOpen,
  testID,
  // FORK(host-attention): the needs-input dot on the hosts menu icon.
  attention = false,
  buttonRef,
}: {
  icon: LucideIcon;
  label: string;
  menuOpen: boolean;
  testID: string;
  // FORK(host-attention): marks the icon with the needs-input dot: something behind this menu waits on the user.
  attention?: boolean;
  buttonRef?: RefObject<View | null>;
}): ReactElement {
  return (
    <Tooltip delayDuration={300} enabledOnDesktop={!menuOpen}>
      <TooltipTrigger asChild>
        <View ref={buttonRef} collapsable={false}>
          <DropdownMenuTrigger
            style={styles.trigger}
            testID={testID}
            accessibilityRole="button"
            accessibilityLabel={label}
          >
            {({ hovered, pressed, open }) => (
              <>
                <SidebarFooterIconHighlight visible={pressed || open} />
                <DensityIcon
                  icon={icon}
                  size="md"
                  color={hovered ? "foreground" : "foregroundMuted"}
                />
                {attention ? (
                  <View style={styles.attentionDot} testID={`${testID}-attention`} />
                ) : null}
              </>
            )}
          </DropdownMenuTrigger>
        </View>
      </TooltipTrigger>
      <TooltipContent side="top" align="center" offset={8}>
        <Text style={styles.tooltipText}>{label}</Text>
      </TooltipContent>
    </Tooltip>
  );
}

const styles = StyleSheet.create((theme) => ({
  trigger: {
    width: density.iconButton,
    height: density.iconButton,
    alignItems: "center",
    justifyContent: "center",
    paddingVertical: theme.spacing[1],
    paddingHorizontal: theme.spacing[1],
  },
  attentionDot: {
    position: "absolute",
    top: theme.spacing[1],
    right: theme.spacing[1],
    width: 8,
    height: 8,
    borderRadius: theme.borderRadius.full,
    borderWidth: 1.5,
    borderColor: theme.colors.surfaceSidebar,
    backgroundColor: getStatusDotColor({ theme, bucket: "needs_input" }) ?? undefined,
  },
  tooltipText: {
    fontSize: theme.fontSize.base,
    color: theme.colors.popoverForeground,
  },
}));
