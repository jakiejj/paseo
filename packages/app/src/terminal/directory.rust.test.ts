import type { Methods } from "../../../../rust/client-ts/src/generated/api";
import { createClientCommands } from "../../../../rust/app-adapter/src/client-commands";
import type { CommandSource } from "../../../../rust/app-adapter/src/client-commands";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";
import type { WireTerminal } from "@/subscriptions/wire";
import { createWorkspaceLayoutStore, findPaneById } from "@/stores/workspace-layout-store";
import { listTerminalDirectory as listTs, type TerminalDirectoryPayload } from "./directory";
import { createHostTerminal, killHostTerminal } from "./commands";
import { listTerminalDirectory, observeTerminalDirectory } from "./directory.rust";

vi.mock("@/subscriptions/host-key", () => ({
  subscriptionHostKey: (serverId: string) => serverId,
}));

interface OpenSub {
  topic: string;
  handlers: TopicHandlers;
  closed: boolean;
}

function terminal(id: string, workspaceId: string) {
  return {
    id,
    workspace_id: workspaceId,
    title: id,
    cols: 80,
    rows: 24,
    running: true,
    created_at: 1,
  } satisfies WireTerminal;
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

function commands(source: TopicSource) {
  function call<M extends Parameters<CommandSource["call"]>[0]>(
    method: M,
    params: Methods[M]["params"],
  ): Promise<Methods[M]["result"]>;
  function call(method: string, params: unknown) {
    return source.call(method, params);
  }
  return createClientCommands(
    () => ({ call }),
    () => "r",
    () => true,
  );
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

function directoryLayout(serverId: string) {
  const layout = createWorkspaceLayoutStore(undefined, {
    getItem: () => null,
    setItem: () => {},
    removeItem: () => {},
  });
  const reconcile = (p: TerminalDirectoryPayload) => {
    layout.getState().reconcileTabs(serverId, {
      agentsHydrated: true,
      terminalsHydrated: true,
      activeAgentIds: [],
      autoOpenAgentIds: [],
      knownTerminalIds: ids(p),
      standaloneTerminalIds: p.terminals.filter((t) => !t.isScript).map((t) => t.id),
      hasActivePendingDraftCreate: false,
    });
  };
  const focus = (terminalId: string) =>
    layout.getState().openTab({
      workspaceKey: serverId,
      target: { kind: "terminal", terminalId },
      intent: "reveal",
    });
  const focusedTab = () => {
    const state = layout.getState().layoutByWorkspace[serverId];
    return findPaneById(state.root, state.focusedPaneId)?.focusedTabId;
  };
  return { reconcile, focus, focusedTab };
}

describe("observeTerminalDirectory", () => {
  it.each(["reply", "delta"])(
    "shares two panels through rename, script exit and reconnect during close (%s first)",
    async (first) => {
      const serverId = hostForTest("close-" + first);
      let resolveClose!: () => void;
      const closed = {
        requestId: "r",
        terminalId: "s",
        success: true,
      } satisfies Methods["terminal.session.close"]["result"];
      const calls = vi.fn(
        () =>
          new Promise<typeof closed>((resolve) => {
            resolveClose = () => resolve(closed);
          }),
      );
      const host = connect(serverId, calls);
      const layout = directoryLayout(serverId);
      const panel = () => {
        const seen: TerminalDirectoryPayload[] = [];
        const release = observeTerminalDirectory(
          {} as never,
          { serverId, cwd: "/repo" },
          {
            terminals: (p) => {
              seen.push(p);
              layout.reconcile(p);
            },
            error: vi.fn(),
          },
        );
        return { release, rows: () => seen.at(-1)?.terminals };
      };
      const left = panel(),
        right = panel();
      expect(host.subs).toHaveLength(3);
      host.snapshotAll();
      const focused = layout.focus("t1");
      expect(focused).toBe("terminal_t1");
      const old = host.open("terminals")!.handlers;
      old.delta({
        op: "upsert",
        item: { ...terminal("t1", "w1"), title: "renamed", activity: "running" },
      });
      const script = {
        ...terminal("s", "w1"),
        script: "build",
        activity: "running",
        created_at: 2,
      };
      old.delta({ op: "upsert", item: script });
      await vi.waitFor(() =>
        expect(left.rows()).toMatchObject([
          { id: "t1", title: "renamed", activity: { state: "working" } },
          { id: "s", isScript: true },
        ]),
      );
      expect(right.rows()).toEqual(left.rows());
      left.release();
      old.delta({ op: "upsert", item: { ...script, running: false, activity: "idle" } });
      await vi.waitFor(() =>
        expect(right.rows()?.[1]).toMatchObject({ id: "s", activity: { state: "idle" } }),
      );
      const client = commands(host.source);
      const closing = killHostTerminal(client, "s");
      expect(calls).toHaveBeenCalledWith("terminal.session.close", {
        terminalId: "s",
        requestId: "r",
      });
      if (first === "reply") {
        resolveClose();
        await expect(closing).resolves.toEqual(closed);
      } else old.delta({ op: "remove", id: "s" });
      const next = connect(serverId);
      expect(allSubscriptionsClosed(host.subs)).toBe(true);
      next
        .open("terminals")!
        .handlers.snapshot([{ ...terminal("t1", "w1"), title: "renamed", activity: "running" }], {
          resumed: false,
        });
      next.open("workspaces")!.handlers.snapshot([workspace("w1", "/repo")], { resumed: false });
      next.open("attention")!.handlers.snapshot([], { resumed: false });
      old.delta({ op: "upsert", item: script });
      if (first === "delta") {
        resolveClose();
        await expect(closing).resolves.toEqual(closed);
      }
      await vi.waitFor(() =>
        expect(right.rows()).toMatchObject([
          { id: "t1", title: "renamed", activity: { state: "working" } },
        ]),
      );
      expect(layout.focusedTab()).toBe(focused);
      right.release();
      await vi.waitFor(() => expect(allSubscriptionsClosed(next.subs)).toBe(true));
    },
  );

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
  it.each(["not_found", "forbidden"])(
    "reports %s like the TS list instead of fabricating an empty directory",
    async (code) => {
      const serverId = hostForTest(code);
      const scope = { serverId, cwd: "/repo" };
      const error = Object.assign(new Error(code), { code });
      const ts = listTs({ listTerminals: () => Promise.reject(error) }, scope);
      const fake = connect(serverId);
      const rs = listTerminalDirectory({} as never, scope);
      fake.open("terminals")!.handlers.closed(error);
      await expect(ts).rejects.toMatchObject({ code });
      await expect(rs).rejects.toMatchObject({ code });
    },
  );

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
  it.each(["reply", "delta"] as const)(
    "seeds the created terminal exactly once when the %s arrives first",
    async (first) => {
      const serverId = hostForTest(`dir-create-${first}`);
      let fake: ReturnType<typeof connect>;
      const callMethods: string[] = [];
      fake = connect(serverId, async (method, params) => {
        callMethods.push(method);
        if (method !== "terminal.session.create") return null;
        const row = terminal("t3", "w1");
        if (first === "delta")
          fake
            .open("terminals")!
            .handlers.delta({ op: "upsert", item: { ...row, title: "newer" } });
        return {
          requestId: (params as { requestId: string }).requestId,
          terminal: {
            id: row.id,
            name: row.title,
            title: row.title,
            cwd: "/repo",
            workspaceId: row.workspace_id,
            createdAt: new Date(row.created_at).toISOString(),
            isScript: false,
            activity: null,
          },
          createdTerminal: row,
          error: null,
        } satisfies Methods["terminal.session.create"]["result"];
      });
      const release = observeTerminalDirectory(
        {} as never,
        { serverId, cwd: "/repo" },
        { terminals: () => {}, error: () => {} },
      );
      fake.snapshotAll();
      const client = commands(fake.source);
      const created = await createHostTerminal(client, {
        serverId,
        cwd: "/repo",
        workspaceId: "w1",
      });
      expect(created.terminal?.id).toBe("t3");
      const layout = directoryLayout(serverId);
      layout.focus("t3");
      const immediate = await listTerminalDirectory({} as never, { serverId, cwd: "/repo" });
      layout.reconcile(immediate);
      expect(layout.focusedTab()).toBe("terminal_t3");
      expect(ids(immediate)).toEqual(["t1", "t3"]);
      expect(immediate.terminals[1].title).toBe(first === "delta" ? "newer" : "t3");
      if (first === "reply")
        fake.open("terminals")!.handlers.delta({ op: "upsert", item: terminal("t3", "w1") });
      const payload = await listTerminalDirectory({} as never, { serverId, cwd: "/repo" });
      layout.reconcile(payload);
      expect(layout.focusedTab()).toBe("terminal_t3");
      expect(ids(payload)).toEqual(["t1", "t3"]);
      expect(callMethods).toEqual(["terminal.session.create"]);
      release();
    },
  );
});
