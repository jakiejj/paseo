import type { DiffState } from "@getpaseo/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";
import type { WireWorkspace } from "@/subscriptions/wire";
import { observeCheckoutDiff } from "./checkout-diff-observation.rust";

vi.mock("@/subscriptions/host-key", () => ({
  subscriptionHostKey: (serverId: string) => serverId,
}));

interface OpenSub {
  topic: string;
  params: unknown;
  handlers: TopicHandlers;
  closed: boolean;
}

const worktree: WireWorkspace = {
  id: "w2",
  project_id: "p1",
  kind: "added",
  path: "/wt/x",
  title: "x",
  bookmark: "x",
  archived: false,
  created_by_daemon: true,
  created_at: 1,
};

const patch = "@@ -1 +1,2 @@\n-a\n+b\n+c\n";

function connect(host: string) {
  const subs: OpenSub[] = [];
  const calls: { method: string; params: unknown }[] = [];
  const source: TopicSource = {
    subscribe(topic, params, handlers) {
      const sub: OpenSub = { topic, params, handlers, closed: false };
      subs.push(sub);
      return { close: () => (sub.closed = true) };
    },
    async call(method, params) {
      calls.push({ method, params });
      return {
        files: [
          { path: "a.ts", status: "modified", binary: false, additions: 2, deletions: 1, patch },
        ],
      };
    },
  };
  subscriptions.setSource(host, source);
  const client = { rustTopicSource: () => source, observeDiff: vi.fn() };
  const open = (topic: string) => subs.find((s) => s.topic === topic && !s.closed)!;
  return { subs, calls, client, open };
}

const hosts: string[] = [];
afterEach(() => {
  for (const host of hosts.splice(0)) subscriptions.setSource(host, null);
});

function change(id: string, parents: string[]) {
  return {
    change_id: id,
    short_change_id: id.slice(0, 1),
    commit_id: `${id}-commit`,
    parents,
    description: "",
    author: { name: "Dev", email: "dev@example.com", at: 0 },
    empty: false,
    conflict: false,
    divergent: false,
    immutable: false,
    conflicted_paths: [],
    bookmarks: [],
    working_copies: [],
  };
}

const status = (files: number) => ({
  workspace_id: "w2",
  op_id: `op${files}`,
  working_copy: change("omqrpuxk", ["uoomulpz"]),
  stack: [change("uoomulpz", ["vurzpnst"])],
  trunk: { ...change("vurzpnst", []), bookmarks: ["main"] },
  files: Array.from({ length: files }, (_, i) => ({
    path: `f${i}`,
    status: "modified",
    conflict: false,
  })),
  conflicts: [],
  stale: false,
  divergent: false,
});

describe("observeCheckoutDiff (Rust)", () => {
  it("diffs on the first jj.status and again on each change", async () => {
    hosts.push("diff-host-1");
    const fake = connect("diff-host-1");
    const seen: DiffState[] = [];
    const stop = observeCheckoutDiff(
      fake.client,
      "diff-host-1",
      {
        cwd: "/wt/x/",
        base: { kind: "rev", rev: "main" },
        head: { kind: "worktree" },
        mergeBase: true,
      },
      { diff: (state) => seen.push(state), error: (error) => expect.fail(String(error)) },
    );
    fake.open("workspaces").handlers.snapshot([worktree], { resumed: false });
    const jj = fake.open("jj.status");
    expect(jj.params).toEqual({ workspace_id: "w2" });
    jj.handlers.snapshot(status(1), { resumed: false });
    await vi.waitFor(() => expect(seen).toHaveLength(1));
    expect(fake.calls[0]).toEqual({
      method: "jj.diff",
      params: { workspace_id: "w2", from: "vurzpnst-commit" },
    });
    expect(seen[0]).toMatchObject({
      phase: "ready",
      revision: 1,
      files: [{ path: "a.ts", additions: 2, deletions: 1, status: "ok" }],
    });

    jj.handlers.delta(status(2));
    await vi.waitFor(() => expect(seen).toHaveLength(2));
    expect(seen[1]).toMatchObject({ revision: 2 });

    stop();
    expect(fake.subs.every((s) => s.closed)).toBe(true);
    expect(fake.client.observeDiff).not.toHaveBeenCalled();
  });

  it("drops a replaced checkout's in-flight diff and coalesces duplicate operations", async () => {
    const host = "diff-replaced";
    hosts.push(host);
    const fake = connect(host);
    const source = fake.client.rustTopicSource();
    let release: () => void = () => {};
    const first = new Promise<void>((resolve) => {
      release = resolve;
    });
    const call = vi.spyOn(source, "call").mockImplementationOnce(async () => {
      await first;
      throw new Error("removed");
    });
    const seen: DiffState[] = [];
    const stop = observeCheckoutDiff(
      fake.client,
      host,
      {
        cwd: worktree.path,
        base: { kind: "rev", rev: "HEAD" },
        head: { kind: "worktree" },
        mergeBase: false,
      },
      { diff: (s) => seen.push(s), error: (e) => expect.fail(String(e)) },
    );
    const directory = fake.open("workspaces").handlers;
    directory.snapshot([worktree], { resumed: false });
    const old = fake.open("jj.status").handlers;
    old.snapshot(status(1), { resumed: false });
    const replacement = { ...worktree, id: "w3" };
    directory.snapshot([replacement], { resumed: false });
    const next = fake.open("jj.status").handlers;
    next.snapshot({ ...status(1), workspace_id: "w3" }, { resumed: false });
    next.delta({ ...status(2), workspace_id: "w3" });
    release();
    await vi.waitFor(() => expect(seen).toHaveLength(1));
    expect(call.mock.calls).toEqual([
      ["jj.diff", { workspace_id: "w2" }],
      ["jj.diff", { workspace_id: "w3" }],
    ]);
    next.delta({ ...status(2), workspace_id: "w3" });
    directory.delta({ op: "upsert", item: { ...worktree, path: "/elsewhere" } });
    old.delta(status(3));
    expect(call).toHaveBeenCalledTimes(2);
    next.delta({ ...status(2), workspace_id: "w3", op_id: "next-op" });
    await vi.waitFor(() => expect(seen).toHaveLength(2));
    stop();
  });

  it("ends with an error outside a jj repo", () => {
    hosts.push("diff-host-2");
    const fake = connect("diff-host-2");
    const errors: unknown[] = [];
    observeCheckoutDiff(
      fake.client,
      "diff-host-2",
      {
        cwd: "/wt/x",
        base: { kind: "rev", rev: "HEAD" },
        head: { kind: "worktree" },
        mergeBase: false,
      },
      { diff: () => expect.fail("no diff"), error: (error) => errors.push(error) },
    );
    fake.open("workspaces").handlers.snapshot([worktree], { resumed: false });
    fake
      .open("jj.status")
      .handlers.closed(Object.assign(new Error("not a jj repo"), { code: "bad_request" }));
    expect(errors).toHaveLength(1);
    // The daemon ended jj.status; the workspaces topic is released.
    expect(fake.open("workspaces")).toBeUndefined();
  });
});
