import { useMutation } from "@tanstack/react-query";
import { useCallback } from "react";
import { useTranslation } from "react-i18next";
import { Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { Button } from "@/components/ui/button";
import { useToast } from "@/contexts/toast-context";
import { useAppSettings } from "@/hooks/use-settings";
import type { TopicSource } from "@/subscriptions/source";
import { useRustAgentRecord } from "./hooks";
import { promoteActionFor, sortQueue } from "./model";
import { callRust, toRustCallError, useRustSource } from "./source";
import { agentQueueTopic } from "./topics";
import { topicValue, useRustTopic } from "./use-topic";
import { promoteResultSchema, queueResultSchema, type QueuedPrompt } from "./wire";

interface RustDaemonQueueTrackProps {
  serverId: string;
  agentId: string;
}

/**
 * The prompts the Rust daemon holds for the agent (`agent.queue`): yours sent during a turn and
 * the ones thread posts queue. Renders nothing on the TypeScript daemon or with an empty queue.
 */
export function RustDaemonQueueTrack({ serverId, agentId }: RustDaemonQueueTrackProps) {
  const source = useRustSource(serverId);
  if (!source) return null;
  return <QueueTrack serverId={serverId} agentId={agentId} source={source} />;
}

function QueueTrack({
  serverId,
  agentId,
  source,
}: RustDaemonQueueTrackProps & { source: TopicSource }) {
  const { t } = useTranslation();
  const toast = useToast();
  const agent = useRustAgentRecord(serverId, source, agentId);
  const queue = topicValue(useRustTopic(serverId, source, agentQueueTopic, { id: agentId }));
  const action = promoteActionFor(agent?.capabilities ?? []);
  // The composer's Send-now setting: `interrupt` cancels the running turn, as TS's send does.
  const { settings: appSettings } = useAppSettings();
  const interrupts = appSettings.sendBehavior === "interrupt";
  const onError = useCallback(
    (error: unknown) => {
      toast.error(t("rustV2.queue.failed", { message: toRustCallError(error).message }));
    },
    [t, toast],
  );
  const promote = useMutation({
    mutationFn: (prompt: string) =>
      callRust(
        source,
        "agent.queue.promote",
        interrupts ? { id: agentId, prompt, behavior: "interrupt" } : { id: agentId, prompt },
        promoteResultSchema,
      ),
    onError,
  });
  const remove = useMutation({
    mutationFn: (prompt: string) =>
      callRust(source, "agent.queue.remove", { id: agentId, prompt }, queueResultSchema),
    onError,
  });
  if (!queue || queue.length === 0) return null;
  return (
    <View style={styles.track} testID="rust-queue-track">
      {sortQueue(queue).map((prompt) => (
        <QueueRow
          key={prompt.id}
          prompt={prompt}
          promoteLabel={action === "steer" ? t("rustV2.queue.steer") : t("rustV2.queue.sendNow")}
          busy={promote.isPending || remove.isPending}
          onPromote={promote.mutate}
          onRemove={remove.mutate}
        />
      ))}
    </View>
  );
}

interface QueueRowProps {
  prompt: QueuedPrompt;
  promoteLabel: string;
  busy: boolean;
  onPromote: (id: string) => void;
  onRemove: (id: string) => void;
}

function QueueRow({ prompt, promoteLabel, busy, onPromote, onRemove }: QueueRowProps) {
  const { t } = useTranslation();
  const handlePromote = useCallback(() => onPromote(prompt.id), [onPromote, prompt.id]);
  const handleRemove = useCallback(() => onRemove(prompt.id), [onRemove, prompt.id]);
  const meta = queueRowMeta(prompt, t);
  return (
    <View style={styles.row} testID={`rust-queue-row-${prompt.id}`}>
      <View style={styles.body}>
        <Text style={styles.text} numberOfLines={2} ellipsizeMode="tail">
          {prompt.text}
        </Text>
        {meta ? <Text style={styles.meta}>{meta}</Text> : null}
      </View>
      <View style={styles.actions}>
        <Button
          size="sm"
          variant="ghost"
          onPress={handleRemove}
          disabled={busy}
          testID={`rust-queue-remove-${prompt.id}`}
        >
          {t("rustV2.queue.remove")}
        </Button>
        <Button
          size="sm"
          variant="outline"
          onPress={handlePromote}
          disabled={busy}
          testID={`rust-queue-promote-${prompt.id}`}
        >
          {promoteLabel}
        </Button>
      </View>
    </View>
  );
}

function queueRowMeta(
  prompt: QueuedPrompt,
  t: ReturnType<typeof useTranslation>["t"],
): string | null {
  const parts: string[] = [];
  if (prompt.from_agent) parts.push(t("rustV2.queue.fromAgent", { agent: prompt.sender }));
  if (prompt.images) parts.push(t("rustV2.queue.images", { count: prompt.images }));
  return parts.length > 0 ? parts.join(" · ") : null;
}

const styles = StyleSheet.create((theme) => ({
  track: {
    gap: theme.spacing[2],
  },
  row: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    paddingHorizontal: theme.spacing[3],
    paddingVertical: theme.spacing[2],
    backgroundColor: theme.colors.surface1,
    borderRadius: theme.borderRadius.lg,
    borderWidth: theme.borderWidth[1],
    borderColor: theme.colors.border,
  },
  body: {
    flex: 1,
    gap: theme.spacing[1],
  },
  text: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
  },
  meta: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
  actions: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[1],
  },
}));

const NO_QUEUED: readonly QueuedPrompt[] = [];

/** The prompts the Rust daemon holds for the agent; empty on the TypeScript daemon. */
export function useQueuedPrompts(serverId: string, agentId: string): readonly QueuedPrompt[] {
  const source = useRustSource(serverId);
  const queue = topicValue(useRustTopic(serverId, source, agentQueueTopic, { id: agentId }));
  return source ? (queue ?? NO_QUEUED) : NO_QUEUED;
}
