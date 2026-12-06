import { retainAttachmentForGarbageCollection } from "@/attachments/gc-retention";
import {
  persistAttachmentFromBytes,
  releaseAttachmentPreviewUrl,
  resolveAttachmentPreviewUrl,
} from "@/attachments/service";
import { createPreviewAttachmentId, getFileNameFromPath } from "@/attachments/utils";
import type { FileSession } from "./handle";

/** A preview URL for a file's bytes, shared by both daemons' sessions. */
export const createFilePreviewUrl: FileSession["createUrl"] = async ({
  target,
  bytes,
  mimeType,
}) => {
  const attachment = await persistAttachmentFromBytes({
    id: createPreviewAttachmentId({
      mimeType,
      path: `${target.cwd}/${target.path}`,
      contentLength: bytes.byteLength,
      contentKey: String(Date.now()),
    }),
    bytes,
    mimeType,
    fileName: getFileNameFromPath(target.path),
  });
  const releaseRetention = retainAttachmentForGarbageCollection(attachment.id);
  let url: string;
  try {
    url = await resolveAttachmentPreviewUrl(attachment);
  } catch (error) {
    releaseRetention();
    throw error;
  }
  return {
    url,
    release() {
      releaseRetention();
      void releaseAttachmentPreviewUrl({ attachment, url });
    },
  };
};
