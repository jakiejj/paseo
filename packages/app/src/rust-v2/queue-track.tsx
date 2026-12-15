import type { QueueView } from "@/composer/queue/view";
import { useCallback, useMemo } from "react";
import { useMutation, useMutationState } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { persistAttachmentFromDataUrl } from "@/attachments/service";
import { queuePromotionBehavior } from "@/composer/queue/actions";
import { type ComposerQueueTrackProps, QueueTrackView } from "@/composer/queue/track";
import { recordFeatureUse } from "@/feature-usage";
import type { TopicSource } from "@/subscriptions/source";
import { sortQueue } from "./model";
import { withdrawQueueDraft } from "./queue-draft";
import { callRust, toRustCallError, useRustSource } from "./source";
import { agentQueueTopic } from "./topics";
import { topicValue, useRustTopic } from "./use-topic";
import {
  promoteResultSchema,
  queueDraftSchema,
  queueResultSchema,
  type QueuedPrompt,
} from "./wire";

export function RustDaemonQueueTrack(props: ComposerQueueTrackProps) {
  const source = useRustSource(props.serverId);
  if (!source) return null;
  return (
    <QueueTrack key={JSON.stringify([props.serverId, props.agentId])} {...props} source={source} />
  );
}

function QueueTrack({
  serverId,
  agentId,
  source,
  sendBehavior,
  onMessageSent,
  onRestore,
  onAlreadySending,
  onError,
  providerLabel,
}: ComposerQueueTrackProps & { source: TopicSource }) {
  const { t } = useTranslation();
  const queue = topicValue(useRustTopic(serverId, source, agentQueueTopic, { id: agentId }));
  const mutationKey = ["agent.queue", serverId, agentId];
  const pending = useMutationState({
    filters: { mutationKey, status: "pending" },
    select: ({ state }) => (state.variables as { prompt: string }).prompt,
  });
  const { mutate } = useMutation({
    mutationKey,
    mutationFn: async ({
      prompt,
      action,
    }: {
      prompt: string;
      action: "edit" | "remove" | "promote";
    }) => {
      const params = { id: agentId, prompt };
      if (action === "promote") {
        recordFeatureUse("composer.sendNow");
        await callRust(
          source,
          "agent.queue.promote",
          { ...params, behavior: queuePromotionBehavior(sendBehavior) },
          promoteResultSchema,
        );
        onMessageSent?.();
        return;
      }
      const withdraw = () => callRust(source, "agent.queue.remove", params, queueResultSchema);
      if (action === "edit") {
        const draft = await withdrawQueueDraft({
          read: () => callRust(source, "agent.queue.draft", params, queueDraftSchema),
          save: persistAttachmentFromDataUrl,
          withdraw,
        });
        // A per-call mutation callback is dropped if the track closes while
        // the host removes the row (e.g. switching to fullscreen).
        onRestore(draft);
        return;
      }
      await withdraw();
    },
    onError: (error, { action }) => {
      if (action !== "promote" && toRustCallError(error).code === "not_found") onAlreadySending();
      else onError(error);
    },
  });
  const onEdit = useCallback((prompt: string) => mutate({ prompt, action: "edit" }), [mutate]);
  const onCancel = useCallback((prompt: string) => mutate({ prompt, action: "remove" }), [mutate]);
  const onSendNow = useCallback(
    (prompt: string) => mutate({ prompt, action: "promote" }),
    [mutate],
  );
  const view = useMemo<QueueView | null>(() => {
    if (!queue?.length) return null;
    return {
      notice: queue.every((row) => row.held) ? t("composer.queue.paused") : null,
      rows: sortQueue(queue).map((row) => ({
        id: row.id,
        preview: row.text,
        icon: row.from_agent ? "agent" : null,
        label: row.from_agent ? t("composer.queue.sentBy", { title: row.sender }) : null,
        attachmentLabel: row.images
          ? t("composer.queue.attachmentCount", { count: row.images })
          : null,
        switchLabel: row.switch_to
          ? t("composer.queue.switchesTo", { provider: providerLabel(row.switch_to) })
          : null,
        canEdit: row.editable === true,
        disabled: pending.includes(row.id),
      })),
    };
  }, [pending, providerLabel, queue, t]);
  if (!view) return null;
  return <QueueTrackView view={view} onEdit={onEdit} onCancel={onCancel} onSendNow={onSendNow} />;
}

const NO_QUEUED: readonly QueuedPrompt[] = [];

/** The prompts the Rust daemon holds for the agent; empty on the TypeScript daemon. */
export function useQueuedPrompts(serverId: string, agentId: string): readonly QueuedPrompt[] {
  const source = useRustSource(serverId);
  const queue = topicValue(useRustTopic(serverId, source, agentQueueTopic, { id: agentId }));
  return source ? (queue ?? NO_QUEUED) : NO_QUEUED;
}
