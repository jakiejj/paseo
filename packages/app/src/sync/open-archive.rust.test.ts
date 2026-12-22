import { afterEach, expect, it, vi } from "vitest";
import { ArchivedAgentHead, ArchivedWorkspaceHead, ARCHIVE_HEAD_LIMIT } from "@getpaseo/client";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";
import { createHostSyncStore, type HostSyncConnection, type SyncClient } from "./host-store";

vi.mock("./open-archive", () => import("./open-archive.rust"));
vi.mock("@/subscriptions/host-key", () => ({
  subscriptionHostKey: (id: string) => "cluster/" + id,
}));
vi.mock("@/runtime/host-runtime", () => ({
  getHostRuntimeStore: () => {
    throw new Error("unexpected host lookup");
  },
}));

const hostKey = "cluster/test";
const cleanup: (() => void)[] = [];
afterEach(() => {
  for (const release of cleanup.splice(0)) release();
  subscriptions.setSource(hostKey, null);
});

function connect() {
  const topics = new Map<string, TopicHandlers>();
  const source: TopicSource = {
    call: async () => {
      throw new Error("unexpected RPC");
    },
    subscribe(topic, params, handlers) {
      expect(params).toEqual({});
      expect(topics.has(topic)).toBe(false);
      topics.set(topic, handlers);
      return {
        close() {
          topics.delete(topic);
        },
      };
    },
  };
  subscriptions.setSource(hostKey, source);
  const send = (topic: string, rows: unknown[]) =>
    topics.get(topic)!.snapshot(rows, { resumed: false });
  return { topics, send };
}

function stores(supported = true) {
  const client: SyncClient = {
    sync() {
      throw new Error("archive opened TS sync");
    },
    getLastServerInfoMessage: () => ({
      status: "server_info",
      hostname: "test",
      version: "0.21.5",
      serverId: "test",
      features: { archiveHeads: supported },
    }),
  };
  const host: HostSyncConnection = {
    serverId: "test",
    getClient: () => client,
    subscribe: () => () => {},
  };
  const agents = createHostSyncStore({
    host,
    feature: "archiveHeads",
    resource: ArchivedAgentHead,
    args: { workspaceId: "w" },
  });
  const workspaces = createHostSyncStore({
    host,
    feature: "archiveHeads",
    resource: ArchivedWorkspaceHead,
    args: {},
  });
  cleanup.push(
    agents.subscribe(() => {}),
    workspaces.subscribe(() => {}),
  );
  return { agents, workspaces };
}

const project = { id: "p", name: "Repo", path: "/repo", created_at: 1 };
const workspace = {
  id: "w",
  title: "Work",
  project_id: "p",
  path: "/repo",
  kind: "main",
  created_at: 1,
  archived: true,
  created_by_daemon: false,
};
const agent = {
  id: "a",
  title: "First",
  workspace_id: "w",
  provider: "codex",
  status: "closed",
  capabilities: [],
  created_at: 1,
  updated_at: 7,
  archived: true,
};

it("holds nothing without archiveHeads", () => {
  const { topics } = connect();
  const { agents, workspaces } = stores(false);
  expect(topics.size).toBe(0);
  for (const store of [agents, workspaces])
    expect(store.getSnapshot()).toMatchObject({ status: "ready", data: null });
});

it("joins workspace archives, excludes removed projects, and preserves rows on unrelated turns", () => {
  const { send, topics } = connect();
  const { agents, workspaces } = stores();
  send("agents", [
    { ...agent, id: "child", parent: "a", last_user_message_at: 12, title: "" },
    agent,
    { ...agent, id: "live", archived: false, workspace_id: "other" },
  ]);
  send("workspaces", [
    { ...workspace, id: "gone", project_id: "missing" },
    { ...workspace, id: "old" },
    { ...workspace, archived_at: 11, bookmark: "main" },
    { ...workspace, id: "active", archived: false },
  ]);
  expect(workspaces.getSnapshot().status).toBe("loading");
  send("projects", [project]);
  expect(agents.getSnapshot().data?.items).toEqual([
    { id: "a", title: "First", archivedAt: new Date(7).toISOString(), provider: "codex" },
  ]);
  const current = workspaces.getSnapshot();
  expect(current.data?.items).toMatchObject([
    {
      workspaceId: "w",
      archivedAt: new Date(11).toISOString(),
      projectName: "Repo",
      branch: "main",
      background: false,
      agents: [{ id: "child", title: null }, { id: "a" }],
    },
    { workspaceId: "old", archivedAt: new Date(1).toISOString(), branch: null },
  ]);
  expect(current.data?.meta).toEqual({ hasOlder: false, complete: true });
  topics.get("agents")!.delta({
    op: "upsert",
    item: { ...agent, id: "live", archived: false, workspace_id: "other", updated_at: 15 },
  });
  expect(workspaces.getSnapshot()).toBe(current);
  topics.get("workspaces")!.delta({ op: "upsert", item: { ...workspace, archived: false } });
  expect(workspaces.getSnapshot().data?.items).toEqual([current.data?.byId.get("old")]);
  expect(workspaces.getSnapshot().data?.items[0]).toBe(current.data?.items[1]);
  topics.get("projects")!.delta({ op: "remove", id: "p" });
  expect(workspaces.getSnapshot().data?.items).toEqual([]);
});

