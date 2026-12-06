// Undo of a rewind on the Rust daemon (`agent.rewind.undo`): the toast after a rewind and the
// rewind's marker row both offer it. The daemon refuses once a turn has run after the rewind;
// that refusal is what the user sees.

import { useCallback } from "react";
import { useTranslation } from "react-i18next";
import { Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { Button } from "@/components/ui/button";
import { useOptionalToast } from "@/contexts/toast-context";
import { useRustSource } from "./source";
import { toRustCallError } from "./source";
import { undoRustRewind } from "./rewind";

/** The undo action for an agent: runs `agent.rewind.undo` and reports a failure on the toast. */
export function useRewindUndo(serverId: string, agentId: string): () => Promise<void> {
  const { t } = useTranslation();
  const toast = useOptionalToast();
  const source = useRustSource(serverId);
  return useCallback(async () => {
    if (!source) return;
    try {
      await undoRustRewind(source, agentId);
    } catch (error) {
      toast?.error(
        t("rustV2.agent.rewind.undoFailed", { message: toRustCallError(error).message }),
      );
    }
  }, [agentId, source, t, toast]);
}

/** The toast content after a rewind: the message and Undo. */
export function RewindUndoToast({ onUndo }: { onUndo: () => void }) {
  const { t } = useTranslation();
  return (
    <View style={styles.row}>
      <Text style={styles.message}>{t("rustV2.agent.rewind.rewound")}</Text>
      <Button size="sm" onPress={onUndo} testID="rust-rewind-toast-undo">
        {t("rustV2.agent.rewind.undo")}
      </Button>
    </View>
  );
}

/** The rewind's marker row in the chat, with Undo. */
export function RewindMarkerNotice({ serverId, agentId }: { serverId: string; agentId: string }) {
  const { t } = useTranslation();
  const undo = useRewindUndo(serverId, agentId);
  return (
    <View style={styles.row} testID="rust-rewind-marker">
      <Text style={styles.message}>{t("rustV2.agent.rewind.marker")}</Text>
      <Button size="sm" onPress={undo} testID="rust-rewind-marker-undo">
        {t("rustV2.agent.rewind.undo")}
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
