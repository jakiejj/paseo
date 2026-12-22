import { describe, expect, it } from "vitest";
import type { Change, WorkspaceJj } from "@/rust-v2/wire";
import type { WireProject, WireWorkspace } from "@/subscriptions/wire";
import { toCheckoutStatus, trunkName } from "./git-status";

const project: WireProject = {
  id: "p1",
  path: "/repo",
  name: "repo",
  jj: { colocated: true },
  created_at: 1,
  remote: "github.com/acme/repo",
};
const main: WireWorkspace = {
  id: "w1",
  project_id: "p1",
  kind: "main",
  path: "/repo",
  title: "repo",
  archived: false,
  created_by_daemon: false,
  created_at: 1,
};
const added: WireWorkspace = {
  ...main,
  id: "w2",
  kind: "added",
  path: "/wt/x",
  title: "x",
  created_by_daemon: true,
  bookmark: "x",
};

function change(id: string, overrides: Partial<Change> = {}): Change {
  return {
    change_id: id,
    short_change_id: id.slice(0, 1),
    commit_id: `${id}0000`,
    parents: [],
    description: "",
    author: { name: "Dev", email: "dev@example.com", at: 0 },
    empty: false,
    conflict: false,
    divergent: false,
    immutable: false,
    conflicted_paths: [],
    bookmarks: [],
    working_copies: [],
    ...overrides,
  };
}

const trunk = change("vurzpnst", { bookmarks: ["main"], immutable: true });

function status(overrides: Partial<WorkspaceJj> = {}): WorkspaceJj {
  return {
    workspace_id: "w1",
    op_id: "op",
    working_copy: change("omqrpuxk", { parents: ["uoomulpz"] }),
    stack: [
      change("uoomulpz", { parents: ["rxnynknp"], description: "Update README\n" }),
      change("rxnynknp", { parents: [trunk.change_id], description: "Fix flaky test\n" }),
    ],
    trunk,
    files: [{ path: "wip.txt", status: "added", conflict: false }],
    conflicts: [],
    stale: false,
    divergent: false,
    ...overrides,
  };
}

describe("trunkName", () => {
  it("names trunk by its bookmark, else by the revset", () => {
    expect(trunkName(trunk)).toBe("main");
    expect(trunkName(change("zzzzzzzz"))).toBe("trunk()");
  });
});

describe("toCheckoutStatus", () => {
  it("maps the stack against trunk", () => {
    expect(toCheckoutStatus("/repo", status(), main, project)).toMatchObject({
      isGit: true,
      isPaseoOwnedWorktree: false,
      repoRoot: "/repo",
      mainRepoRoot: "/repo",
      currentBranch: null,
      isDirty: true,
      baseRef: "main",
      comparisonBaseRef: "main",
      aheadBehind: { ahead: 3, behind: 0 },
      upstreamState: "none",
      upstreamRef: null,
      hasRemote: true,
      remoteUrl: "https://github.com/acme/repo",
    });
  });

  it("names the workspace's bookmark as the current branch", () => {
    const bookmark = {
      name: "x",
      change_id: "uoomulpz",
      conflict: false,
      remotes: [{ remote: "origin", change_id: "uoomulpz", tracked: true, synced: true }],
    };
    expect(toCheckoutStatus("/wt/x", status({ bookmark }), added, project)).toMatchObject({
      isPaseoOwnedWorktree: true,
      mainRepoRoot: "/repo",
      repoRoot: "/wt/x",
      currentBranch: "x",
      baseRef: "main",
      upstreamState: "tracked",
    });
    // Before the first push the bookmark only exists on the workspace.
    expect(toCheckoutStatus("/wt/x", status(), added, project)).toMatchObject({
      currentBranch: "x",
      upstreamState: "none",
    });
  });

  it("is clean with nothing in the working copy", () => {
    const clean = status({ files: [], stack: [], working_copy: change("o", { empty: true }) });
    expect(toCheckoutStatus("/repo", clean, main, project)).toMatchObject({
      isDirty: false,
      aheadBehind: { ahead: 0, behind: 0 },
    });
  });

  it("reports a directory outside a jj repo as not a checkout", () => {
    expect(toCheckoutStatus("/tmp/x", null, main, undefined)).toMatchObject({
      isGit: false,
      repoRoot: null,
      currentBranch: null,
    });
  });
});

it("shows the observed branch of a managed Git checkout without a jj status", () => {
  const managed = { ...main, project_id: "", local_checkout: { branch: "main" } };
  expect(toCheckoutStatus(managed.path, null, managed, undefined)).toMatchObject({
    isGit: true,
    repoRoot: managed.path,
    isPaseoOwnedWorktree: false,
    currentBranch: "main",
  });
});
