// FORK(chat-width, side-chat): the chat width toggle and the RS side chat toggle.
import { useCallback } from "react";
import { isWeb } from "@/constants/platform";
import { useIsCompactFormFactor } from "@/constants/layout";
import { resolveContentMaxWidth, useSettings } from "@/hooks/use-settings";
import { chatWidth, toggleChatWidth } from "@/chat-rail/width";
import type { PaneHost } from "@/panels/panel-manifest";
import { useRustSideChat } from "@/rust-v2/side-chat";
import type { WorkspaceTabDescriptor } from "@/screens/workspace/workspace-tabs-types";
import { useWorkspaceLayoutStore } from "@/stores/workspace-layout-store";
import type { WorkspaceRef } from "@/workspace/ref";

export function useChatPaneControls({
  tabs,
  activeTabId,
  host,
  workspace,
}: {
  tabs: readonly WorkspaceTabDescriptor[];
  activeTabId: string | null;
  host: PaneHost;
  workspace: WorkspaceRef;
}) {
  const isCompact = useIsCompactFormFactor();
  const activeChat = tabs.find((tab) => tab.tabId === activeTabId);
  const agentId = activeChat?.target.kind === "agent" ? activeChat.target.agentId : null;
  const preferredWidth = useSettings(resolveContentMaxWidth);
  const showChatWidthToggle = isWeb && !isCompact && host === "main" && Boolean(agentId);
  const chatWidthFill = chatWidth(activeChat?.state, preferredWidth) === undefined;
  const onToggleChatWidth = useCallback(() => {
    if (activeChat?.target.kind !== "agent") return;
    useWorkspaceLayoutStore
      .getState()
      .setTabState(
        workspace.key,
        activeChat.tabId,
        toggleChatWidth(activeChat.state, preferredWidth),
      );
  }, [activeChat, workspace, preferredWidth]);
  const sideChat = useRustSideChat(workspace.serverId, agentId, workspace.workspaceId);
  const showSideChatToggle = !isCompact && host === "main" && sideChat.available;
  return {
    showChatWidthToggle,
    chatWidthFill,
    onToggleChatWidth,
    onToggleSideChat: showSideChatToggle ? sideChat.toggle : undefined,
  };
}
