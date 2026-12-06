import { afterEach, describe, expect, it, vi } from "vitest";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";
import type { WireProject, WireWorkspace } from "@/subscriptions/wire";
import { readCheckoutStatus } from "./checkout-status-read.rust";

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
};
const main: WireWorkspace = {
  id: "w1",
  project_id: "p1",
  kind: "main",
  path: "/repo",
  title: "repo",
  bookmark: "main",
  archived: false,
  created_by_daemon: false,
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
    call: () => Promise.reject(new Error("no calls")),
  };
  subscriptions.setSource(host, source);
  const open = (topic: string) => subs.find((s) => s.topic === topic && !s.closed)!;
  return { subs, open };
}

const hosts: string[] = [];
afterEach(() => {
  for (const host of hosts.splice(0)) subscriptions.setSource(host, null);
});

const client = { getCheckoutStatus: vi.fn() };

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
    working_copies: ["w1"],
  };
}

describe("readCheckoutStatus (Rust)", () => {
  it("answers with the first jj.status and releases the topics", async () => {
    hosts.push("read-host-1");
    const fake = connect("read-host-1");
    const read = readCheckoutStatus(client, "read-host-1", "/repo/");
    fake.open("workspaces").handlers.snapshot([main], { resumed: false });
    fake.open("projects").handlers.snapshot([project], { resumed: false });
    fake.open("jj.status").handlers.snapshot(
      {
        workspace_id: "w1",
        op_id: "op1",
        working_copy: change("omqrpuxk", ["vurzpnst"]),
        stack: [],
        trunk: change("vurzpnst", []),
        files: [{ path: "a", status: "modified", conflict: false }],
        conflicts: [],
        stale: false,
        divergent: false,
      },
      { resumed: false },
    );
    await expect(read).resolves.toMatchObject({
      isGit: true,
      isDirty: true,
      currentBranch: "main",
    });
    await Promise.resolve();
    expect(fake.subs.every((s) => s.closed)).toBe(true);
    expect(client.getCheckoutStatus).not.toHaveBeenCalled();
  });

  it("rejects when no workspace is at the directory", async () => {
    hosts.push("read-host-2");
    const fake = connect("read-host-2");
    const read = readCheckoutStatus(client, "read-host-2", "/elsewhere");
    fake.open("workspaces").handlers.snapshot([main], { resumed: false });
    fake.open("projects").handlers.snapshot([project], { resumed: false });
    await expect(read).rejects.toThrow("No workspace at /elsewhere");
  });
});
