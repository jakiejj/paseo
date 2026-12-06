// Undo after archiving an agent on the Rust daemon: a toast with Undo that calls `agent.unarchive`.
// The daemon answers `conflict` when the agent's workspace is archived or its folder is gone; the
// toast then shows the daemon's message.

import { useCallback } from "react";
import { useTranslation } from "react-i18next";
import { Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { Button } from "@/components/ui/button";
import { useOptionalToast } from "@/contexts/toast-context";
import { isRustDaemonAdapterBuild } from "@/rust-host/adapter-build";
import { useSessionStore } from "@/stores/session-store";
import { getTopicSource, type TopicSource } from "@/subscriptions/source";
import { navigateToAgent } from "@/utils/navigate-to-agent";
import { type RustCallError, toRustCallError } from "./source";
import { agentSchema } from "./wire";

const UNDO_WINDOW_MS = 8000;

/** Call after an archive succeeds; a no-op outside Rust builds or a toast provider. */
export function useRustAgentArchiveUndo(): (input: { serverId: string; agentId: string }) => void {
  const { t } = useTranslation();
  const toast = useOptionalToast();
  return useCallback(
    ({ serverId, agentId }) => {
      if (!isRustDaemonAdapterBuild || !toast) return;
      const client = useSessionStore.getState().sessions[serverId]?.client ?? null;
      const source = client ? getTopicSource(client) : null;
      if (!source) return;
      const undo = new AgentArchiveUndo({
        agentId,
        source,
        // Archiving closed the agent's tab and dropped it from the session store, so the store no
        // longer knows its workspace: open the tab there by id, pinned, so it survives until the
        // agents topic brings the agent back.
        onRestored: (workspaceId) =>
          navigateToAgent({ serverId, agentId, workspaceId, pin: workspaceId !== null }),
        onFailure: (failure) =>
          toast.error(
            failure.code === "conflict"
              ? failure.message
              : t("rustV2.archive.undoFailed", { message: failure.message }),
          ),
      });
      undo.dismiss = toast.show(<AgentArchivedToast onUndo={undo.undo} />, {
        layout: "action",
        durationMs: UNDO_WINDOW_MS,
        testID: "rust-agent-archived-toast",
      });
    },
    [t, toast],
  );
}

export class AgentArchiveUndo {
  dismiss: () => void = () => {};

  constructor(
    private readonly input: {
      agentId: string;
      source: Pick<TopicSource, "call">;
      /** The agent's workspace from the `agent.unarchive` reply; null when the reply lacks it. */
      onRestored: (workspaceId: string | null) => void;
      onFailure: (failure: RustCallError) => void;
    },
  ) {}

  undo = (): void => {
    void this.restore();
  };

  restore = async (): Promise<void> => {
    this.dismiss();
    let agent: unknown;
    try {
      agent = await this.input.source.call("agent.unarchive", { id: this.input.agentId });
    } catch (error) {
      this.input.onFailure(toRustCallError(error));
      return;
    }
    const parsed = agentSchema.safeParse(agent);
    this.input.onRestored(parsed.success ? parsed.data.workspace_id : null);
  };
}

function AgentArchivedToast({ onUndo }: { onUndo: () => void }) {
  const { t } = useTranslation();
  return (
    <View style={styles.row}>
      <Text style={styles.message}>{t("rustV2.archive.agentArchived")}</Text>
      <Button size="sm" onPress={onUndo} testID="rust-agent-archived-toast-undo">
        {t("rustV2.archive.undo")}
      </Button>
    </View>
  );
}

const styles = StyleSheet.create((theme) => ({
  row: {
    flexDirection: "row",
    flexWrap: "wrap",
    alignItems: "center",
    gap: theme.spacing[3],
  },
  message: {
    flexShrink: 1,
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
  },
}));
