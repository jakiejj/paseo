import { z } from "zod";
import type { OldDaemonClient, FileReadResult } from "./old-client";
import { resolveRustFileTarget, type RustFileTarget, type FileSource } from "./file-target";
import { base64Decode } from "./base64";
import {
  wireDownloadToken,
  wireFileChunk,
  wireFileContent,
  wireFileEntry,
  type WireFileEntry,
  type WireFileContent,
  binaryKind,
  binaryMime,
  fileKind,
  fileMime,
  isoTime,
} from "./file-wire";

type FileMethods = Pick<
  OldDaemonClient,
  | "getDirectorySuggestions"
  | "listDirectory"
  | "readFile"
  | "readFileConditional"
  | "writeFile"
  | "createFileEntry"
  | "renameFileEntry"
  | "duplicateFileEntry"
  | "deleteFileEntry"
  | "requestDownloadToken"
>;
type EntryPayload<M extends keyof FileMethods> = Omit<
  Awaited<ReturnType<FileMethods[M]>>,
  "success" | "error" | "requestId"
>;
type DirectoryListing = Awaited<ReturnType<FileMethods["listDirectory"]>>;
interface FileLocation {
  cwd: string;
  path: string;
}
interface FileClient {
  rustTopicSource(): FileSource;
  rustFileUpload(params: Record<string, unknown>, bytes: Uint8Array): Promise<unknown>;
}
function toDirectoryListing(path: string, entries: readonly WireFileEntry[]): DirectoryListing {
  return {
    path,
    entries: entries.map((entry) => ({
      name: entry.name,
      path: entry.path,
      kind: entry.kind === "dir" ? "directory" : "file",
      size: entry.size,
      modifiedAt: isoTime(entry.mtime),
    })),
  };
}

/** `path` is the app's path for the file, which names it in the result. */
function toFileReadResult(input: {
  path: string;
  content: WireFileContent;
  maxBytes: number | undefined;
}): FileReadResult {
  const { path, content, maxBytes } = input;
  const bytes =
    typeof content.text === "string"
      ? new TextEncoder().encode(content.text)
      : base64Decode(content.base64 ?? "");
  const mime = fileMime(content, path);
  return {
    bytes: maxBytes !== undefined && bytes.length > maxBytes ? bytes.subarray(0, maxBytes) : bytes,
    mime,
    size: content.size,
    path,
    kind: fileKind(content, mime),
    modifiedAt: isoTime(content.mtime),
  };
}

/** `file.write` takes at most 5 MiB; larger writes go through `file.upload`. */
const FILE_WRITE_MAX = 5 * 1024 * 1024;

const entryList = z.array(wireFileEntry);
const entryPath = z.object({ path: z.string() });
const conflictData = z.union([
  z.object({ missing: z.literal(true) }),
  z.object({ mtime: z.number(), size: z.number() }),
]);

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
  source: FileSource,
  target: RustFileTarget,
  rel: string,
): Promise<WireFileEntry[]> {
  return entryList.parse(await source.call("file.list", located(target, rel)));
}

