// The fold menus: a section header's covers that section's project rows, the Workspaces header's
// covers every section. Each item is enabled while it has a row to change (sidebar-fold-all.ts).

import { useCallback } from "react";
import { useTranslation } from "react-i18next";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import ChevronsDownUp from "lucide-react-native/icons/chevrons-down-up";
import { isWeb } from "@/constants/platform";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { densityIconProps } from "@/styles/density";
import type { Theme } from "@/styles/theme";
import type { SidebarFoldSection } from "@/stores/sidebar-collapsed-sections-store/state";
import {
  ALL_SIDEBAR_FOLD_SECTIONS,
  setSidebarRowsFolded,
  useSidebarFoldAvailability,
} from "./sidebar-fold-all";

// One stable array per scope, so the menus' store selectors keep their identity.
const SECTION_SCOPE: Record<SidebarFoldSection, readonly SidebarFoldSection[]> = {
  favorites: ["favorites"],
  recent: ["recent"],
  fromAgents: ["fromAgents"],
  projects: ["projects"],
};

const ThemedChevronsDownUp = withUnistyles(ChevronsDownUp);
const triggerIconProps = densityIconProps("sm", (theme: Theme) => ({
  color: theme.colors.foregroundMuted,
}));

/** A section header's fold menu. */
export function SidebarFoldMenu({
  section,
  testID,
}: {
  section: SidebarFoldSection;
  testID: string;
}) {
  return <FoldMenu sections={SECTION_SCOPE[section]} testID={testID} />;
}

/** The Workspaces header's fold menu, over every section. */
export function SidebarWorkspacesFoldMenu() {
  return <FoldMenu sections={ALL_SIDEBAR_FOLD_SECTIONS} testID="sidebar-projects-fold-menu" />;
}

function FoldMenu({
  sections,
  testID,
}: {
  sections: readonly SidebarFoldSection[];
  testID: string;
}) {
  const { t } = useTranslation();

  return (
    <DropdownMenu>
      <DropdownMenuTrigger
        hitSlop={8}
        style={styles.trigger}
        accessibilityRole={isWeb ? undefined : "button"}
        accessibilityLabel={t("rustV2.workspaceList.foldMenu")}
        testID={testID}
      >
        <ThemedChevronsDownUp size={14} uniProps={triggerIconProps} />
      </DropdownMenuTrigger>
      <FoldMenuItems sections={sections} testID={testID} />
    </DropdownMenu>
  );
}

// Inside the menu, so the enabled states are read from live state while it is open.
function FoldMenuItems({
  sections,
  testID,
}: {
  sections: readonly SidebarFoldSection[];
  testID: string;
}) {
  const { t } = useTranslation();
  const { canFold, canUnfold } = useSidebarFoldAvailability(sections);
  const onFold = useCallback(() => setSidebarRowsFolded(sections, true), [sections]);
  const onUnfold = useCallback(() => setSidebarRowsFolded(sections, false), [sections]);

  return (
    <DropdownMenuContent align="end" width={220}>
      <DropdownMenuItem disabled={!canFold} onSelect={onFold} testID={`${testID}-fold`}>
        {t("rustV2.workspaceList.foldAllProjects")}
      </DropdownMenuItem>
      <DropdownMenuItem disabled={!canUnfold} onSelect={onUnfold} testID={`${testID}-unfold`}>
        {t("rustV2.workspaceList.unfoldAllProjects")}
      </DropdownMenuItem>
    </DropdownMenuContent>
  );
}

const styles = StyleSheet.create((theme: Theme) => ({
  trigger: {
    width: 18,
    height: 18,
    alignItems: "center",
    justifyContent: "center",
    borderRadius: theme.borderRadius.sm,
  },
}));
