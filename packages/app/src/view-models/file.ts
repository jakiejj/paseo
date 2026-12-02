// Files as the app shows them, mapped from the Rust daemon's `file.*` and `fs.file` wire shapes
// (D10 stage 2). The TypeScript daemon's client returns the same shapes itself.

import type { FileReadResult } from "@getpaseo/client/internal/daemon-client";
import { base64Decode } from "@/rust-host/et/bytes";
import type { FileStat } from "@/file-panels/file/handle";
import type { DirectoryListing } from "@/host-files/operations";
import type { WireFileContent, WireFileEntry } from "@/subscriptions/wire";

type FileKind = FileReadResult["kind"];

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
  return typeof content.text === "string";
}

function fileMime(content: WireFileContent, path: string): string {
  return isText(content) ? "text/plain" : binaryMime(path);
}

export function binaryKind(mime: string): FileKind {
  return mime.startsWith("image/") ? "image" : "binary";
}

function fileKind(content: WireFileContent, mime: string): FileKind {
  return isText(content) ? "text" : binaryKind(mime);
}

export function isoTime(ms: number): string {
  return new Date(ms).toISOString();
}

export function toDirectoryListing(
  path: string,
  entries: readonly WireFileEntry[],
): DirectoryListing {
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
export function toFileReadResult(input: {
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

/** The stat a file panel is chosen by; `path` tells images apart. */
export function toFileStat(path: string, content: WireFileContent): FileStat {
  const mime = fileMime(content, path);
  return {
    status: "ready",
    size: content.size,
    modifiedAt: isoTime(content.mtime),
    kind: fileKind(content, mime),
    mimeType: mime,
  };
}