/** One entry from its parent's `file.list`; undefined when it does not exist. */
async function statEntry(
  source: FileSource,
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

/** The whole file (up to `maxBytes`) in `file.download` chunks, for files over `file.read`'s cap. */
async function downloadFile(input: {
  source: FileSource;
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

/** Runs an `fs.entry.*` call at the target; failures come back in the payload, as on the old daemon. */
async function entryOp<T extends object>(input: {
  client: FileClient;
  location: FileLocation;
  run: (source: FileSource, target: RustFileTarget) => Promise<T>;
  failed: T;
}): Promise<T & { success: boolean; error: string | null; requestId: string }> {
  try {
    const source = input.client.rustTopicSource();
    const target = await resolveRustFileTarget(source, input.location);
    return { ...(await input.run(source, target)), success: true, error: null, requestId: "" };
  } catch (error) {
    return { ...input.failed, success: false, error: errorMessage(error), requestId: "" };
  }
}

async function entryCall(source: FileSource, method: string, params: unknown): Promise<string> {
  return entryPath.parse(await source.call(method, params)).path;
}

/** `file.search` returns at most this many paths. */
const SEARCH_MAX = 1000;
/** `fs.suggest` returns at most this many directories. */
const SUGGEST_MAX = 100;

const searchPaths = z.array(z.string());
const suggestedDirectories = z.array(z.object({ path: z.string() }));

let nextRequestId = 0;

/** `file.search` paths are workspace-relative; the app wants them relative to `cwd` (`rel`). */
function underCwd(paths: string[], rel: string): string[] {
  if (!rel) return paths;
  const prefix = `${rel}/`;
  return paths.flatMap((path) => (path.startsWith(prefix) ? [path.slice(prefix.length)] : []));
}

/** `suffix` asks for paths that end with the query (a link's path), not fuzzy matches. */
function matching(
  paths: string[],
  query: Parameters<FileMethods["getDirectorySuggestions"]>[0],
): string[] {
  if (query.matchMode !== "suffix") return paths;
  const wanted = query.query.replace(/^\.?\//, "");
  return paths.filter((path) => path === wanted || path.endsWith(`/${wanted}`));
}

export function createFileMethods(client: FileClient): FileMethods {
  async function readFileOverSource(
    input: FileLocation & { maxBytes?: number },
  ): Promise<FileReadResult> {
    const source = client.rustTopicSource();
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

  return {
    async listDirectory(cwd, path) {
      const source = client.rustTopicSource();
      const target = await resolveRustFileTarget(source, { cwd, path });
      return toDirectoryListing(path, await listEntries(source, target, target.rel));
    },
    // RS tracks modification times, not revisions. Return fresh content even with ifRevision.
    async readFileConditional(cwd, path, options) {
      return {
        status: "modified",
        ...(await readFileOverSource({ cwd, path, maxBytes: options?.maxBytes })),
      };
    },
    readFile(cwd, path, _requestId, maxBytes) {
      return readFileOverSource({ cwd, path, maxBytes });
    },
    async writeFile(input) {
      const { cwd, path } = input;
      try {
        const source = client.rustTopicSource();
        const target = await resolveRustFileTarget(source, input);
        const base64 = input.contentEncoding === "base64";
        const bytes = base64
          ? base64Decode(input.content)
          : new TextEncoder().encode(input.content);
        const ifMtime = Date.parse(input.expectedModifiedAt);
        try {
          if (bytes.length > FILE_WRITE_MAX) {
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
        return {
          status: "written",
          modifiedAt: isoTime(after?.mtime ?? 0),
          size: after?.size ?? 0,
        };
      } catch (error) {
        return { status: "error", error: errorMessage(error) };
      }
    },
    createFileEntry(input) {
      const base = { cwd: input.cwd, parentPath: input.parentPath };
      return entryOp<EntryPayload<"createFileEntry">>({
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
    },
    renameFileEntry(input) {
      const base = { cwd: input.cwd, path: input.path };
      return entryOp<EntryPayload<"renameFileEntry">>({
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
    },
    duplicateFileEntry(input) {
      const base = { cwd: input.cwd, path: input.path };
      return entryOp<EntryPayload<"duplicateFileEntry">>({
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
    },
    deleteFileEntry(input) {
      const base = { cwd: input.cwd, path: input.path };
      return entryOp<EntryPayload<"deleteFileEntry">>({
        client,
        location: input,
        run: async (source, target) => {
          await source.call("fs.entry.delete", {
            workspace_id: target.workspaceId,
            path: target.rel,
          });
          return base;
        },
        failed: base,
      });
    },
    async requestDownloadToken(cwd, path, requestId = "") {
      try {
        const source = client.rustTopicSource();
        const target = await resolveRustFileTarget(source, { cwd, path });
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
          requestId,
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
          requestId,
        };
      }
    },
    async getDirectorySuggestions(query, providedId) {
      nextRequestId += 1;
      const requestId = providedId ?? `directory-suggestions-${nextRequestId}`;
      const none = { directories: [], entries: [], error: null, requestId };
      try {
        const source = client.rustTopicSource();

        if (query.cwd) {
          if (query.includeFiles === false) return none;
          const target = await resolveRustFileTarget(source, { cwd: query.cwd, path: "" });
          // Narrowing after the search needs the whole list, not the first `limit` matches.
          const narrowed = target.rel !== "" || query.matchMode === "suffix";
          const searchLimit = narrowed ? SEARCH_MAX : query.limit;
          const found = searchPaths.parse(
            await source.call("file.search", {
              workspace_id: target.workspaceId,
              query: query.query,
              ...(searchLimit ? { limit: searchLimit } : {}),
            }),
          );
          const paths = matching(underCwd(found, target.rel), query).slice(0, query.limit);
          return { ...none, entries: paths.map((path) => ({ path, kind: "file" as const })) };
        }
        if (query.includeDirectories === false) return none;
        const directories = suggestedDirectories
          .parse(
            await source.call("fs.suggest", {
              query: query.query,
              ...(query.limit ? { limit: Math.min(query.limit, SUGGEST_MAX) } : {}),
            }),
          )
          .map((directory) => directory.path);
        return {
          ...none,
          directories,
          entries: directories.map((path) => ({ path, kind: "directory" as const })),
        };
      } catch (error) {
        return { ...none, error: errorMessage(error) };
      }
    },
  };
}
