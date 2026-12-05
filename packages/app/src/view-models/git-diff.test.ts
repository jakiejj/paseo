import { describe, expect, it } from "vitest";
import { jjDiffParams, toParsedDiffFile } from "./git-diff";

describe("jjDiffParams", () => {
  const status = {
    working_copy: { parents: ["uoomulpzrvuwypwwuqpysstosunsptkq"] },
    trunk: { commit_id: "8227947cb3666a86fd27ad1d0e0b8f3d8fd1064c" },
  };

  it("maps the app's comparisons onto the working copy and trunk", () => {
    const worktree = { kind: "worktree" };
    // Uncommitted: the working-copy change against its parent.
    expect(jjDiffParams({ base: { kind: "rev", rev: "HEAD" }, head: worktree }, status)).toEqual(
      {},
    );
    // All changes: trunk against the working copy. The base is always trunk in jj.
    expect(
      jjDiffParams({ base: { kind: "rev", rev: "main" }, head: worktree, mergeBase: true }, status),
    ).toEqual({ from: "8227947cb3666a86fd27ad1d0e0b8f3d8fd1064c" });
    // Committed: trunk against the change under the working copy.
    expect(
      jjDiffParams(
        { base: { kind: "rev", rev: "main" }, head: { kind: "rev", rev: "HEAD" }, mergeBase: true },
        status,
      ),
    ).toEqual({
      from: "8227947cb3666a86fd27ad1d0e0b8f3d8fd1064c",
      to: "uoomulpzrvuwypwwuqpysstosunsptkq",
    });
    // There is no index: a staged comparison shows the working copy.
    expect(
      jjDiffParams({ base: { kind: "rev", rev: "x" }, head: { kind: "index" } }, status),
    ).toEqual({});
  });
});

describe("toParsedDiffFile", () => {
  const file = {
    path: "b.ts",
    old_path: "a.ts",
    status: "renamed",
    binary: false,
    additions: 1,
    deletions: 1,
    patch: "@@ -2,3 +2 @@\n context\n-old\n+new\n",
  };

  it("parses the patch into hunks", () => {
    expect(toParsedDiffFile(file)).toEqual({
      path: "b.ts",
      oldPath: "a.ts",
      isNew: false,
      isDeleted: false,
      additions: 1,
      deletions: 1,
      status: "ok",
      hunks: [
        {
          oldStart: 2,
          oldCount: 3,
          newStart: 2,
          newCount: 1,
          lines: [
            { type: "header", content: "@@ -2,3 +2 @@" },
            { type: "context", content: "context" },
            { type: "remove", content: "old" },
            { type: "add", content: "new" },
          ],
        },
      ],
    });
  });

  it("leaves binary and truncated files without hunks", () => {
    expect(toParsedDiffFile({ ...file, binary: true })).toMatchObject({
      status: "binary",
      hunks: [],
    });
    expect(toParsedDiffFile({ ...file, status: "added", truncated: true })).toMatchObject({
      status: "too_large",
      isNew: true,
      hunks: [],
    });
  });

  it("shows a conflicted file's markers as its diff", () => {
    const conflicted = {
      path: "app.txt",
      status: "modified",
      binary: false,
      additions: 8,
      deletions: 1,
      patch:
        "diff --git a/app.txt b/app.txt\n--- a/app.txt\n+++ b/app.txt\n@@ -1,3 +1,10 @@ a\n a\n-X\n+<<<<<<< conflict 1 of 1\n+B\n+>>>>>>> conflict 1 of 1 ends\n c\n",
      conflict: { sides: [{ label: "rebase destination", text: "a\nX\nc\n" }] },
    };
    const parsed = toParsedDiffFile(conflicted);
    expect(parsed.status).toBe("ok");
    expect(parsed.hunks[0]?.lines.map((line) => line.type)).toEqual([
      "header",
      "context",
      "remove",
      "add",
      "add",
      "add",
      "context",
    ]);
  });
});
