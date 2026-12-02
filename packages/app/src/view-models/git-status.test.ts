import { describe, expect, it } from "vitest";
import type { WireGitStatus, WireProject, WireWorkspace } from "@/subscriptions/wire";
import { toCheckoutStatus } from "./git-status";

const project: WireProject = { id: "p1", path: "/repo", name: "repo", git: true, created_at: 1 };
const main: WireWorkspace = {
  id: "w1",
  project_id: "p1",
  kind: "main",
  path: "/repo",
  title: "repo",
  branch: "feat",
  archived: false,
  created_by_daemon: false,
  created_at: 1,
};

describe("toCheckoutStatus", () => {
  it("maps git.status base and a tracked upstream", () => {
    const status: WireGitStatus = {
      branch: "feat",
      upstream: "origin/feat",
      ahead: 1,
      behind: 2,
      base: { ref: "develop", ahead: 5, behind: 3 },
      files: [],
    };
    expect(toCheckoutStatus("/repo", status, main, project)).toMatchObject({
      baseRef: "develop",
      aheadBehind: { ahead: 5, behind: 3 },
      aheadOfOrigin: 1,
      behindOfOrigin: 2,
      upstreamState: "tracked",
      upstreamRef: "refs/remotes/origin/feat",
    });
  });

  it("drops the counts of a deleted upstream", () => {
    const status: WireGitStatus = {
      branch: "feat",
      upstream: "origin/feat",
      upstream_gone: true,
      ahead: 0,
      behind: 0,
      files: [],
    };
    expect(toCheckoutStatus("/repo", status, main, project)).toMatchObject({
      upstreamState: "gone",
      upstreamRef: null,
      aheadBehind: null,
      aheadOfOrigin: null,
    });
  });

  it("compares a worktree without an upstream against its base branch", () => {
    const worktree: WireWorkspace = {
      ...main,
      id: "w2",
      kind: "worktree",
      path: "/wt/x",
      branch: "x",
      base: "develop",
    };
    const status: WireGitStatus = { branch: "x", ahead: 0, behind: 0, files: [] };
    expect(toCheckoutStatus("/wt/x", status, worktree, project)).toMatchObject({
      isPaseoOwnedWorktree: true,
      baseRef: "develop",
      comparisonBaseRef: "develop",
    });
    expect(toCheckoutStatus("/repo", status, main, project)).toMatchObject({
      comparisonBaseRef: null,
    });
  });
});
