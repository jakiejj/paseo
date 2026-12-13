// Workspace files on a host: listing, reading, writing, explorer entry edits and download tokens.
// This file serves the TypeScript daemon through its client; `operations.rust.ts` serves the Rust
// daemon over the subscription store's source (D10 stage 2).

import type {
  ConditionalFileReadResult,
  DaemonClient,
  FileReadResult,
} from "@getpaseo/client/internal/daemon-client";
import type { FileWriteResult } from "@getpaseo/protocol/messages";

type Result<Method extends keyof DaemonClient> = DaemonClient[Method] extends (
  ...args: never[]
) => Promise<infer Value>
  ? Value
  : never;

export type DirectoryListing = Result<"listDirectory">;
export type FileEntryCreated = Result<"createFileEntry">;
export type FileEntryRenamed = Result<"renameFileEntry">;
export type FileEntryDuplicated = Result<"duplicateFileEntry">;
export type FileEntryDeleted = Result<"deleteFileEntry">;
export type DownloadToken = Result<"requestDownloadToken">;
export type FileWriteInput = Parameters<DaemonClient["writeFile"]>[0];

export interface FileLocation {
  cwd: string;
  path: string;
}

/** The listing of `path` under `cwd`; throws when it cannot be listed. */
export function listHostDirectory(
  client: Pick<DaemonClient, "listDirectory">,
  input: FileLocation,
): Promise<DirectoryListing> {
  return client.listDirectory(input.cwd, input.path);
}

/** The file's bytes, up to `maxBytes`. `timeout` 0 waits for as long as the read takes. */
export function readHostFile(
  client: Pick<DaemonClient, "readFile">,
  input: FileLocation & { maxBytes?: number; timeout?: number },
): Promise<FileReadResult> {
  return client.readFile(input.cwd, input.path, undefined, input.maxBytes, input.timeout);
}

/** The file's bytes, or `not_modified` when it still has `ifRevision`. */
export function readHostFileConditional(
  client: Pick<DaemonClient, "readFileConditional">,
  input: FileLocation & { ifRevision?: string },
): Promise<ConditionalFileReadResult> {
  return client.readFileConditional(
    input.cwd,
    input.path,
    input.ifRevision === undefined ? undefined : { ifRevision: input.ifRevision },
  );
}

/** Writes over `expectedModifiedAt`; a newer file on disk is a `conflict`, not an error. */
export function writeHostFile(
  client: Pick<DaemonClient, "writeFile">,
  input: FileWriteInput,
): Promise<FileWriteResult> {
  return client.writeFile(input);
}

export function requestHostDownloadToken(
  client: Pick<DaemonClient, "requestDownloadToken">,
  input: FileLocation,
): Promise<DownloadToken> {
  return client.requestDownloadToken(input.cwd, input.path);
}

export function createHostFileEntry(
  client: Pick<DaemonClient, "createFileEntry">,
  input: Parameters<DaemonClient["createFileEntry"]>[0],
): Promise<FileEntryCreated> {
  return client.createFileEntry(input);
}

export function renameHostFileEntry(
  client: Pick<DaemonClient, "renameFileEntry">,
  input: Parameters<DaemonClient["renameFileEntry"]>[0],
): Promise<FileEntryRenamed> {
  return client.renameFileEntry(input);
}

export function duplicateHostFileEntry(
  client: Pick<DaemonClient, "duplicateFileEntry">,
  input: FileLocation,
): Promise<FileEntryDuplicated> {
  return client.duplicateFileEntry(input);
}

export function deleteHostFileEntry(
  client: Pick<DaemonClient, "deleteFileEntry">,
  input: FileLocation,
): Promise<FileEntryDeleted> {
  return client.deleteFileEntry(input);
}
