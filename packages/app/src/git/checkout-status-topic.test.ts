import { afterEach, describe, expect, it, vi } from "vitest";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";
import type { WireGitStatus, WireProject, WireWorkspace } from "@/subscriptions/wire";
import type { CheckoutStatus } from "@/view-models/git-status";
import { watchCheckoutStatus } from "./checkout-status-topic";

vi.mock("@/subscriptions/host-key", () => ({
  subscriptionHostKey: (serverId: string) => serverId,
}));

interface OpenSub {
  topic: string;
  params: unknown;
  handlers: TopicHandlers;
  closed: boolean;
}

const project: WireProject = {
  id: "p1",
  path: "/repo",
  name: "repo",
  git: true,
  created_at: 1,
  remote: "github.com/acme/repo",
};
const worktree: WireWorkspace = {
  id: "w2",
  project_id: "p1",
  kind: "worktree",
  path: "/wt/x",
  title: "x",
  branch: "x",
  base: "develop",
  archived: false,
  created_by_daemon: true,
  created_at: 1,
};

function connect(host: string) {
  const subs: OpenSub[] = [];
  const source: TopicSource = {
    subscribe(topic, params, handlers) {
      const sub: OpenSub = { topic, params, handlers, closed: false };
      subs.push(sub);
      return { close: () => (sub.closed = true) };
    },
    call: () => Promise.resolve(null),
  };
  subscriptions.setSource(host, source);
  const open = (topic: string) => subs.find((s) => s.topic === topic && !s.closed)!;
  return { subs, open };
}

const hosts: string[] = [];
afterEach(() => {
  for (const host of hosts.splice(0)) subscriptions.setSource(host, null);
});

describe("watchCheckoutStatus", () => {
  it("holds the workspace's git.status and maps each value", () => {
    hosts.push("git-host-1");
    const fake = connect("git-host-1");
    const seen: CheckoutStatus[] = [];
    const stop = watchCheckoutStatus("git-host-1", "/wt/x/", {
      status: (s) => seen.push(s),
      missing: () => {},
    });
    fake.open("workspaces").handlers.snapshot([worktree], { resumed: false });
    fake.open("projects").handlers.snapshot([project], { resumed: false });
    const git = fake.open("git.status");
    expect(git.params).toEqual({ workspace_id: "w2" });

    const status: WireGitStatus = {
      branch: "x",
      ahead: 0,
      behind: 0,
      files: [{ path: "a.ts", index: " ", worktree: "M" }],
    };
    git.handlers.snapshot(status, { resumed: false });
    expect(seen.at(-1)).toMatchObject({
      cwd: "/wt/x/",
      isGit: true,
      isPaseoOwnedWorktree: true,
      mainRepoRoot: "/repo",
      baseRef: "develop",
      comparisonBaseRef: "develop",
      currentBranch: "x",
      isDirty: true,
      upstreamState: "none",
      aheadBehind: null,
      remoteUrl: "https://github.com/acme/repo",
    });

    git.handlers.delta({
      ...status,
      upstream: "origin/x",
      ahead: 2,
      behind: 1,
      base: { ref: "develop", ahead: 3, behind: 0 },
      files: [],
    });
    expect(seen.at(-1)).toMatchObject({
      isDirty: false,
      upstreamRef: "refs/remotes/origin/x",
      upstreamState: "tracked",
      aheadBehind: { ahead: 3, behind: 0 },
      aheadOfOrigin: 2,
      behindOfOrigin: 1,
      comparisonBaseRef: "origin/x",
    });

    stop();
    expect(fake.subs.every((s) => s.closed)).toBe(true);
  });

  it("reports a directory project as not git and a path with no workspace as missing", () => {
    hosts.push("git-host-2");
    const fake = connect("git-host-2");
    const seen: CheckoutStatus[] = [];
    let missing = 0;
    const stop = watchCheckoutStatus("git-host-2", "/plain", {
      status: (s) => seen.push(s),
      missing: () => (missing += 1),
    });
    fake.open("workspaces").handlers.snapshot([], { resumed: false });
    fake.open("projects").handlers.snapshot([{ ...project, git: false }], { resumed: false });
    expect(missing).toBe(1);

    fake.open("workspaces").handlers.delta({
      op: "upsert",
      item: { ...worktree, id: "w9", kind: "main", path: "/plain" },
    });
    expect(seen.at(-1)).toMatchObject({ cwd: "/plain", isGit: false });
    expect(fake.subs.some((s) => s.topic === "git.status")).toBe(false);
    stop();
  });
});
