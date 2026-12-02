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
  kind: "worktree",
  path: "/wt/x",
  title: "x",
  branch: "x",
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

const status = (files: number) => ({
  branch: "x",
  ahead: 0,
  behind: 0,
  files: Array.from({ length: files }, (_, i) => ({ path: `f${i}`, index: " ", worktree: "M" })),
});

describe("observeCheckoutDiff (Rust)", () => {
  it("diffs on the first git.status and again on each change", async () => {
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
    const git = fake.open("git.status");
    expect(git.params).toEqual({ workspace_id: "w2" });
    git.handlers.snapshot(status(1), { resumed: false });
    await vi.waitFor(() => expect(seen).toHaveLength(1));
    expect(fake.calls[0]).toEqual({
      method: "git.diff",
      params: { workspace_id: "w2", base: "main", merge_base: true },
    });
    expect(seen[0]).toMatchObject({
      phase: "ready",
      revision: 1,
      files: [{ path: "a.ts", additions: 2, deletions: 1, status: "ok" }],
    });

    git.handlers.delta(status(2));
    await vi.waitFor(() => expect(seen).toHaveLength(2));
    expect(seen[1]).toMatchObject({ revision: 2 });

    stop();
    expect(fake.subs.every((s) => s.closed)).toBe(true);
    expect(fake.client.observeDiff).not.toHaveBeenCalled();
  });

  it("ends with an error outside a git checkout", () => {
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
      .open("git.status")
      .handlers.closed(Object.assign(new Error("not git"), { code: "bad_request" }));
    expect(errors).toHaveLength(1);
    // The daemon ended git.status; the workspaces topic is released.
    expect(fake.open("workspaces")).toBeUndefined();
  });
});