it("cuts tied heads by id and reports truncated title lists independently of older workspaces", () => {
  const { send } = connect();
  const { agents, workspaces } = stores();
  const ids = Array.from({ length: ARCHIVE_HEAD_LIMIT + 1 }, (_, index) =>
    String(ARCHIVE_HEAD_LIMIT - index).padStart(3, "0"),
  );
  send(
    "agents",
    ids.map((id) => Object.assign({}, agent, { id })),
  );
  send("projects", [project]);
  send("workspaces", [workspace]);
  expect(agents.getSnapshot().data?.items).toHaveLength(ARCHIVE_HEAD_LIMIT);
  expect(agents.getSnapshot().data?.items[0].id).toBe("000");
  expect(agents.getSnapshot().data?.meta).toEqual({ hasOlder: true, complete: false });
  expect(workspaces.getSnapshot().data?.items[0].agents).toHaveLength(50);
  expect(workspaces.getSnapshot().data?.meta).toEqual({ hasOlder: false, complete: false });
  send(
    "workspaces",
    ids.map((id) => Object.assign({}, workspace, { id })),
  );
  expect(workspaces.getSnapshot().data?.items).toHaveLength(ARCHIVE_HEAD_LIMIT);
  expect(workspaces.getSnapshot().data?.items[0].workspaceId).toBe("000");
  expect(workspaces.getSnapshot().data?.meta).toEqual({ hasOlder: true, complete: false });
});

it("holds the latest of each kind and lists background agents only in background workspaces", () => {
  const { send, topics } = connect();
  const { agents, workspaces } = stores();
  const background = Array.from({ length: ARCHIVE_HEAD_LIMIT + 1 }, (_, index) => ({
    ...workspace,
    id: "bg" + String(index).padStart(3, "0"),
    background: true,
    archived_at: 20,
  }));
  send("agents", [
    agent,
    { ...agent, id: "hidden", background: true, updated_at: 9 },
    { ...agent, id: "job", workspace_id: "bg000", background: true },
  ]);
  send("projects", [project]);
  send("workspaces", [workspace, ...background]);
  const rows = workspaces.getSnapshot().data?.items ?? [];
  expect(rows.filter((row) => row.background)).toHaveLength(ARCHIVE_HEAD_LIMIT);
  expect(rows[0]).toMatchObject({ workspaceId: "w", background: false, agents: [{ id: "a" }] });
  expect(rows.find((row) => row.workspaceId === "bg000")?.agents).toEqual([
    { id: "job", title: "First", provider: "codex" },
  ]);
  expect(workspaces.getSnapshot().data?.meta).toEqual({ hasOlder: true, complete: false });
  expect(agents.getSnapshot().data?.items.map((row) => row.id)).toEqual(["a"]);

  topics.get("workspaces")!.delta({ op: "remove", id: "bg000" });
  expect(workspaces.getSnapshot().data?.items.at(-1)?.workspaceId).toBe("bg100");
  expect(workspaces.getSnapshot().data?.meta).toEqual({ hasOlder: false, complete: true });
  topics.get("workspaces")!.delta({ op: "upsert", item: { ...workspace, background: true } });
  expect(agents.getSnapshot().data?.items.map((row) => row.id)).toEqual(["hidden", "a"]);
  topics.get("agents")!.delta({ op: "upsert", item: { ...agent, archived: false } });
  expect(agents.getSnapshot().data?.items.map((row) => row.id)).toEqual(["hidden"]);
});

it("shares held topics across heads, keeps stale data through reconnection and releases on background", () => {
  const { topics, send } = connect();
  const { agents, workspaces } = stores();
  send("agents", [agent]);
  send("workspaces", [workspace]);
  send("projects", [project]);
  const held = workspaces.getSnapshot().data;
  topics.get("agents")!.interrupted?.(new Error("offline"));
  expect(workspaces.getSnapshot().status).toBe("stale");
  expect(workspaces.getSnapshot().data).toBe(held);
  topics.get("agents")!.snapshot(null, { resumed: true });
  expect(workspaces.getSnapshot().status).toBe("ready");
  workspaces.setActive(false);
  expect([...topics.keys()]).toEqual(["agents", "workspaces"]);
  agents.setActive(false);
  expect(topics.size).toBe(0);
  workspaces.setActive(true);
  expect(workspaces.getSnapshot().status).toBe("stale");
  send("agents", []);
  send("workspaces", []);
  send("projects", []);
  expect(workspaces.getSnapshot().data?.items).toEqual([]);
});

it("retries only the failed hold and leaves the other shared topics attached", () => {
  const { topics, send } = connect();
  const { agents, workspaces } = stores();
  send("agents", [agent]);
  send("projects", [project]);
  send("workspaces", [
    { ...workspace, id: "a" },
    { ...workspace, id: "Z" },
  ]);
  expect(workspaces.getSnapshot().data?.items.map((row) => row.workspaceId)).toEqual(["Z", "a"]);
  const agentHold = topics.get("agents");
  const failed = topics.get("projects")!;
  topics.delete("projects");
  failed.closed(new Error("try again"));
  expect(workspaces.getSnapshot().status).toBe("error");
  expect(agents.getSnapshot().status).toBe("ready");
  workspaces.retry();
  expect(topics.get("agents")).toBe(agentHold);
  expect(topics.get("projects")).not.toBe(failed);
  send("projects", [{ ...project, name: "renamed" }]);
  expect(workspaces.getSnapshot().status).toBe("ready");
  expect(workspaces.getSnapshot().data?.items[0].projectName).toBe("renamed");
});
