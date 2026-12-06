// A section header's menu for folding its projects. Fold acts on the projects this section shows;
// Unfold restores every project in it. The Command Center and the keyboard act on every section.

import { useCallback } from "react";
import { useTranslation } from "react-i18next";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import { ChevronsDownUp } from "lucide-react-native";
import { isWeb } from "@/constants/platform";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
  useDropdownMenuOpen,
} from "@/components/ui/dropdown-menu";
import { densityIconProps } from "@/styles/density";
import type { Theme } from "@/styles/theme";
import { useSidebarCollapsedSectionsStore } from "@/stores/sidebar-collapsed-sections-store";
import type { CollapsedProjectsState } from "@/stores/sidebar-collapsed-sections-store/state";
import type { SidebarFoldSection } from "@/stores/sidebar-collapsed-sections-store/state";
import {
  foldSidebarSectionProjects,
  hasExpandedSidebarProjects,
  hasFoldedSidebarProjects,
  unfoldSidebarSectionProjects,
} from "./sidebar-fold-all";

function expandedSetOf(state: CollapsedProjectsState, section: SidebarFoldSection) {
  if (section === "projects") return state.expandedProjectKeys;
  return section === "favorites"
    ? state.expandedFavoriteProjectKeys
    : state.expandedRecentProjectKeys;
}

const ThemedChevronsDownUp = withUnistyles(ChevronsDownUp);
const triggerIconProps = densityIconProps("sm", (theme: Theme) => ({
  color: theme.colors.foregroundMuted,
}));

export function SidebarFoldMenu({
  section,
  testID,
}: {
  section: SidebarFoldSection;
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
      <SidebarFoldMenuItems section={section} testID={testID} />
    </DropdownMenu>
  );
}

// Inside the menu so the enabled states are read when it opens. The project list registers its
// fold targets after the header first renders, so a read at trigger render sees no projects and
// greys out both items until an expansion changes.
function SidebarFoldMenuItems({
  section,
  testID,
}: {
  section: SidebarFoldSection;
  testID: string;
}) {
  const { t } = useTranslation();
  useDropdownMenuOpen();
  useSidebarCollapsedSectionsStore((state) => expandedSetOf(state, section));
  const anyFolded = hasFoldedSidebarProjects(section);
  const canFold = hasExpandedSidebarProjects(section);
  const onFold = useCallback(() => foldSidebarSectionProjects(section), [section]);
  const onUnfold = useCallback(() => unfoldSidebarSectionProjects(section), [section]);

  return (
    <DropdownMenuContent align="end" width={220}>
      <DropdownMenuItem disabled={!canFold} onSelect={onFold} testID={`${testID}-fold`}>
        {t("rustV2.workspaceList.foldAllProjects")}
      </DropdownMenuItem>
      <DropdownMenuItem disabled={!anyFolded} onSelect={onUnfold} testID={`${testID}-unfold`}>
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

/** The Workspaces header's fold menu. */
export function SidebarWorkspacesFoldMenu() {
  return <SidebarFoldMenu section="projects" testID="sidebar-projects-fold-menu" />;
}
