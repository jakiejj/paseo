import { useTranslation } from "react-i18next";
import { View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import {
  type HostRuntimeConnectionStatus,
  useHostRuntimeConnectionStatus,
} from "@/runtime/host-runtime";

// Host state has its own marks, not the agent status colours: yellow is "needs input" on a row, so
// a host that is connecting must not look like one. Connecting is a hollow ring; offline is a
// muted dot with a slash. The same marks show on rows, folded headers and Settings.

export const HOST_STATUS_DOT_SIZE = 8;

export type HostStateName = "connecting" | "offline";

export function hostStateVisual(
  state: HostRuntimeConnectionStatus | HostStateName,
): "dot" | "ring" | "slashed" {
  if (state === "connecting") return "ring";
  if (state === "online") return "dot";
  return "slashed";
}

/** What a screen reader hears for a host's state, e.g. "m1pro offline". */
export function hostStateLabel(hostName: string, state: HostStateName): string {
  return `${hostName} ${state}`;
}

/** A host state mark for rows and folded headers: the ring or the slashed dot, named for the host. */
export function HostConnectionDot({
  status,
  hostName,
  testID,
}: {
  status: HostStateName;
  /** The host's name for the label; without it the label is the state alone. */
  hostName?: string | null;
  testID?: string;
}) {
  const { t } = useTranslation();
  const visual = hostStateVisual(status);
  const label = hostName
    ? hostStateLabel(hostName, status)
    : t(`common.connectionStatus.${status}`);
  return (
    <View accessible accessibilityLabel={label} testID={testID} style={styles.mark}>
      {visual === "ring" ? <View style={styles.ring} /> : <View style={styles.offlineDot} />}
      {visual === "slashed" ? <View style={styles.slash} /> : null}
    </View>
  );
}

/** Settings and pickers: the host's live state in its own mark. Online is the one filled dot. */
export function HostStatusDot({ serverId, hostName }: { serverId: string; hostName?: string }) {
  const status = useHostRuntimeConnectionStatus(serverId);
  const name = hostName ?? serverId;
  // oxlint-disable-next-line paseo/no-connection-gated-render -- The mark is the connection state.
  if (status === "online") {
    return (
      <View
        accessible
        accessibilityLabel={`${name} online`}
        style={[styles.mark, styles.onlineDot]}
      />
    );
  }
  return (
    <HostConnectionDot
      status={status === "connecting" ? "connecting" : "offline"}
      hostName={name}
    />
  );
}

const styles = StyleSheet.create((theme) => ({
  mark: {
    width: HOST_STATUS_DOT_SIZE + 2,
    height: HOST_STATUS_DOT_SIZE + 2,
    alignItems: "center",
    justifyContent: "center",
  },
  ring: {
    width: HOST_STATUS_DOT_SIZE,
    height: HOST_STATUS_DOT_SIZE,
    borderRadius: theme.borderRadius.full,
    borderWidth: 1.5,
    borderColor: theme.colors.foregroundMuted,
    backgroundColor: "transparent",
  },
  offlineDot: {
    width: HOST_STATUS_DOT_SIZE,
    height: HOST_STATUS_DOT_SIZE,
    borderRadius: theme.borderRadius.full,
    backgroundColor: theme.colors.foregroundMuted,
    opacity: 0.5,
  },
  slash: {
    position: "absolute",
    width: HOST_STATUS_DOT_SIZE + 4,
    height: 1.5,
    backgroundColor: theme.colors.foregroundMuted,
    transform: [{ rotate: "-45deg" }],
  },
  onlineDot: {
    width: HOST_STATUS_DOT_SIZE,
    height: HOST_STATUS_DOT_SIZE,
    borderRadius: theme.borderRadius.full,
    backgroundColor: theme.colors.statusSuccess,
  },
}));
