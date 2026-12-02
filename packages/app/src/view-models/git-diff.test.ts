import { describe, expect, it } from "vitest";
import { diffParams, toParsedDiffFile } from "./git-diff";

describe("diffParams", () => {
  it("maps the app's three comparisons", () => {
    const head = { kind: "worktree" };
    expect(diffParams({ base: { kind: "rev", rev: "HEAD" }, head })).toEqual({});
    expect(diffParams({ base: { kind: "rev", rev: "main" }, head, mergeBase: true })).toEqual({
      base: "main",
      merge_base: true,
    });
    expect(
      diffParams({
        base: { kind: "rev", rev: "main" },
        head: { kind: "rev", rev: "HEAD" },
        mergeBase: true,
      }),
    ).toEqual({ base: "main...HEAD" });
    expect(diffParams({ base: { kind: "rev", rev: "x" }, head: { kind: "index" } })).toEqual({
      staged: true,
    });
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
    expect(toParsedDiffFile({ ...file, status: "untracked", truncated: true })).toMatchObject({
      status: "too_large",
      isNew: true,
      hunks: [],
    });
  });
});
