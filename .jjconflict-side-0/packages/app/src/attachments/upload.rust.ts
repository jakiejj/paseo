// Rust builds: `file.upload` without a workspace stages the file under the daemon's home, and
// `file.upload.finish` returns its absolute path. The bytes go on the connection's upload channel,
// which only the client has (`rustFileUpload`). The TypeScript daemon's version is `upload.ts`.

import { z } from "zod";
import type { HostFileUpload, HostFileUploadClient, HostFileUploadResult } from "./upload";

const finished = z.object({ upload: z.string(), path: z.string(), size: z.number() });

interface RustFileUploader {
  rustFileUpload(params: Record<string, unknown>, bytes: Uint8Array): Promise<unknown>;
}

function providesUpload(client: object): client is RustFileUploader {
  return typeof Reflect.get(client, "rustFileUpload") === "function";
}

let nextRequestId = 0;

export async function uploadHostFile(
  client: HostFileUploadClient,
  input: HostFileUpload,
): Promise<HostFileUploadResult> {
  nextRequestId += 1;
  const requestId = `file-upload-${nextRequestId}`;
  try {
    if (!providesUpload(client)) throw new Error("The host connection has no upload channel.");
    const done = finished.parse(await client.rustFileUpload({ path: input.fileName }, input.bytes));
    return {
      requestId,
      file: {
        type: "uploaded_file",
        id: done.upload,
        fileName: input.fileName,
        mimeType: input.mimeType,
        size: done.size,
        path: done.path,
      },
      error: null,
    };
  } catch (error) {
    return { requestId, file: null, error: error instanceof Error ? error.message : String(error) };
  }
}
