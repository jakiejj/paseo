import type { ReactElement } from "react";
import { Text, View } from "react-native";
import { useTranslation } from "react-i18next";
import { SettingsSection } from "@/components/settings/headings/settings-section";
import { SegmentedControl } from "@/components/ui/segmented-control";
import { isRustDaemonAdapterBuild } from "@/rust-host/adapter-build";
import { type RecentWindow } from "@/rust-v2/workspace-fold";
import { useSidebarViewStore } from "@/stores/sidebar-view-store";
import { settingsStyles } from "@/styles/settings";

/** Settings > Sidebar: how long an idle workspace stays unfolded in its project. */
export function RecentWindowSection(): ReactElement | null {
  const { t } = useTranslation();
  const recentWindow = useSidebarViewStore((state) => state.recentWindow);
  const setRecentWindow = useSidebarViewStore((state) => state.setRecentWindow);
  if (!isRustDaemonAdapterBuild) return null;
  const options: { value: RecentWindow; label: string }[] = [
    { value: "24h", label: t("rustV2.workspaceList.recent24h") },
    { value: "3d", label: t("rustV2.workspaceList.recent3d") },
    { value: "7d", label: t("rustV2.workspaceList.recent7d") },
    { value: "always", label: t("rustV2.workspaceList.recentAlways") },
  ];
  return (
    <SettingsSection title={t("rustV2.workspaceList.recentTitle")} testID="sidebar-recent-window">
      <View style={settingsStyles.card}>
        <View style={settingsStyles.row}>
          <View style={settingsStyles.rowContent}>
            <Text style={settingsStyles.rowHint}>
              {t("rustV2.workspaceList.recentDescription")}
            </Text>
          </View>
          <SegmentedControl<RecentWindow>
            testID="sidebar-recent-window-options"
            value={recentWindow}
            onValueChange={setRecentWindow}
            options={options}
          />
        </View>
      </View>
    </SettingsSection>
  );
}
