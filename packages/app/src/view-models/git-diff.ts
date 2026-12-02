// A checkout diff from the Rust daemon's `git.diff`: the params for the app's comparisons, and its
// files as the diff panel's parsed files.

import type { ParsedDiffFile } from "@getpaseo/protocol/messages";
import type { WireDiffFile } from "@/subscriptions/wire";

type DiffHunk = ParsedDiffFile["hunks"][number];

/** What the app compares; the old client's `observeDiff` input. */
export interface DiffCompare {
  base: { kind: string; rev?: string };
  head: { kind: string; rev?: string };
  mergeBase?: boolean;
}

/**
 * `git.diff` params for one comparison. A diff that ends at the working tree lists untracked
 * files too.
 * - uncommitted (HEAD vs worktree): no base.
 * - base (merge-base..HEAD): `base...HEAD`, committed changes only.
 * - all (base vs worktree): `base`, from the merge-base when asked.
 */
export function diffParams(compare: DiffCompare): {
  base?: string;
  staged?: true;
  merge_base?: true;
} {
  if (compare.head.kind === "index") return { staged: true };
  const rev = compare.base.kind === "rev" ? compare.base.rev : undefined;
  if (compare.head.kind === "rev") {
    const head = compare.head.rev || "HEAD";
    if (!rev) return { base: head };
    return { base: compare.mergeBase ? `${rev}...${head}` : `${rev}..${head}` };
  }
  if (!rev || rev === "HEAD") return {};
  return compare.mergeBase ? { base: rev, merge_base: true } : { base: rev };
}

/** The hunks of one file's unified diff. */
export function parseHunks(patch: string): DiffHunk[] {
  const hunks: DiffHunk[] = [];
  let current: DiffHunk | null = null;
  for (const line of patch.split("\n")) {
    const m = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/.exec(line);
    if (m) {
      current = {
        oldStart: Number(m[1]),
        oldCount: m[2] === undefined ? 1 : Number(m[2]),
        newStart: Number(m[3]),
        newCount: m[4] === undefined ? 1 : Number(m[4]),
        lines: [{ type: "header", content: line }],
      };
      hunks.push(current);
      continue;
    }
    if (!current) continue;
    if (line.startsWith("+")) current.lines.push({ type: "add", content: line.slice(1) });
    else if (line.startsWith("-")) current.lines.push({ type: "remove", content: line.slice(1) });
    else if (line.startsWith(" ")) current.lines.push({ type: "context", content: line.slice(1) });
  }
  return hunks;
}

function fileStatus(file: WireDiffFile): ParsedDiffFile["status"] {
  if (file.binary) return "binary";
  return file.truncated ? "too_large" : "ok";
}

export function toParsedDiffFile(file: WireDiffFile): ParsedDiffFile {
  const status = fileStatus(file);
  return {
    path: file.path,
    ...(file.old_path ? { oldPath: file.old_path } : {}),
    isNew: file.status === "added" || file.status === "untracked",
    isDeleted: file.status === "deleted",
    additions: file.additions,
    deletions: file.deletions,
    hunks: status === "ok" ? parseHunks(file.patch) : [],
    status,
  };
}
