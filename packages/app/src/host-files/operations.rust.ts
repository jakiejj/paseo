// Workspace files on the Rust daemon: `file.*` and `fs.entry.*` calls over the host's source,
// named by `{workspace_id, path}`. The TypeScript daemon's version is `operations.ts`.

import type {
  ConditionalFileReadResult,
  DaemonClient,
  FileReadResult,
} from "@getpaseo/client/internal/daemon-client";
import type { FileWriteResult } from "@getpaseo/protocol/messages";
import { z } from "zod";
import { base64Decode } from "@/rust-host/et/bytes";
import { getTopicSource, type TopicSource } from "@/subscriptions/source";
import {
  wireDownloadToken,
  wireFileChunk,
  wireFileContent,
  wireFileEntry,
  type WireFileEntry,
} from "@/subscriptions/wire";
import {
  binaryKind,
  binaryMime,
  isoTime,
  toDirectoryListing,
  toFileReadResult,
} from "@/view-models/file";
import type {
  DirectoryListing,
  DownloadToken,
  FileEntryCreated,
  FileEntryDeleted,
  FileEntryDuplicated,
  FileEntryRenamed,
  FileLocation,
  FileWriteInput,
} from "./operations";
import { HostFileError, resolveRustFileTarget, type RustFileTarget } from "./rust-target";

/** `file.write` takes at most 5 MiB; larger writes go through `file.upload`. */
const FILE_WRITE_MAX = 5 * 1024 * 1024;

const entryList = z.array(wireFileEntry);
const entryPath = z.object({ path: z.string() });
const conflictData = z.union([
  z.object({ missing: z.literal(true) }),
  z.object({ mtime: z.number(), size: z.number() }),
]);

interface RustFileUploader {
  /** `file.upload` bytes on the connection's upload channel, then `file.upload.finish`. */
  rustFileUpload(params: Record<string, unknown>, bytes: Uint8Array): Promise<unknown>;
}

function providesUpload(client: object): client is RustFileUploader {
  return typeof Reflect.get(client, "rustFileUpload") === "function";
}

function sourceOf(client: object): TopicSource {
  const source = getTopicSource(client);
  if (!source) throw new HostFileError("unavailable", "The host connection has no Rust source.");
  return source;
}

