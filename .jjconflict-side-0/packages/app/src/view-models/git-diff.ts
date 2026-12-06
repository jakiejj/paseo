// A diff from the Rust daemon's `jj.diff`: the params for the app's comparisons, and its files as
// the diff panel's parsed files. A conflicted file's patch carries jj's conflict markers.

import type { ParsedDiffFile } from "@getpaseo/protocol/messages";
import type { JjDiffFile } from "@/rust-v2/wire";

type DiffHunk = ParsedDiffFile["hunks"][number];

/** What the app compares; the old client's `observeDiff` input. */
export interface DiffCompare {
  base: { kind: string; rev?: string };
  head: { kind: string; rev?: string };
  mergeBase?: boolean;
}

/** What jjDiffParams reads from `jj.status`. */
export interface DiffStatus {
  working_copy: { parents: readonly string[] };
  trunk: { commit_id: string };
}

/**
 * `jj.diff` params for one of the app's comparisons. The stack always starts at trunk, so the
 * comparison's base ref is read as trunk, and there is no index.
 * - uncommitted (HEAD vs worktree) and staged: the working-copy change against its parent.
 * - all (base vs worktree): trunk against the working copy.
 * - committed (base..HEAD): trunk against the change under the working copy.
 */
export function jjDiffParams(
  compare: DiffCompare,
  status: DiffStatus,
): { from?: string; to?: string } {
  if (compare.head.kind === "index") return {};
  const rev = compare.base.kind === "rev" ? compare.base.rev : undefined;
  if (!rev || rev === "HEAD") return {};
  const from = status.trunk.commit_id;
  if (compare.head.kind !== "rev") return { from };
  const parent = status.working_copy.parents[0];
  return parent ? { from, to: parent } : { from };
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

function fileStatus(file: JjDiffFile): ParsedDiffFile["status"] {
  if (file.binary) return "binary";
  return file.truncated ? "too_large" : "ok";
}

export function toParsedDiffFile(file: JjDiffFile): ParsedDiffFile {
  const status = fileStatus(file);
  return {
    path: file.path,
    ...(file.old_path ? { oldPath: file.old_path } : {}),
    isNew: file.status === "added",
    isDeleted: file.status === "deleted",
    additions: file.additions,
    deletions: file.deletions,
    hunks: status === "ok" ? parseHunks(file.patch) : [],
    status,
  };
}
