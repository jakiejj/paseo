// An agent's side chats (`/btw`) on the side of its conversation. One panel per agent: it holds
// every side chat that agent has open, and the cards keep their state while the panel is open.

import MessageCircle from "lucide-react-native/icons/message-circle";
import { useTranslation } from "react-i18next";
import { View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { usePaneContext } from "@/panels/pane-context";
import { definePanel, type PanelDescriptor } from "@/panels/panel-registry";
import { RustDaemonSideChat } from "@/rust-v2/side-chat";
import type { WorkspaceTabTarget } from "@/workspace-tabs/model";

function useSideChatDescriptor(): PanelDescriptor {
  const { t } = useTranslation();
  const label = t("rustV2.sideChat.title");
  return {
    label,
    subtitle: label,
    tooltip: label,
    titleState: "ready",
    icon: MessageCircle,
    statusBucket: null,
  };
}

export function SideChatPanel() {
  const { target } = usePaneContext();
  if (target.kind !== "side_chat") return null;
  return (
    <View style={styles.panel} testID="side-chat-panel">
      <RustDaemonSideChat serverId={target.serverId} agentId={target.agentId} />
    </View>
  );
}

/** The side chat target an agent's panel opens with. */
export function sideChatTarget(serverId: string, agentId: string): WorkspaceTabTarget {
  return { kind: "side_chat", serverId, agentId };
}

export const sideChatPanelRegistration = definePanel("side_chat", {
  component: SideChatPanel,
  useDescriptor: useSideChatDescriptor,
});

const styles = StyleSheet.create(() => ({
  panel: {
    flex: 1,
  },
}));
