// The kebab every jj row shares (stack rows, working-copy files, History): revealed on hover on web
// and always shown on native and compact layouts, kept rendered while its menu is open so losing
// hover can't strand the menu (docs/hover.md, failure mode 4).

import MoreVertical from "lucide-react-native/icons/ellipsis-vertical";
import { useCallback, useState, type ReactElement, type ReactNode } from "react";
import { View } from "react-native";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { foregroundIconColorMapping, mutedIconColorMapping } from "@/components/ui/icon-color";
import { useIsCompactFormFactor } from "@/constants/layout";
import { isNative } from "@/constants/platform";
import { ICON_SIZE } from "@/styles/theme";

const ThemedKebab = withUnistyles(MoreVertical);

/** Hover for a row's outer plain View: spread `handlers` on it, pass `hovered` to the kebab. */
export function useRowHover(): {
  hovered: boolean;
  handlers: { onPointerEnter: () => void; onPointerLeave: () => void };
} {
  const [hovered, setHovered] = useState(false);
  const onPointerEnter = useCallback(() => setHovered(true), []);
  const onPointerLeave = useCallback(() => setHovered(false), []);
  return { hovered, handlers: { onPointerEnter, onPointerLeave } };
}

function renderKebabIcon({ hovered }: { hovered?: boolean }): ReactElement {
  return (
    <ThemedKebab
      size={ICON_SIZE.sm}
      uniProps={hovered ? foregroundIconColorMapping : mutedIconColorMapping}
    />
  );
}

function kebabTriggerStyle({ hovered = false }: { hovered?: boolean }) {
  return [styles.trigger, hovered && styles.triggerHovered];
}

export function RowKebab({
  rowHovered,
  accessibilityLabel,
  width = 220,
  testID,
  children,
}: {
  rowHovered: boolean;
  accessibilityLabel: string;
  width?: number;
  testID?: string;
  /** `DropdownMenuItem`s. */
  children: ReactNode;
}): ReactElement {
  const isCompact = useIsCompactFormFactor();
  const [open, setOpen] = useState(false);
  const visible = rowHovered || isNative || isCompact || open;
  return (
    <View
      style={[styles.slot, !visible && styles.hidden]}
      pointerEvents={visible ? "auto" : "none"}
    >
      <DropdownMenu open={open} onOpenChange={setOpen}>
        <DropdownMenuTrigger
          hitSlop={8}
          style={kebabTriggerStyle}
          accessibilityRole="button"
          accessibilityLabel={accessibilityLabel}
          testID={testID}
        >
          {renderKebabIcon}
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end" width={width}>
          {children}
        </DropdownMenuContent>
      </DropdownMenu>
    </View>
  );
}

/** The kebab's slot when a row has no actions, so its trailing edge lines up with the rest. */
export function RowKebabPlaceholder(): ReactElement {
  return <View style={styles.slot} />;
}

const styles = StyleSheet.create((theme) => ({
  slot: {
    width: 22,
    height: 22,
    alignItems: "center",
    justifyContent: "center",
  },
  hidden: {
    opacity: 0,
  },
  trigger: {
    padding: 2,
    borderRadius: 4,
  },
  triggerHovered: {
    backgroundColor: theme.colors.surface2,
  },
}));
