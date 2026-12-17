import type { FileStat } from "@/file-panels/file/handle";
import type { WireFileContent } from "@/subscriptions/wire";
import { fileMime, fileKind, isoTime } from "../../../../rust/app-adapter/src/file-wire";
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
