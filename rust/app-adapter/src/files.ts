import { z } from "zod";
import type { OldDaemonClient, FileReadResult, ConditionalFileReadResult } from "./old-client";
import type { Methods } from "../../client-ts/src/generated/api";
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
type FileMethod = Extract<keyof Methods, `file.${string}` | `fs.${string}`>;
export interface FileSource {
  call<M extends FileMethod>(method: M, params: Methods[M]["params"]): Promise<unknown>;
}
interface FileClient {
  rustTopicSource(): FileSource;
  rustFileUpload(
    params: Omit<Methods["file.upload"]["params"], "size">,
    bytes: Uint8Array,
  ): Promise<unknown>;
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
}): ConditionalFileReadResult {
  const { path, content, maxBytes } = input;
  const mime = fileMime(content, path);
  const metadata = {
    mime,
    size: content.size,
    path,
    kind: fileKind(content, mime),
    modifiedAt: isoTime(content.mtime),
  } as const;
  if (content.not_modified) {
    if (!content.revision) throw new Error("Missing file revision");
    if (maxBytes && content.size > maxBytes) throw new Error("File is too large to display");
    return { status: "not_modified", ...metadata, revision: content.revision };
  }
  const bytes =
    typeof content.text === "string"
      ? new TextEncoder().encode(content.text)
      : base64Decode(content.base64 ?? "");
  const truncated = maxBytes !== undefined && bytes.length > maxBytes;
  return {
    status: "modified",
    ...metadata,
    bytes: truncated ? bytes.subarray(0, maxBytes) : bytes,
    ...(!truncated && content.revision ? { revision: content.revision } : {}),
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

const requiresDownload = z.object({
  code: z.literal("bad_request"),
  data: z.object({ download: z.literal(true) }),
});
const writtenFile = z.object({ size: z.number(), mtime: z.number() });

/** The whole file (up to `maxBytes`) in `file.download` chunks, for files over `file.read`'s cap. */
async function downloadFile(input: {
  source: FileSource;
  cwd: string;
  path: string;
  maxBytes: number | undefined;
}): Promise<FileReadResult> {
  const { source, cwd, path } = input;
  const limit = input.maxBytes ?? Number.POSITIVE_INFINITY;
  const chunks: Uint8Array[] = [];
  let offset = 0;
  let size = 0;
  let mtime: number;
  let revision: string | undefined;
  for (;;) {
    const chunk = wireFileChunk.parse(
      await source.call("file.download", {
        cwd,
        path,
        offset,
      }),
    );
    if (offset > 0 && revision !== chunk.revision) throw new Error("File changed while reading");
    revision = chunk.revision;
    const bytes = base64Decode(chunk.base64);
    chunks.push(bytes);
    offset += bytes.length;
    size = chunk.size;
    mtime = chunk.mtime;
    if (chunk.eof || bytes.length === 0 || offset >= limit) break;
  }
  const all = new Uint8Array(offset);
  let at = 0;
  for (const chunk of chunks) {
    all.set(chunk, at);
    at += chunk.length;
  }
  const mime = binaryMime(path);
  return {
    bytes: all.length > limit ? all.subarray(0, limit) : all,
    mime,
    size,
    path,
    kind: binaryKind(mime),
    modifiedAt: isoTime(mtime),
    ...(revision && all.length === size && size <= limit ? { revision } : {}),
  };
}

/** Runs an `fs.entry.*` call at the target; failures come back in the payload, as on the old daemon. */
async function entryOp<T extends object>(input: {
  run: () => Promise<T>;
  failed: T;
}): Promise<T & { success: boolean; error: string | null; requestId: string }> {
  try {
    return { ...(await input.run()), success: true, error: null, requestId: "" };
  } catch (error) {
    return { ...input.failed, success: false, error: errorMessage(error), requestId: "" };
  }
}

async function entryCall<M extends Extract<FileMethod, `fs.entry.${string}`>>(
  source: FileSource,
  method: M,
  params: Methods[M]["params"],
): Promise<string> {
  return entryPath.parse(await source.call(method, params)).path;
}

/** `fs.suggest` returns at most this many directories. */
const SUGGEST_MAX = 100;

const searchPaths = z.array(z.string());
const suggestedDirectories = z.array(z.object({ path: z.string() }));

let nextRequestId = 0;

export function createFileMethods(
  client: FileClient,
  supportsFileTargets: () => boolean,
): FileMethods {
  // A legacy host interprets workspace-less uploads as staged attachments.
  function fileSource() {
    if (!supportsFileTargets()) throw new Error("Update the host to use workspace files.");
    return client.rustTopicSource();
  }

  async function readFileOverSource(
    input: FileLocation & { maxBytes?: number; ifRevision?: string },
  ): Promise<ConditionalFileReadResult> {
    const source = fileSource();
    let content: unknown;
    try {
      content = await source.call("file.read", {
        cwd: input.cwd,
        path: input.path,
        ...(input.ifRevision ? { if_revision: input.ifRevision } : {}),
      });
    } catch (error) {
      // `file.read` stops at 5 MiB; larger files come in `file.download` chunks.
      if (!requiresDownload.safeParse(error).success) throw error;
      return {
        status: "modified",
        ...(await downloadFile({ source, ...input, maxBytes: input.maxBytes })),
      };
    }
    return toFileReadResult({
      path: input.path,
      content: wireFileContent.parse(content),
      maxBytes: input.maxBytes,
    });
  }

  return {
    async listDirectory(cwd, path) {
      const entries = entryList.parse(await fileSource().call("file.list", { cwd, path }));
      return toDirectoryListing(path, entries);
    },
    readFileConditional(cwd, path, options) {
      return readFileOverSource({ cwd, path, ...options });
    },
    async readFile(cwd, path, _requestId, maxBytes) {
      const result = await readFileOverSource({ cwd, path, maxBytes });
      if (result.status !== "modified") throw new Error("File unavailable.");
      const { status: _status, ...file } = result;
      return file;
    },
    async writeFile(input) {
      const { cwd, path } = input;
      try {
        const source = fileSource();
        const base64 = input.contentEncoding === "base64";
        const bytes = base64
          ? base64Decode(input.content)
          : new TextEncoder().encode(input.content);
        const ifMtime = Date.parse(input.expectedModifiedAt);
        if (!Number.isFinite(ifMtime)) throw new Error("Invalid expected modification time");
        const location = { cwd, path, if_mtime: ifMtime };
        try {
          const written = writtenFile.parse(
            bytes.length > FILE_WRITE_MAX
              ? await client.rustFileUpload({ ...location, overwrite: true }, bytes)
              : await source.call("file.write", {
                  ...location,
                  ...(base64 ? { base64: input.content } : { text: input.content }),
                }),
          );
          return { status: "written", modifiedAt: isoTime(written.mtime), size: written.size };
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
      } catch (error) {
        return { status: "error", error: errorMessage(error) };
      }
    },
    createFileEntry(input) {
      const base = { cwd: input.cwd, parentPath: input.parentPath };
      return entryOp<EntryPayload<"createFileEntry">>({
        run: async () => ({
          ...base,
          path: await entryCall(fileSource(), "fs.entry.create", {
            cwd: input.cwd,
            path: input.parentPath,
            name: input.name,
            kind: input.kind === "directory" ? "dir" : "file",
          }),
        }),
        failed: { ...base, path: null },
      });
    },
    renameFileEntry(input) {
      const base = { cwd: input.cwd, path: input.path };
      return entryOp<EntryPayload<"renameFileEntry">>({
        run: async () => ({
          ...base,
          renamedPath: await entryCall(fileSource(), "fs.entry.rename", {
            ...base,
            name: input.name,
          }),
        }),
        failed: { ...base, renamedPath: null },
      });
    },
    duplicateFileEntry(input) {
      const base = { cwd: input.cwd, path: input.path };
      return entryOp<EntryPayload<"duplicateFileEntry">>({
        run: async () => ({
          ...base,
          duplicatedPath: await entryCall(fileSource(), "fs.entry.duplicate", base),
        }),
        failed: { ...base, duplicatedPath: null },
      });
    },
    deleteFileEntry(input) {
      const base = { cwd: input.cwd, path: input.path };
      return entryOp<EntryPayload<"deleteFileEntry">>({
        run: async () => {
          await fileSource().call("fs.entry.delete", base);
          return base;
        },
        failed: base,
      });
    },
    async requestDownloadToken(cwd, path, requestId = "") {
      try {
        const token = wireDownloadToken.parse(
          await fileSource().call("file.download_token", { cwd, path }),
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
        if (query.cwd) {
          if (query.includeFiles === false) return none;
          const paths = searchPaths.parse(
            await fileSource().call("file.search", {
              cwd: query.cwd,
              query: query.query,
              ...(query.matchMode === "suffix" ? { suffix: true } : {}),
              ...(query.limit ? { limit: query.limit } : {}),
            }),
          );
          return { ...none, entries: paths.map((path) => ({ path, kind: "file" as const })) };
        }
        if (query.includeDirectories === false) return none;
        const directories = suggestedDirectories
          .parse(
            await client.rustTopicSource().call("fs.suggest", {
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
