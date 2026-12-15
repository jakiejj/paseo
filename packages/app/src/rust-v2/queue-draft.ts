import type { persistAttachmentFromDataUrl } from "@/attachments/service";
import type { RestoredQueuedMessage } from "@/composer/queue/actions";
import type { QueueDraft } from "./wire";

/** Queue previews omit image bytes and truncate text. A failed local write must leave the row queued. */
export async function withdrawQueueDraft(input: {
  read: () => Promise<QueueDraft>;
  save: typeof persistAttachmentFromDataUrl;
  withdraw: () => Promise<unknown>;
}): Promise<RestoredQueuedMessage> {
  const draft = await input.read();
  const attachments: RestoredQueuedMessage["attachments"] = [];
  for (const image of draft.images) {
    const metadata = await input.save({
      dataUrl: `data:${image.mime};base64,${image.base64}`,
      mimeType: image.mime,
    });
    attachments.push({ kind: "image", metadata });
  }
  const { thought_level, ...providerOptions } = draft.switch?.options ?? {};
  // Removal fails if dispatch (or another device) won the race.
  await input.withdraw();
  return {
    text: draft.text,
    attachments,
    providerSwitch: draft.switch
      ? {
          provider: draft.switch.provider,
          modeId: draft.switch.mode ?? null,
          model: draft.switch.model ?? null,
          thinkingOptionId: thought_level ?? null,
          providerOptions,
        }
      : null,
  };
}
