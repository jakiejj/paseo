// Rewind on the Rust daemon (`agent.rewind {id, rev}`): a new agent continues from before this user
// message and the current one is archived. Sits beside the TypeScript daemon's RewindMenu in the
// user message's trailing row; that menu stays hidden on Rust hosts (no rewind capability flags).

import { useMutation } from "@tanstack/react-query";
import { Undo2 } from "lucide-react-native";
import { memo, useCallback, useState } from "react";
import { useTranslation } from "react-i18next";
import { Text, View } from "react-native";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { mutedIconColorMapping } from "@/components/ui/icon-button-chrome";
import { useToast } from "@/contexts/toast-context";
import { navigateToWorkspace } from "@/stores/navigation-active-workspace-store";
import type { TopicSource } from "@/subscriptions/source";
import { rewindPoints } from "./model";
import { callRust, toRustCallError, useRustSource } from "./source";
import { agentSchema, timelinePageSchema } from "./wire";

const RewindIcon = withUnistyles(Undo2, mutedIconColorMapping);
const MenuIcon = withUnistyles(Undo2, (theme) => ({ color: theme.colors.foreground }));
const REWIND_MENU_ICON = <MenuIcon size={16} />;

interface RustRewindButtonProps {
  serverId?: string;
  agentId?: string;
  messageId?: string;
}

export const RustRewindButton = memo(function RustRewindButton({
  serverId,
  agentId,
  messageId,
}: RustRewindButtonProps) {
  const source = useRustSource(serverId);
  if (!source || !serverId || !agentId || !messageId) return null;
  return <RewindMenu serverId={serverId} agentId={agentId} messageId={messageId} source={source} />;
});

function RewindMenu({
  serverId,
  agentId,
  messageId,
  source,
}: Required<RustRewindButtonProps> & { source: TopicSource }) {
  const { t } = useTranslation();
  const toast = useToast();
  const [open, setOpen] = useState(false);
  const rewind = useMutation({
    mutationFn: async () => {
      const page = await callRust(
        source,
        "agent.timeline.page",
        { id: agentId, limit: 500 },
        timelinePageSchema,
      );
      const point = rewindPoints(page.items).find((entry) => entry.itemId === messageId);
      if (!point) throw new Error(t("rustV2.agent.rewind.empty"));
      return callRust(source, "agent.rewind", { id: agentId, rev: point.rev }, agentSchema);
    },
    onSuccess: (created) => {
      setOpen(false);
      navigateToWorkspace({
        serverId,
        workspaceId: created.workspace_id,
        target: { kind: "agent", agentId: created.id },
      });
    },
    onError: (error) => {
      setOpen(false);
      toast.error(t("rustV2.agent.rewind.failed", { message: toRustCallError(error).message }));
    },
  });
  const handleOpenChange = useCallback(
    (next: boolean) => {
      if (!next && rewind.isPending) return;
      setOpen(next);
    },
    [rewind.isPending],
  );
  const handleSelect = useCallback(() => rewind.mutate(), [rewind]);
  return (
    <DropdownMenu open={open} onOpenChange={handleOpenChange}>
      <View style={styles.triggerSlot} collapsable={false}>
        <DropdownMenuTrigger
          accessibilityLabel={t("rustV2.agent.menu.rewind")}
          accessibilityRole="button"
          disabled={rewind.isPending}
          style={styles.trigger}
          testID="rust-rewind-trigger"
        >
          <RewindIcon size={16} />
        </DropdownMenuTrigger>
      </View>
      <DropdownMenuContent align="end" minWidth={240} side="bottom" testID="rust-rewind-content">
        <View style={styles.warningHeader}>
          <Text style={styles.warningText}>{t("rustV2.agent.rewind.description")}</Text>
        </View>
        <DropdownMenuSeparator />
        <DropdownMenuItem
          closeOnSelect={false}
          leading={REWIND_MENU_ICON}
          onSelect={handleSelect}
          status={rewind.isPending ? "pending" : undefined}
          testID="rust-rewind-confirm"
        >
          {t("rustV2.agent.rewind.action")}
        </DropdownMenuItem>
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

const styles = StyleSheet.create((theme) => ({
  trigger: {
    padding: theme.spacing[1],
    alignItems: "center",
    justifyContent: "center",
    backgroundColor: "transparent",
  },
  triggerSlot: {
    alignSelf: "center",
  },
  warningHeader: {
    maxWidth: 280,
    paddingHorizontal: theme.spacing[3],
    paddingVertical: theme.spacing[2],
  },
  warningText: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
}));
