// The muted dot a folded header shows when its latest workspace is idle. Rows draw the same dot
// for an idle workspace; the time it was last active is the label, since the dot itself says
// nothing.

import { useTranslation } from "react-i18next";
import { View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { HostConnectionDot } from "@/components/host-status-dot";
import { getStatusBucketLabel } from "@/hooks/sidebar-status-view-model";
import { formatTimeAgo } from "@/utils/time";
import type { Theme } from "@/styles/theme";

export function SidebarFoldedIdleDot({
  activityAt,
  testID,
}: {
  activityAt: Date | null;
  testID: string;
}) {
  const { t } = useTranslation();
  const idle = getStatusBucketLabel("done", t);
  const label = activityAt ? `${idle}, ${formatTimeAgo(activityAt)}` : idle;
  return (
    <View style={styles.slot} accessible accessibilityLabel={label} testID={testID}>
      <View style={styles.dot} />
    </View>
  );
}

/** A folded header whose latest workspace's host is not online: that host's dot, in place of the idle dot. */
export function SidebarFoldedHostDot({
  status,
  testID,
}: {
  status: "connecting" | "offline";
  testID: string;
}) {
  const { t } = useTranslation();
  const label = t(`common.connectionStatus.${status}`);
  return (
    <View style={styles.slot} accessible accessibilityLabel={label} testID={testID}>
      <HostConnectionDot status={status} />
    </View>
  );
}

const styles = StyleSheet.create((theme: Theme) => ({
  slot: {
    width: 18,
    height: 20,
    alignItems: "center",
    justifyContent: "center",
    flexShrink: 0,
  },
  // The row's idle dot (`workspace-status-indicator-done`): muted, so it holds the slot without
  // reporting activity.
  dot: {
    width: 6,
    height: 6,
    borderRadius: 3,
    backgroundColor: theme.colors.foregroundMuted,
    opacity: 0.5,
  },
}));
