import { afterEach, describe, expect, it, vi } from "vitest";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";
import type { Change, WorkspaceJj } from "@/rust-v2/wire";
import type { WireProject, WireWorkspace } from "@/subscriptions/wire";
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
  jj: { colocated: true },
  created_at: 1,
  remote: "github.com/acme/repo",
};
const worktree: WireWorkspace = {
  id: "w2",
  project_id: "p1",
  kind: "added",
  path: "/wt/x",
  title: "x",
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

function change(id: string, overrides: Partial<Change> = {}): Change {
  return {
    change_id: id,
    short_change_id: id.slice(0, 1),
    commit_id: `${id}-commit`,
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

const hosts: string[] = [];
afterEach(() => {
  for (const host of hosts.splice(0)) subscriptions.setSource(host, null);
});

describe("watchCheckoutStatus", () => {
  it("holds the workspace's jj.status and maps each value", () => {
    hosts.push("jj-host-1");
    const fake = connect("jj-host-1");
    const seen: CheckoutStatus[] = [];
    const stop = watchCheckoutStatus("jj-host-1", "/wt/x/", {
      status: (s) => seen.push(s),
      missing: () => {},
    });
    fake.open("workspaces").handlers.snapshot([worktree], { resumed: false });
    fake.open("projects").handlers.snapshot([project], { resumed: false });
    const jj = fake.open("jj.status");
    expect(jj.params).toEqual({ workspace_id: "w2" });

    const status: WorkspaceJj = {
      workspace_id: "w2",
      op_id: "op1",
      working_copy: change("omqrpuxk", { parents: ["vurzpnst"] }),
      stack: [],
      trunk: change("vurzpnst", { bookmarks: ["develop"] }),
      files: [{ path: "a.ts", status: "modified", conflict: false }],
      conflicts: [],
      stale: false,
      divergent: false,
    };
    jj.handlers.snapshot(status, { resumed: false });
    expect(seen.at(-1)).toMatchObject({
      cwd: "/wt/x/",
      isGit: true,
      isPaseoOwnedWorktree: true,
      mainRepoRoot: "/repo",
      baseRef: "develop",
      comparisonBaseRef: "develop",
      currentBranch: null,
      isDirty: true,
      upstreamState: "none",
      aheadBehind: { ahead: 1, behind: 0 },
      remoteUrl: "https://github.com/acme/repo",
    });

    const colocated = seen.at(-1);
    fake
      .open("projects")
      .handlers.delta({ op: "upsert", item: { ...project, jj: undefined, git: true } });
    expect(seen.at(-1)).toEqual(colocated);
    jj.handlers.delta({ ...status, op_id: "op-no-branch-change", files: [] });
    expect(seen.at(-1)).toMatchObject({ currentBranch: null, isDirty: false });

    jj.handlers.delta({
      ...status,
      op_id: "op2",
      working_copy: change("kpqxywon", { parents: ["omqrpuxk"], empty: true }),
      stack: [change("omqrpuxk", { parents: ["vurzpnst"], description: "Fix it\n" })],
      files: [],
      bookmark: {
        name: "x",
        change_id: "omqrpuxk",
        conflict: false,
        remotes: [{ remote: "origin", change_id: "omqrpuxk", tracked: true, synced: true }],
      },
    });
    expect(seen.at(-1)).toMatchObject({
      isDirty: false,
      currentBranch: "x",
      upstreamState: "tracked",
      aheadBehind: { ahead: 1, behind: 0 },
    });

    stop();
    expect(fake.subs.every((s) => s.closed)).toBe(true);
  });

  it("reports a directory project as not a repo and a path with no workspace as missing", () => {
    hosts.push("jj-host-2");
    const fake = connect("jj-host-2");
    const seen: CheckoutStatus[] = [];
    let missing = 0;
    const stop = watchCheckoutStatus("jj-host-2", "/plain", {
      status: (s) => seen.push(s),
      missing: () => (missing += 1),
    });
    fake.open("workspaces").handlers.snapshot([], { resumed: false });
    fake.open("projects").handlers.snapshot([{ ...project, jj: undefined }], {
      resumed: false,
    });
    expect(missing).toBe(1);

    fake.open("workspaces").handlers.delta({
      op: "upsert",
      item: { ...worktree, id: "w9", kind: "main", path: "/plain" },
    });
    expect(seen.at(-1)).toMatchObject({ cwd: "/plain", isGit: false });
    expect(fake.subs.some((s) => s.topic === "jj.status")).toBe(false);
    stop();
  });

  it("reports a workspace jj cannot read as not a repo, so an archive can go on", () => {
    hosts.push("jj-host-3");
    const fake = connect("jj-host-3");
    const seen: CheckoutStatus[] = [];
    const stop = watchCheckoutStatus("jj-host-3", "/wt/x", {
      status: (s) => seen.push(s),
      missing: () => {},
    });
    fake.open("workspaces").handlers.snapshot([worktree], { resumed: false });
    fake.open("projects").handlers.snapshot([project], { resumed: false });
    expect(seen).toHaveLength(0);

    // The daemon refuses jj.status for a directory that is not (or no longer) a jj workspace.
    const refused = Object.assign(new Error("/wt/x is not a jj workspace any more"), {
      code: "failed_precondition",
    });
    fake.open("jj.status").handlers.closed(refused);
    expect(seen.at(-1)).toMatchObject({ cwd: "/wt/x", isGit: false });
    stop();
  });
});
