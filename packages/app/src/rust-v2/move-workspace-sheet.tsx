// Move a workspace to another host in the cluster (`workspace.move`, V8). The target reports
// progress on its `clone` topic under the `clone_id` we pick, so the sheet subscribes on the target
// before calling. Agents stay on the source host unless "Hand off agents" is on (`agents: "handoff"`,
// V3 W10): then each is handed off to the moved workspace, and a running one makes the move fail.

import { useMutation } from "@tanstack/react-query";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { AdaptiveModalSheet } from "@/components/adaptive-modal-sheet";
import { SettingsSwitch } from "@/components/settings";
import { Button } from "@/components/ui/button";
import { MutedSpinner } from "./spinner";
import {
  SelectField,
  type SelectFieldDisplay,
  type SelectFieldOption,
} from "@/components/ui/select-field";
import { useToast } from "@/contexts/toast-context";
import { navigateToWorkspace } from "@/stores/navigation-active-workspace-store";
import { subscriptionHostKey } from "@/subscriptions/host-key";
import type { TopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";
import { useClusterHosts, useCloneProgress } from "./hooks";
import { cloneFraction, newMoveId } from "./model";
import { callRust, toRustCallError, useRustSource } from "./source";
import { cloneTopic } from "./topics";
import { topicValue } from "./use-topic";
import { movedSchema } from "./wire";

/** How long the move waits for the target's `clone` subscription before calling anyway. */
const PROGRESS_SUBSCRIBE_WAIT_MS = 1500;

interface MoveWorkspaceSheetProps {
  serverId: string;
  workspaceId: string;
  source: TopicSource;
  onClose: () => void;
}

export function MoveWorkspaceSheet({
  serverId,
  workspaceId,
  source,
  onClose,
}: MoveWorkspaceSheetProps) {
  const { t } = useTranslation();
  const toast = useToast();
  const hosts = useClusterHosts(serverId, true);
  const [target, setTarget] = useState<string | null>(null);
  const [carry, setCarry] = useState(true);
  const [archiveSource, setArchiveSource] = useState(false);
  const [handOffAgents, setHandOffAgents] = useState(false);
  const [cloneId, setCloneId] = useState<string | null>(null);
  const targetSource = useRustSource(target);
  const progress = topicValue(useCloneProgress(target ?? "", targetSource, cloneId));
  const holdRef = useRef<(() => void) | null>(null);
  useEffect(() => () => holdRef.current?.(), []);

  const options = useMemo<SelectFieldOption<string>[]>(
    () =>
      (hosts.data ?? []).map((host) => ({
        id: host.serverId,
        value: host.serverId,
        label: host.label,
        description: host.status === "online" ? undefined : host.status,
      })),
    [hosts.data],
  );
  const selected = useMemo<SelectFieldDisplay | null>(() => {
    const option = options.find((entry) => entry.value === target);
    return option ? { label: option.label } : null;
  }, [options, target]);

  const move = useMutation({
    mutationFn: async (toHost: string) => {
      const id = newMoveId();
      if (targetSource) {
        // Subscribe on the target before the call so no phase is missed (`pending` first). Keyed
        // like useCloneProgress's entry, so the progress shown is this one.
        const hostKey = subscriptionHostKey(toHost);
        if (!subscriptions.getSource(hostKey)) subscriptions.setSource(hostKey, targetSource);
        holdRef.current?.();
        holdRef.current = subscriptions.acquire(hostKey, cloneTopic, { clone_id: id });
        await Promise.race([
          subscriptions.whenLive(hostKey, cloneTopic, { clone_id: id }).catch(() => {}),
          new Promise((resolve) => setTimeout(resolve, PROGRESS_SUBSCRIBE_WAIT_MS)),
        ]);
      }
      setCloneId(id);
      return callRust(
        source,
        "workspace.move",
        {
          workspace: workspaceId,
          to_host: toHost,
          carry_uncommitted: carry,
          archive_source: archiveSource,
          clone_id: id,
          ...(handOffAgents ? { agents: "handoff" } : {}),
        },
        movedSchema,
      );
    },
    onSuccess: (moved) => {
      const hostLabel = options.find((entry) => entry.value === moved.host)?.label ?? moved.host;
      toast.show(t("rustV2.move.done", { host: hostLabel, title: moved.workspace.title }), {
        variant: "success",
      });
      const failed = (moved.agents ?? []).filter((agent) => agent.error);
      if (failed.length > 0) {
        toast.error(
          t("rustV2.move.handoffFailed", {
            message: failed.map((agent) => agent.error).join("; "),
          }),
        );
      }
      onClose();
      navigateToWorkspace({ serverId: moved.host, workspaceId: moved.workspace.id });
    },
    onError: (error) => {
      toast.error(t("rustV2.move.failed", { message: toRustCallError(error).message }));
    },
    onSettled: () => {
      holdRef.current?.();
      holdRef.current = null;
    },
  });

  const handleSubmit = useCallback(() => {
    if (target) move.mutate(target);
  }, [move, target]);
  const noHosts = hosts.isSuccess && options.length === 0;
  const fraction = progress ? cloneFraction(progress) : null;

  const header = useMemo(() => ({ title: t("rustV2.move.title") }), [t]);
  const footer = useMemo(
    () => (
      <Button
        onPress={handleSubmit}
        loading={move.isPending}
        disabled={!target || move.isPending}
        testID="rust-move-workspace-submit"
      >
        {move.isPending ? t("rustV2.move.submitting") : t("rustV2.move.submit")}
      </Button>
    ),
    [handleSubmit, move.isPending, t, target],
  );

  return (
    <AdaptiveModalSheet
      visible
      onClose={onClose}
      header={header}
      testID="rust-move-workspace-sheet"
      footer={footer}
    >
      <View style={styles.body}>
        <Text style={styles.description}>{t("rustV2.move.description")}</Text>
        {noHosts ? (
          <Text style={styles.meta}>{t("rustV2.move.noHosts")}</Text>
        ) : (
          <SelectField
            label={t("rustV2.move.hostLabel")}
            value={target}
            selectedDisplay={selected}
            options={options}
            onChange={setTarget}
            placeholder={t("rustV2.move.hostLabel")}
            emptyText={t("rustV2.move.noHosts")}
            loading={hosts.isLoading}
            disabled={move.isPending}
            testID="rust-move-workspace-host"
          />
        )}
        <SettingsSwitch
          label={t("rustV2.move.carryLabel")}
          hint={t("rustV2.move.carryHint")}
          value={carry}
          onValueChange={setCarry}
          disabled={move.isPending}
          testID="rust-move-workspace-carry"
        />
        <SettingsSwitch
          label={t("rustV2.move.archiveLabel")}
          hint={t("rustV2.move.archiveHint")}
          value={archiveSource}
          onValueChange={setArchiveSource}
          disabled={move.isPending}
          testID="rust-move-workspace-archive"
        />
        <SettingsSwitch
          label={t("rustV2.move.handoffLabel")}
          hint={t("rustV2.move.handoffHint")}
          value={handOffAgents}
          onValueChange={setHandOffAgents}
          disabled={move.isPending}
          testID="rust-move-workspace-handoff"
        />
        {move.isPending ? (
          <View style={styles.progress} testID="rust-move-workspace-progress">
            <View style={styles.progressRow}>
              <MutedSpinner size="small" />
              <Text style={styles.meta}>
                {progress?.phase ?? t("rustV2.move.progressWaiting")}
                {fraction !== null ? ` ${Math.round(fraction * 100)}%` : ""}
              </Text>
            </View>
            {fraction !== null ? (
              <View style={styles.track}>
                <View style={[styles.fill, { width: `${Math.round(fraction * 100)}%` }]} />
              </View>
            ) : null}
          </View>
        ) : null}
      </View>
    </AdaptiveModalSheet>
  );
}

const styles = StyleSheet.create((theme) => ({
  body: {
    gap: theme.spacing[4],
  },
  description: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
  },
  meta: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
  progress: {
    gap: theme.spacing[2],
  },
  progressRow: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
  },
  track: {
    height: 4,
    borderRadius: theme.borderRadius.full,
    backgroundColor: theme.colors.surface2,
    overflow: "hidden",
  },
  fill: {
    height: 4,
    backgroundColor: theme.colors.accent,
  },
}));