function errorCode(error: unknown): string | null {
  if (typeof error !== "object" || error === null) return null;
  const code = Reflect.get(error, "code");
  return typeof code === "string" ? code : null;
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function located(target: RustFileTarget, path: string) {
  return { workspace_id: target.workspaceId, ...(path ? { path } : {}) };
}

async function listEntries(
  source: TopicSource,
  target: RustFileTarget,
  rel: string,
): Promise<WireFileEntry[]> {
  return entryList.parse(await source.call("file.list", located(target, rel)));
}

/** One entry from its parent's `file.list`; undefined when it does not exist. */
async function statEntry(
  source: TopicSource,
  target: RustFileTarget,
): Promise<WireFileEntry | undefined> {
  const slash = target.rel.lastIndexOf("/");
  const parent = slash < 0 ? "" : target.rel.slice(0, slash);
  try {
    const entries = await listEntries(source, target, parent);
    const name = target.rel.slice(slash + 1);
    return entries.find((entry) => entry.path === target.rel || entry.name === name);
  } catch (error) {
    if (errorCode(error) === "not_found") return undefined;
    throw error;
  }
}

export async function listHostDirectory(
  client: Pick<DaemonClient, "listDirectory">,
  input: FileLocation,
): Promise<DirectoryListing> {
  const source = sourceOf(client);
  const target = await resolveRustFileTarget(source, input);
  return toDirectoryListing(input.path, await listEntries(source, target, target.rel));
}

/** The whole file (up to `maxBytes`) in `file.download` chunks, for files over `file.read`'s cap. */
async function downloadFile(input: {
  source: TopicSource;
  target: RustFileTarget;
  path: string;
  maxBytes: number | undefined;
}): Promise<FileReadResult> {
  const { source, target, path } = input;
  const limit = input.maxBytes ?? Number.POSITIVE_INFINITY;
  const chunks: Uint8Array[] = [];
  let offset = 0;
  let size = 0;
  for (;;) {
    const chunk = wireFileChunk.parse(
      await source.call("file.download", {
        workspace_id: target.workspaceId,
        path: target.rel,
        offset,
      }),
    );
    const bytes = base64Decode(chunk.base64);
    chunks.push(bytes);
    offset += bytes.length;
    size = chunk.size;
    if (chunk.eof || bytes.length === 0 || offset >= limit) break;
  }
  const all = new Uint8Array(offset);
  let at = 0;
  for (const chunk of chunks) {
    all.set(chunk, at);
    at += chunk.length;
  }
  const stat = await statEntry(source, target).catch(() => undefined);
  const mime = binaryMime(target.rel);
  return {
    bytes: all.length > limit ? all.subarray(0, limit) : all,
    mime,
    size,
    path,
    kind: binaryKind(mime),
    modifiedAt: isoTime(stat?.mtime ?? 0),
  };
}

/**
 * The Rust daemon has no revisions to compare, so every read returns the file. The client's
 * `readFileConditional` is not called: reads go over the subscription store's source.
 */
export async function readHostFileConditional(
  client: Pick<DaemonClient, "readFileConditional">,
  input: FileLocation & { ifRevision?: string },
): Promise<ConditionalFileReadResult> {
  const file = await readFileOverSource(client, input);
  return { status: "modified", ...file };
}

/** `timeout` is the TypeScript client's; the Rust connection rejects reads when it drops. */
export function readHostFile(
  client: Pick<DaemonClient, "readFile">,
  input: FileLocation & { maxBytes?: number; timeout?: number },
): Promise<FileReadResult> {
  return readFileOverSource(client, input);
}

async function readFileOverSource(
  client: object,
  input: FileLocation & { maxBytes?: number },
): Promise<FileReadResult> {
  const source = sourceOf(client);
  const target = await resolveRustFileTarget(source, input);
  let content: unknown;
  try {
    content = await source.call("file.read", {
      workspace_id: target.workspaceId,
      path: target.rel,
    });
  } catch (error) {
    // `file.read` stops at 5 MiB; larger files come in `file.download` chunks.
    if (errorCode(error) !== "bad_request") throw error;
    return downloadFile({ source, target, path: input.path, maxBytes: input.maxBytes });
  }
  return toFileReadResult({
    path: input.path,
    content: wireFileContent.parse(content),
    maxBytes: input.maxBytes,
  });
}

/** The daemon compares `if_mtime` and renames under one lock; a mismatch is `conflict`. */
export async function writeHostFile(
  client: Pick<DaemonClient, "writeFile">,
  input: FileWriteInput,
): Promise<FileWriteResult> {
  const { cwd, path } = input;
  try {
    const source = sourceOf(client);
    const target = await resolveRustFileTarget(source, input);
    const base64 = input.contentEncoding === "base64";
    const bytes = base64 ? base64Decode(input.content) : new TextEncoder().encode(input.content);
    const ifMtime = Date.parse(input.expectedModifiedAt);
    try {
      if (bytes.length > FILE_WRITE_MAX) {
        if (!providesUpload(client)) throw new HostFileError("unsupported", "No upload channel.");
        await client.rustFileUpload(
          {
            workspace_id: target.workspaceId,
            path: target.rel,
            overwrite: true,
            if_mtime: ifMtime,
          },
          bytes,
        );
      } else {
        await source.call("file.write", {
          workspace_id: target.workspaceId,
          path: target.rel,
          if_mtime: ifMtime,
          ...(base64 ? { base64: input.content } : { text: input.content }),
        });
      }
    } catch (error) {
      if (errorCode(error) !== "conflict") throw error;
      const data = conflictData.parse(
        typeof error === "object" && error !== null ? Reflect.get(error, "data") : undefined,
      );
      return {
        status: "conflict",
        version:
          "missing" in data
            ? { status: "missing", cwd, path }
            : { status: "ready", cwd, path, size: data.size, modifiedAt: isoTime(data.mtime) },
      };
    }
    const after = await statEntry(source, target);
    return { status: "written", modifiedAt: isoTime(after?.mtime ?? 0), size: after?.size ?? 0 };
  } catch (error) {
    return { status: "error", error: errorMessage(error) };
  }
}

/** Runs an `fs.entry.*` call at the target; failures come back in the payload, as on the old daemon. */
async function entryOp<T extends object>(input: {
  client: object;
  location: FileLocation;
  run: (source: TopicSource, target: RustFileTarget) => Promise<T>;
  failed: T;
}): Promise<T & { success: boolean; error: string | null; requestId: string }> {
  try {
    const source = sourceOf(input.client);
    const target = await resolveRustFileTarget(source, input.location);
    return { ...(await input.run(source, target)), success: true, error: null, requestId: "" };
  } catch (error) {
    return { ...input.failed, success: false, error: errorMessage(error), requestId: "" };
  }
}

async function entryCall(source: TopicSource, method: string, params: unknown): Promise<string> {
  return entryPath.parse(await source.call(method, params)).path;
}

export function createHostFileEntry(
  client: Pick<DaemonClient, "createFileEntry">,
  input: Parameters<DaemonClient["createFileEntry"]>[0],
): Promise<FileEntryCreated> {
  const base = { cwd: input.cwd, parentPath: input.parentPath };
  return entryOp<Omit<FileEntryCreated, "success" | "error" | "requestId">>({
    client,
    location: { cwd: input.cwd, path: input.parentPath },
    run: async (source, parent) => ({
      ...base,
      path: await entryCall(source, "fs.entry.create", {
        workspace_id: parent.workspaceId,
        path: parent.rel ? `${parent.rel}/${input.name}` : input.name,
        kind: input.kind === "directory" ? "dir" : "file",
      }),
    }),
    failed: { ...base, path: null },
  });
}

export function renameHostFileEntry(
  client: Pick<DaemonClient, "renameFileEntry">,
  input: Parameters<DaemonClient["renameFileEntry"]>[0],
): Promise<FileEntryRenamed> {
  const base = { cwd: input.cwd, path: input.path };
  return entryOp<Omit<FileEntryRenamed, "success" | "error" | "requestId">>({
    client,
    location: input,
    run: async (source, target) => {
      const slash = target.rel.lastIndexOf("/");
      return {
        ...base,
        renamedPath: await entryCall(source, "fs.entry.rename", {
          workspace_id: target.workspaceId,
          path: target.rel,
          to: slash < 0 ? input.name : `${target.rel.slice(0, slash)}/${input.name}`,
        }),
      };
    },
    failed: { ...base, renamedPath: null },
  });
}

export function duplicateHostFileEntry(
  client: Pick<DaemonClient, "duplicateFileEntry">,
  input: FileLocation,
): Promise<FileEntryDuplicated> {
  const base = { cwd: input.cwd, path: input.path };
  return entryOp<Omit<FileEntryDuplicated, "success" | "error" | "requestId">>({
    client,
    location: input,
    run: async (source, target) => ({
      ...base,
      duplicatedPath: await entryCall(source, "fs.entry.duplicate", {
        workspace_id: target.workspaceId,
        path: target.rel,
      }),
    }),
    failed: { ...base, duplicatedPath: null },
  });
}

export function deleteHostFileEntry(
  client: Pick<DaemonClient, "deleteFileEntry">,
  input: FileLocation,
): Promise<FileEntryDeleted> {
  const base = { cwd: input.cwd, path: input.path };
  return entryOp<Omit<FileEntryDeleted, "success" | "error" | "requestId">>({
    client,
    location: input,
    run: async (source, target) => {
      await source.call("fs.entry.delete", { workspace_id: target.workspaceId, path: target.rel });
      return base;
    },
    failed: base,
  });
}

/**
 * `file.download_token`: a single-use token (5 min) for the daemon's
 * `/api/files/download?token=…`, which the app builds from the host's HTTP base.
 */
export async function requestHostDownloadToken(
  client: Pick<DaemonClient, "requestDownloadToken">,
  input: FileLocation,
): Promise<DownloadToken> {
  const { cwd, path } = input;
  try {
    const source = sourceOf(client);
    const target = await resolveRustFileTarget(source, input);
    const token = wireDownloadToken.parse(
      await source.call("file.download_token", {
        workspace_id: target.workspaceId,
        path: target.rel,
      }),
    );
    return {
      cwd,
      path,
      token: token.token,
      fileName: token.file_name,
      mimeType: token.mime_type,
      size: token.size,
      error: null,
      requestId: "",
    };
  } catch (error) {
    return {
      cwd,
      path,
      token: null,
      fileName: null,
      mimeType: null,
      size: null,
      error: errorMessage(error),
      requestId: "",
    };
  }
}
