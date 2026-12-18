import { createClientCommands } from "../../../../rust/app-adapter/src/client-commands";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";
import type { WireTerminal } from "@/subscriptions/wire";
import type { TerminalDirectoryPayload } from "./directory";
import { createHostTerminal } from "./commands";
import { listTerminalDirectory, observeTerminalDirectory } from "./directory.rust";

vi.mock("@/subscriptions/host-key", () => ({
  subscriptionHostKey: (serverId: string) => serverId,
}));

interface OpenSub {
  topic: string;
  handlers: TopicHandlers;
  closed: boolean;
}

function terminal(id: string, workspaceId: string): WireTerminal {
  return {
    id,
    workspace_id: workspaceId,
    title: id,
    cols: 80,
    rows: 24,
    running: true,
    created_at: 1,
  };
}

function workspace(id: string, path: string) {
  return {
    id,
    project_id: "p1",
    kind: "main",
    path,
    title: id,
    archived: false,
    created_by_daemon: false,
    created_at: 1,
  };
}

function connect(hostId: string, call: TopicSource["call"] = () => Promise.resolve(null)) {
  const subs: OpenSub[] = [];
  const source: TopicSource = {
    subscribe(topic, _params, handlers) {
      const sub: OpenSub = { topic, handlers, closed: false };
      subs.push(sub);
      return { close: () => (sub.closed = true) };
    },
    call,
  };
  subscriptions.setSource(hostId, source);
  const open = (topic: string) => subs.find((s) => s.topic === topic && !s.closed);
  const snapshotAll = () => {
    open("terminals")!.handlers.snapshot([terminal("t1", "w1"), terminal("t2", "w2")], {
      resumed: false,
    });
    open("workspaces")!.handlers.snapshot([workspace("w1", "/repo"), workspace("w2", "/other")], {
      resumed: false,
    });
    open("attention")!.handlers.snapshot([], { resumed: false });
  };
  return { subs, open, snapshotAll, source };
}

const hosts: string[] = [];
function hostForTest(name: string): string {
  hosts.push(name);
  return name;
}

function allSubscriptionsClosed(subs: readonly OpenSub[]): boolean {
  return subs.every((sub) => sub.closed);
}

afterEach(() => {
  for (const name of hosts.splice(0)) subscriptions.setSource(name, null);
});

const ids = (payload: TerminalDirectoryPayload) => payload.terminals.map((t) => t.id);

describe("observeTerminalDirectory", () => {
  it("lists the scope's terminals once every topic loads, then on each change", async () => {
    const fake = connect(hostForTest("dir-1"));
    const seen: TerminalDirectoryPayload[] = [];
    const error = vi.fn();
    const release = observeTerminalDirectory(
      {} as never,
      { serverId: "dir-1", cwd: "/repo" },
      { terminals: (payload) => seen.push(payload), error },
    );
    expect(fake.subs.map((s) => s.topic).sort()).toEqual(["attention", "terminals", "workspaces"]);
    expect(seen).toEqual([]);
    fake.snapshotAll();
    await vi.waitFor(() => expect(seen).toHaveLength(1));
    expect(seen[0]).toMatchObject({ cwd: "/repo" });
    expect(ids(seen[0])).toEqual(["t1"]);

    fake.open("terminals")!.handlers.delta({ op: "upsert", item: terminal("t3", "w1") });
    await vi.waitFor(() => expect(seen).toHaveLength(2));
    expect(ids(seen[1])).toEqual(["t1", "t3"]);
    expect(error).not.toHaveBeenCalled();

    release();
    await vi.waitFor(() => expect(allSubscriptionsClosed(fake.subs)).toBe(true));
  });

  it("lists every terminal without a scope, and none for a path no workspace has", async () => {
    const fake = connect(hostForTest("dir-2"));
    const all: TerminalDirectoryPayload[] = [];
    const none: TerminalDirectoryPayload[] = [];
    const releaseAll = observeTerminalDirectory(
      {} as never,
      { serverId: "dir-2" },
      { terminals: (payload) => all.push(payload), error: () => {} },
    );
    const releaseNone = observeTerminalDirectory(
      {} as never,
      { serverId: "dir-2", cwd: "/nowhere" },
      { terminals: (payload) => none.push(payload), error: () => {} },
    );
    fake.snapshotAll();
    await vi.waitFor(() => expect(all).toHaveLength(1));
    await vi.waitFor(() => expect(none).toHaveLength(1));
    expect(ids(all[0])).toEqual(["t1", "t2"]);
    expect(ids(none[0])).toEqual([]);
    releaseAll();
    releaseNone();
  });
});

describe("listTerminalDirectory", () => {
  it("waits for the topics, lists by workspace id, then lets them go", async () => {
    const fake = connect(hostForTest("dir-3"));
    const listed = listTerminalDirectory({} as never, { serverId: "dir-3", workspaceId: "w2" });
    fake.snapshotAll();
    const payload = await listed;
    expect(payload.terminals.map((t) => [t.id, t.cwd])).toEqual([["t2", "/other"]]);
    expect(payload.requestId).toMatch(/^terminal-directory-/);
    await vi.waitFor(() => expect(allSubscriptionsClosed(fake.subs)).toBe(true));
  });
});

describe("createHostTerminal", () => {
  // The workspace screen refetches the list as soon as the create resolves. When the list lacked
  // the new terminal, its focused tab closed and came back unfocused once the topic caught up.
  it("lists the new terminal before the create resolves, ahead of the topic's own delta", async () => {
    const fake = connect(hostForTest("dir-4"), (method) =>
      Promise.resolve(method === "terminal.create" ? terminal("t3", "w1") : null),
    );
    const release = observeTerminalDirectory(
      {} as never,
      { serverId: "dir-4", cwd: "/repo" },
      { terminals: () => {}, error: () => {} },
    );
    fake.snapshotAll();
    const client = createClientCommands(
      () => fake.source,
      () => "r",
      () => true,
    );
    const created = await createHostTerminal(client, {
      serverId: "dir-4",
      cwd: "/repo",
      workspaceId: "w1",
    });
    expect(created.terminal?.id).toBe("t3");
    const payload = await listTerminalDirectory({} as never, { serverId: "dir-4", cwd: "/repo" });
    expect(ids(payload)).toEqual(["t1", "t3"]);
    release();
  });
});
