import { z } from "zod";
import type {
  FileContent,
  Chunk,
  DownloadToken,
  FileListEntry as Entry,
} from "../../client-ts/src/generated/types";
/** `file.read`, and the `fs.file` topic's snapshot and deltas: `text` for UTF-8, else `base64`. */
export const wireFileContent = z.object({
  revision: z.string().optional(),
  not_modified: z.boolean().optional(),
  text: z.string().optional(),
  base64: z.string().optional(),
  size: z.number(),
  binary: z.boolean(),
  /** ms since the epoch. */
  mtime: z.number(),
}) satisfies z.ZodType<FileContent>;
export type WireFileContent = z.infer<typeof wireFileContent>;

/** A `file.list` entry, also what `fs.entry.*` answer with. `path` is workspace-relative. */
export const wireFileEntry = z.object({
  name: z.string(),
  path: z.string(),
  /** `file`, `dir` or `symlink`. */
  kind: z.string(),
  size: z.number(),
  mtime: z.number(),
}) satisfies z.ZodType<Entry>;
export type WireFileEntry = z.infer<typeof wireFileEntry>;

/** A `file.download` chunk. */
export const wireFileChunk = z.object({
  revision: z.string().optional(),
  base64: z.string(),
  offset: z.number(),
  size: z.number(),
  eof: z.boolean(),
  mtime: z.number(),
}) satisfies z.ZodType<Chunk>;

export const wireDownloadToken = z.object({
  token: z.string(),
  file_name: z.string(),
  mime_type: z.string(),
  size: z.number(),
}) satisfies z.ZodType<Pick<DownloadToken, "token" | "file_name" | "mime_type" | "size">>;

const IMAGE_MIME: Record<string, string> = {
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  webp: "image/webp",
  bmp: "image/bmp",
  ico: "image/x-icon",
  svg: "image/svg+xml",
};

/** The daemon reports text or not; images are told apart by extension. */
export function binaryMime(path: string): string {
  return (
    IMAGE_MIME[path.slice(path.lastIndexOf(".") + 1).toLowerCase()] ?? "application/octet-stream"
  );
}

function isText(content: WireFileContent): boolean {
  return !content.binary;
}

export function fileMime(content: WireFileContent, path: string): string {
  return isText(content) ? "text/plain" : binaryMime(path);
}

export function binaryKind(mime: string) {
  return mime.startsWith("image/") ? "image" : "binary";
}

export function fileKind(content: WireFileContent, mime: string) {
  return isText(content) ? "text" : binaryKind(mime);
}

export function isoTime(ms: number): string {
  return new Date(ms).toISOString();
}
