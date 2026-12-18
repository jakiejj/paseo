import { afterEach, describe, expect, it, vi } from "vitest";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import type { WireWorkspace } from "@/subscriptions/wire";
import type { WorkspaceDirectoryView } from "@/view-models/workspace";
import { workspaceSetupTopic } from "@/subscriptions/topics";
import { toSetupSnapshot } from "@/view-models/workspace-setup";
import { createWorkspaceFeed } from "./workspace-feed.rust";
import type { WorkspaceFeed } from "./workspace-feed-contract";

vi.mock("@/subscriptions/host-key", () => ({
  subscriptionHostKey: (serverId: string) => serverId,
}));

interface OpenSub {
  topic: string;
  handlers: TopicHandlers;
  closed: boolean;
}

const TOPICS = ["agents", "attention", "projects", "terminals", "workspace.setups", "workspaces"];

function wireWorkspace(id: string, overrides: Partial<WireWorkspace> = {}): WireWorkspace {
  return {
    id,
    project_id: "p1",
    kind: "main",
    path: "/repo",
    title: id,
    archived: false,
    created_by_daemon: false,
    created_at: 1,
    ...overrides,
  };
}

function createClient() {
  const subs: OpenSub[] = [];
  const source: TopicSource = {
    subscribe(topic, _params, handlers) {
      const sub: OpenSub = { topic, handlers, closed: false };
      subs.push(sub);
      return { close: () => (sub.closed = true) };
    },
    call: () => Promise.resolve(null),
  };
  const open = (topic: string) => subs.find((s) => s.topic === topic && !s.closed)!;
  const snapshotAll = (workspaces: WireWorkspace[]) => {
    const values: Record<string, unknown[]> = {
      workspaces,
      projects: [{ id: "p1", path: "/repo", name: "repo", git: false, created_at: 1 }],
    };
    for (const topic of TOPICS) {
      open(topic).handlers.snapshot(values[topic] ?? [], { resumed: false });
    }
  };
  return { client: { rustTopicSource: () => source }, subs, open, snapshotAll };
}

let feed: WorkspaceFeed | null = null;

afterEach(() => {
  feed?.dispose();
  feed = null;
});

describe("StoreWorkspaceFeed", () => {
  it("commits the directory once every topic is live, then on each change", async () => {
    const commits: WorkspaceDirectoryView[] = [];
    feed = createWorkspaceFeed("h-ws-feed-1", (directory) => commits.push(directory))!;
    const fake = createClient();
    feed.connect(fake.client);

    const refreshed = feed.refresh();
    expect(fake.subs.map((s) => s.topic).sort()).toEqual(TOPICS);
    fake.snapshotAll([wireWorkspace("w1"), wireWorkspace("old", { archived: true })]);
    await refreshed;
    expect([...commits.at(-1)!.workspaces.keys()]).toEqual(["w1"]);
    expect([...commits.at(-1)!.projects.keys()]).toEqual(["p1"]);

    fake.open("workspace.setups").handlers.delta({
      op: "upsert",
      item: { id: "w1", status: "running" },
    });
    expect(commits.at(-1)!.workspaces.get("w1")?.setupStatus).toBe("running");

    fake.open("terminals").handlers.delta({
      op: "upsert",
      item: {
        id: "t1",
        workspace_id: "w1",
        title: "",
        cols: 80,
        rows: 24,
        running: true,
        created_at: 1,
        activity: "running",
      },
    });
    expect(commits.at(-1)!.workspaces.get("w1")?.status).toBe("running");

    fake.open("workspaces").handlers.delta({ op: "remove", id: "w1" });
    expect(commits.at(-1)!.workspaces.size).toBe(0);
  });

  it("closes its topics on release", async () => {
    feed = createWorkspaceFeed("h-ws-feed-2", () => {})!;
    const fake = createClient();
    feed.connect(fake.client);
    const refreshed = feed.refresh();
    fake.snapshotAll([wireWorkspace("w1")]);
    await refreshed;

    feed.release();
    expect(fake.subs.every((s) => s.closed)).toBe(true);
  });
});

it("preserves workspace identity across late project, agent, attention, archive and restore events", async () => {
  const commits: WorkspaceDirectoryView[] = [];
  feed = createWorkspaceFeed("h-order", (d) => commits.push(d))!;
  const fake = createClient();
  feed.connect(fake.client);
  const ready = feed.refresh();
  fake.snapshotAll([]);
  await ready;
  const upsert = (topic: string, item: unknown) =>
    fake.open(topic).handlers.delta({ op: "upsert", item });
  upsert("agents", {
    id: "a",
    workspace_id: "w",
    provider: "claude",
    title: "A",
    status: "running",
    capabilities: [],
    archived: false,
    created_at: 1,
    updated_at: 1,
  });
  const w = wireWorkspace("w", { project_id: "late", title: "Feature" });
  upsert("workspaces", w);
  expect(commits.at(-1)?.workspaces.get("w")).toMatchObject({
    title: "Feature",
    status: "running",
    latestTab: { id: "a" },
  });
  upsert("projects", {
    id: "late",
    path: "/repo",
    name: "Repo",
    root_commit: "abc",
    created_at: 1,
  });
  expect(commits.at(-1)?.projects.get("late")?.projectKey).toBe("root:abc");
  upsert("attention", {
    id: "p",
    kind: "permission_pending",
    target: "a",
    workspace_id: "w",
    title: "Allow",
    created_at: 1,
  });
  expect(commits.at(-1)?.workspaces.get("w")?.latestTab).toMatchObject({
    id: "a",
    status: "needs_input",
  });
  upsert("workspaces", { ...w, archived: true });
  expect(commits.at(-1)?.workspaces.size).toBe(0);
  upsert("workspaces", w);
  upsert("workspaces", w);
  expect([...commits.at(-1)!.workspaces.keys()]).toEqual(["w"]);
});

it("keeps the panel and directory on the retry when the prior run arrives late", async () => {
  const commits: WorkspaceDirectoryView[] = [];
  feed = createWorkspaceFeed("h-setup", (d) => commits.push(d))!;
  const fake = createClient();
  feed.connect(fake.client);
  const ready = feed.refresh();
  const ws = wireWorkspace("w");
  fake.snapshotAll([ws]);
  await ready;
  let run = workspaceSetupTopic.snapshot(null);
  for (const [started_at, status, expected] of [
    [1, "running", "running"],
    [1, "failed", "failed"],
    [2, "running", "running"],
    [1, "failed", "running"],
    [2, "succeeded", "completed"],
  ] as const) {
    fake
      .open("workspace.setups")
      .handlers.delta({ op: "upsert", item: { id: "w", started_at, status } });
    run = workspaceSetupTopic.delta(run, { workspace_id: "w", started_at, status, commands: [] });
    expect(commits.at(-1)?.workspaces.get("w")?.setupStatus).toBe(expected);
    expect(toSetupSnapshot(run!, ws).status).toBe(expected);
  }
  expect(workspaceSetupTopic.snapshot(run)?.started_at).toBe(2);
});
