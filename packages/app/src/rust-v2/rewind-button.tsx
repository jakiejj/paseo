// Rewind on the Rust daemon (`agent.rewind {id, rev}`, in place: see ./rewind.ts). Sits beside the
// TypeScript daemon's RewindMenu in the user message's trailing row; that menu stays hidden on Rust
// hosts (no rewind capability flags).

import Undo2 from "lucide-react-native/icons/undo-2";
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
import type { TopicSource } from "@/subscriptions/source";
import { useRustRewind } from "./rewind";
import { RewindUndoToast, useRewindUndo } from "./rewind-undo";
import { toRustCallError, useRustSource } from "./source";

const REWIND_UNDO_WINDOW_MS = 8000;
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
  const undo = useRewindUndo(serverId, agentId);
  const rewind = useRustRewind({
    source,
    agentId,
    messageId,
    noRewindPointMessage: t("rustV2.agent.rewind.empty"),
  });
  const handleOpenChange = useCallback(
    (next: boolean) => {
      if (!next && rewind.isPending) return;
      setOpen(next);
    },
    [rewind.isPending],
  );
  const handleSelect = useCallback(
    () =>
      rewind.mutate(undefined, {
        onSuccess: () => {
          setOpen(false);
          toast.show(<RewindUndoToast onUndo={undo} />, {
            layout: "action",
            durationMs: REWIND_UNDO_WINDOW_MS,
            testID: "rust-rewind-toast",
          });
        },
        onError: (error) => {
          setOpen(false);
          toast.error(t("rustV2.agent.rewind.failed", { message: toRustCallError(error).message }));
        },
      }),
    [rewind, t, toast, undo],
  );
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
