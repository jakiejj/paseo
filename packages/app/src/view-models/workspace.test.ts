import { describe, expect, it } from "vitest";
import type {
  WireAgent,
  WireAttention,
  WireProject,
  WireTerminal,
  WireWorkspace,
} from "@/subscriptions/wire";
import { buildWorkspaceStructure } from "@/projects/workspace-structure";
import { workspaceLandingTab, toWorkspaceDirectory, workspaceStatus } from "./workspace";

const project: WireProject = {
  id: "p1",
  path: "/repo",
  name: "repo",
  git: true,
  created_at: 1,
  remote: "github.com/acme/repo",
};

function workspace(id: string, overrides: Partial<WireWorkspace> = {}): WireWorkspace {
  return {
    id,
    project_id: "p1",
    kind: "main",
    path: "/repo",
    title: "",
    branch: "main",
    archived: false,
    created_by_daemon: false,
    created_at: 1,
    ...overrides,
  };
}

function agent(id: string, status: WireAgent["status"], archived = false): WireAgent {
  return {
    id,
    workspace_id: "w1",
    provider: "claude",
    title: id,
    status,
    capabilities: [],
    archived,
    created_at: 1,
    updated_at: 2,
  };
}

function terminalRow(id: string): WireTerminal {
  return {
    id,
    workspace_id: "w1",
    title: id,
    cols: 80,
    rows: 24,
    running: true,
    created_at: 1,
  };
}

function attention(kind: string): WireAttention {
  return { id: kind, kind, target: "x", workspace_id: "w1", title: "", created_at: 1 };
}

function terminal(activity: string | undefined): WireTerminal {
  return {
    id: "t1",
    workspace_id: "w1",
    title: "",
    cols: 80,
    rows: 24,
    running: true,
    created_at: 1,
    activity,
  };
}

describe("workspaceStatus", () => {
  it("keeps same-workspace completions on the parent’s subagents panel", () => {
    const root = agent("root", "idle");
    const children = Array.from({ length: 9 }, (_, i) => ({
      ...agent("child" + i, "idle"),
      parent: "host/root",
    }));
    const items = children.map(({ id }) => ({ ...attention("agent_finished"), id, target: id }));
    expect(workspaceStatus([root, ...children], items, [])).toBe("done");
    expect(workspaceStatus(children, items, [])).toBe("attention");
    expect(
      workspaceStatus(
        [root, ...children],
        [...items, { ...attention("agent_finished"), target: root.id }],
        [],
      ),
    ).toBe("attention");
  });

  it("counts a running child but keeps its errors and permissions in the subagents panel", () => {
    const root = agent("root", "idle");
    const child = { ...agent("x", "error"), parent: "root" };
    expect(workspaceStatus([root, child], [attention("agent_error")], [])).toBe("done");
    expect(
      workspaceStatus([root, { ...child, status: "idle" }], [attention("permission_pending")], []),
    ).toBe("done");
    expect(workspaceStatus([root, { ...child, status: "running" }], [], [])).toBe("running");
  });

  it("counts terminals like agents and ignores attention about the project or a thread", () => {
    expect(workspaceStatus([], [attention("project_untrusted")], [])).toBe("done");
    expect(workspaceStatus([], [attention("thread_post")], [])).toBe("done");
    expect(workspaceStatus([], [], [terminal("running")])).toBe("running");
    expect(workspaceStatus([], [], [terminal("needs_input")])).toBe("needs_input");
    expect(workspaceStatus([], [attention("terminal_waiting")], [terminal("idle")])).toBe(
      "attention",
    );
    expect(workspaceStatus([], [], [terminal("idle")])).toBe("done");
  });

  it("prioritizes input and unread errors over running and finished work", () => {
    const older = (status: WireAgent["status"]) => ({ ...agent("old", status), last_turn_at: 1 });
    const newer = (status: WireAgent["status"]) => ({ ...agent("new", status), last_turn_at: 9 });
    expect(workspaceStatus([older("blocked"), newer("idle")], [], [])).toBe("needs_input");
    expect(workspaceStatus([older("idle"), newer("error")], [], [])).toBe("done");
    expect(
      workspaceStatus(
        [older("running"), newer("error")],
        [{ ...attention("agent_error"), target: "new" }],
        [],
      ),
    ).toBe("failed");
    expect(
      workspaceStatus(
        [older("idle"), newer("starting")],
        [{ ...attention("agent_finished"), target: "new" }],
        [],
      ),
    ).toBe("running");
    // A done tab with attention about its work reads as attention.
    expect(
      workspaceStatus([newer("idle")], [{ ...attention("agent_finished"), target: "new" }], []),
    ).toBe("attention");
  });
});

describe("waiting on background work, as TS's workspace directory", () => {
  const busy = (id: string, status: WireAgent["status"], tasks: number): WireAgent => ({
    ...agent(id, status),
    background_tasks: tasks,
  });
  const descriptor = (agents: WireAgent[], items: WireAttention[] = []) =>
    toWorkspaceDirectory({
      workspaces: [workspace("w1")],
      projects: [project],
      agents,
      attention: items,
      terminals: [],
      setups: new Map(),
    }).workspaces.get("w1");

  it("treats background work as waiting without changing foreground status", () => {
    const finished = { ...attention("agent_finished"), target: "root" };
    expect(descriptor([busy("root", "idle", 1)], [finished])?.status).toBe("waiting");
  });

  it("counts only awaited workers alongside tasks", () => {
    const lead = { ...busy("lead", "idle", 1), awaited_agents: 2 };
    expect(descriptor([lead])).toMatchObject({ status: "waiting", waitingOn: 3 });
    expect(descriptor([{ ...lead, background_tasks: 0 }])).toMatchObject({
      status: "waiting",
      waitingOn: 2,
    });
  });

  it("sums waitingOn over its agents, a running one included", () => {
    const w1 = descriptor([
      busy("lead", "idle", 2),
      busy("builder", "running", 1),
      { ...busy("helper", "idle", 4), parent: "lead" },
    ]);
    expect(w1?.status).toBe("running");
    expect(w1?.waitingOn).toBe(7);
  });

  it("adds nothing to waitingOn for a background or archived agent", () => {
    const w1 = descriptor([
      busy("lead", "idle", 1),
      { ...busy("classifier", "idle", 5), background: true },
      { ...busy("archived", "idle", 5), archived: true },
    ]);
    expect(w1?.waitingOn).toBe(1);
  });

  it("has waitingOn 0 with nothing to wait on", () => {
    const w1 = descriptor([agent("lead", "idle")]);
    expect(w1?.waitingOn).toBe(0);
    expect(w1?.status).toBe("done");
  });

  it("lets a running turn outrank background work in the same workspace", () => {
    expect(descriptor([busy("waiting", "idle", 1), agent("running", "running")])?.status).toBe(
      "running",
    );
  });

  it("lets a same-workspace subagent with background work make its parent's workspace waiting", () => {
    const w1 = descriptor([
      agent("parent", "idle"),
      { ...busy("child", "idle", 1), parent: "host/parent" },
    ]);
    expect(w1?.status).toBe("waiting");
  });
});

describe("heartbeat count, as TS's workspace directory", () => {
  const descriptor = (agents: WireAgent[], heartbeats?: { id: string; count: number }[]) =>
    toWorkspaceDirectory({
      workspaces: [workspace("w1")],
      projects: [project],
      agents,
      attention: [],
      terminals: [],
      setups: new Map(),
      ...(heartbeats ? { heartbeats } : {}),
    }).workspaces.get("w1");

  it("is the sum of its agents' active heartbeats", () => {
    const w1 = descriptor(
      [agent("lead", "idle"), { ...agent("helper", "idle"), parent: "host/lead" }],
      [
        { id: "lead", count: 2 },
        { id: "helper", count: 1 },
        { id: "elsewhere", count: 4 },
      ],
    );
    expect(w1?.heartbeatCount).toBe(3);
  });

  it("leaves a done workspace done and waiting on nothing", () => {
    const w1 = descriptor([agent("lead", "idle")], [{ id: "lead", count: 1 }]);
    expect(w1?.status).toBe("done");
    expect(w1?.waitingOn).toBe(0);
    expect(w1?.heartbeatCount).toBe(1);
  });

  it("adds nothing for a background or archived agent", () => {
    const w1 = descriptor(
      [{ ...agent("classifier", "idle"), background: true }, agent("archived", "idle", true)],
      [
        { id: "classifier", count: 1 },
        { id: "archived", count: 1 },
      ],
    );
    expect(w1?.heartbeatCount).toBe(0);
  });

  it("is absent when the host does not report heartbeats, so the row shows no count", () => {
    expect(descriptor([agent("lead", "idle")])).not.toHaveProperty("heartbeatCount");
  });
});

describe("toWorkspaceDirectory", () => {
  it("projects a live rename and reset onto the project and its workspaces", () => {
    for (const custom_name of ["My fork", undefined]) {
      const name = custom_name ?? "repo";
      const directory = toWorkspaceDirectory({
        workspaces: [workspace("w1", {})],
        projects: [{ ...project, name, custom_name }],
        agents: [],
        attention: [],
        terminals: [],
        setups: new Map(),
      });
      const expected = { projectDisplayName: name, projectCustomName: custom_name ?? null };
      expect(directory.projects.get("p1")).toMatchObject(expected);
      expect(directory.workspaces.get("w1")).toMatchObject(expected);
    }
  });

  it("maps rows, skips archived workspaces and keeps projects without workspaces", () => {
    const other: WireProject = { id: "p2", path: "/other", name: "", git: false, created_at: 2 };
    const directory = toWorkspaceDirectory({
      workspaces: [
        workspace("w1", { auto_archive_on_merge: true }),
        workspace("w2", { kind: "worktree", path: "/wt/feature", branch: "feature" }),
        workspace("w3", { archived: true }),
      ],
      projects: [project, other],
      // An archived agent does not light its workspace.
      agents: [agent("a1", "running", true)],
      attention: [],
      terminals: [],
      setups: new Map([["w2", { id: "w2", status: "succeeded" as const }]]),
    });

    expect([...directory.workspaces.keys()]).toEqual(["w1", "w2"]);
    expect(directory.workspaces.get("w1")).toMatchObject({
      projectId: "p1",
      projectDisplayName: "repo",
      workspaceKind: "local_checkout",
      name: "main",
      status: "done",
      setupStatus: null,
      autoArchiveOnMerge: true,
      gitRuntime: { currentBranch: "main", remoteUrl: "https://github.com/acme/repo" },
    });
    expect(directory.workspaces.get("w2")).toMatchObject({
      workspaceKind: "worktree",
      worktreeSlug: "feature",
      setupStatus: "completed",
      autoArchiveOnMerge: false,
    });
    expect(directory.projects.get("p1")).toMatchObject({ remote: "github.com/acme/repo" });
    expect(directory.projects.get("p2")).toMatchObject({
      projectDisplayName: "other",
      projectKind: "directory",
      remote: null,
    });
  });

  it("carries the background flag, as TS's workspace descriptor", () => {
    const directory = toWorkspaceDirectory({
      workspaces: [workspace("w1", { background: true }), workspace("w2")],
      projects: [project],
      agents: [],
      attention: [],
      terminals: [],
      setups: new Map(),
    });
    expect(directory.workspaces.get("w1")?.background).toBe(true);
    expect(directory.workspaces.get("w2")?.background).toBe(false);
  });

  it("carries the hidden flag the sidebar leaves hidden workspaces out by", () => {
    const directory = toWorkspaceDirectory({
      workspaces: [workspace("w1", { hidden: true }), workspace("w2")],
      projects: [project],
      agents: [],
      attention: [],
      terminals: [],
      setups: new Map(),
    });
    expect(directory.workspaces.get("w1")?.hidden).toBe(true);
    expect(directory.workspaces.get("w2")?.hidden).toBe(false);
  });

  it("carries what made the workspace, for the sidebar's From agents", () => {
    const directory = toWorkspaceDirectory({
      workspaces: [
        workspace("w1", { origin: { kind: "agent", source_id: "host-a/agt_1" } }),
        workspace("w2", { origin: { kind: "device" } }),
        workspace("w3"),
      ],
      projects: [project],
      agents: [],
      attention: [],
      terminals: [],
      setups: new Map(),
    });
    expect(directory.workspaces.get("w1")?.origin).toEqual({
      kind: "agent",
      sourceId: "host-a/agt_1",
    });
    expect(directory.workspaces.get("w2")?.origin).toEqual({ kind: "device", sourceId: null });
    expect(directory.workspaces.get("w3")?.origin).toBeUndefined();
  });

  it("leaves background agents out of the workspace's status and prompt time, as TS does", () => {
    const visible = { ...agent("a1", "idle"), last_user_message_at: 1_000 };
    const classifier = {
      ...agent("a2", "running"),
      background: true,
      last_user_message_at: 9_000,
      last_turn_at: 9_000,
    };
    const directory = toWorkspaceDirectory({
      workspaces: [workspace("w1")],
      projects: [project],
      agents: [visible, classifier],
      attention: [],
      terminals: [],
      setups: new Map(),
    });
    const w1 = directory.workspaces.get("w1");
    expect(w1?.status).toBe("done");
    expect(w1?.lastUserMessageAt).toEqual(new Date(1_000));
    expect(w1?.latestTab).toMatchObject({ kind: "agent", id: "a1" });
  });

  it("dates a workspace's activity by its newest turn across live agents, else null", () => {
    const live = { ...agent("a1", "idle"), last_turn_at: 5_000, updated_at: 5_000 };
    const other = { ...agent("a3", "idle"), last_turn_at: 4_000 };
    const archived = { ...agent("a2", "idle", true), last_turn_at: 9_000 };
    const directory = toWorkspaceDirectory({
      workspaces: [workspace("w1", { created_at: 1_000 }), workspace("w2", { created_at: 3_000 })],
      projects: [project],
      agents: [live, other, archived],
      attention: [],
      terminals: [],
      setups: new Map(),
    });
    expect(directory.workspaces.get("w1")?.statusEnteredAt?.getTime()).toBe(5_000);
    // No turn yet: the workspace's creation does not count as activity.
    expect(directory.workspaces.get("w2")?.statusEnteredAt).toBeNull();
  });

  it("does not date a workspace by opening it, on any device: a click must not reorder the sidebar", () => {
    // Opening writes the host's `last_opened_at` on every device; the sort key is agent activity only.
    const opened = { ...workspace("w1", { created_at: 1_000 }), last_opened_at: 7_000 };
    const quiet = workspace("w2", { created_at: 1_000 });
    const directory = toWorkspaceDirectory({
      workspaces: [opened, quiet],
      projects: [project],
      agents: [{ ...agent("a1", "idle"), last_turn_at: 4_000 }],
      attention: [],
      terminals: [],
      setups: new Map(),
    });
    expect(directory.workspaces.get("w1")?.statusEnteredAt?.getTime()).toBe(4_000);
    expect(directory.workspaces.get("w2")?.statusEnteredAt).toBeNull();
  });

  it("dates a workspace by its newest turn; an open after it does not move it", () => {
    const withTurn = toWorkspaceDirectory({
      workspaces: [{ ...workspace("w1"), last_opened_at: 2_000 }],
      projects: [project],
      agents: [{ ...agent("a1", "idle"), last_turn_at: 9_000 }],
      attention: [],
      terminals: [],
      setups: new Map(),
    });
    expect(withTurn.workspaces.get("w1")?.statusEnteredAt?.getTime()).toBe(9_000);
    const openedLater = toWorkspaceDirectory({
      workspaces: [{ ...workspace("w1"), last_opened_at: 9_000 }],
      projects: [project],
      agents: [{ ...agent("a1", "idle"), last_turn_at: 2_000 }],
      attention: [],
      terminals: [],
      setups: new Map(),
    });
    expect(openedLater.workspaces.get("w1")?.statusEnteredAt?.getTime()).toBe(2_000);
  });

  it("reads a workspace's last prompt as its newest user prompt, not its newest turn", () => {
    const directory = toWorkspaceDirectory({
      workspaces: [workspace("w1", { created_at: 1_000 }), workspace("w2", { created_at: 1_000 })],
      projects: [project],
      agents: [
        { ...agent("a1", "idle"), last_turn_at: 9_000, last_user_message_at: 3_000 },
        { ...agent("a2", "idle"), last_turn_at: 4_000, last_user_message_at: 6_000 },
      ],
      attention: [],
      terminals: [],
      setups: new Map(),
    });
    expect(directory.workspaces.get("w1")?.lastUserMessageAt?.getTime()).toBe(6_000);
    expect(directory.workspaces.get("w2")?.lastUserMessageAt).toBeNull();
  });

  it("does not date a workspace by record changes that move updated_at but not a turn", () => {
    const metadataOnly = { ...agent("a1", "idle"), updated_at: 8_000 };
    const directory = toWorkspaceDirectory({
      workspaces: [workspace("w1", { created_at: 1_000 })],
      projects: [project],
      agents: [metadataOnly],
      attention: [],
      terminals: [],
      setups: new Map(),
    });
    expect(directory.workspaces.get("w1")?.statusEnteredAt).toBeNull();
  });
});

describe("cross-host project grouping", () => {
  function directoryFor(projects: WireProject[]) {
    return toWorkspaceDirectory({
      workspaces: projects.map((p) =>
        workspace(`${p.id}-main`, { project_id: p.id, path: p.path }),
      ),
      projects,
      agents: [],
      attention: [],
      terminals: [],
      setups: new Map(),
    });
  }

  it("groups one repository on two hosts as one project with a workspace per host", () => {
    const bakery = directoryFor([
      { ...project, id: "p-bakery", path: "/home/me/repo", key: "remote:github.com/acme/repo" },
      { id: "p-notes", path: "/home/me/notes", name: "notes", git: false, created_at: 1 },
    ]);
    const m2max = directoryFor([
      { ...project, id: "p-m2max", path: "/Users/me/repo", key: "remote:github.com/acme/repo" },
      { id: "p-notes2", path: "/Users/me/notes", name: "notes", git: false, created_at: 1 },
    ]);
    expect(bakery.projects.get("p-bakery")?.projectKey).toBe("remote:github.com/acme/repo");
    expect(bakery.projects.get("p-notes")?.projectKey).toBe("p-notes");

    const grouped = buildWorkspaceStructure({
      sessions: [
        {
          serverId: "bakery",
          projects: bakery.projects.values(),
          workspaces: bakery.workspaces.values(),
        },
        {
          serverId: "m2max",
          projects: m2max.projects.values(),
          workspaces: m2max.workspaces.values(),
        },
      ],
    }).projects;
    const repo = grouped.find((p) => p.projectKey === "remote:github.com/acme/repo");
    expect(repo?.hosts.map((h) => [h.serverId, h.projectId])).toEqual([
      ["bakery", "p-bakery"],
      ["m2max", "p-m2max"],
    ]);
    expect(repo?.workspaceKeys.slice().sort()).toEqual([
      "bakery:p-bakery-main",
      "m2max:p-m2max-main",
    ]);
    // Projects without a cross-host key stay apart per host, even with the same name.
    expect(grouped.filter((p) => p.projectName === "notes")).toHaveLength(2);
  });

  it("groups an upstream clone and a fork by their shared root commit", () => {
    const bakery = directoryFor([
      {
        ...project,
        id: "p-bakery",
        path: "/home/me/paseo",
        remote: "github.com/getpaseo/paseo",
        key: "remote:github.com/getpaseo/paseo",
        root_commit: "abc123",
      },
    ]);
    const m2max = directoryFor([
      {
        ...project,
        id: "p-m2max",
        path: "/Users/me/paseo",
        remote: "github.com/jakiejj/paseo",
        key: "remote:github.com/jakiejj/paseo",
        root_commit: "abc123",
      },
      // Another repository on the same remote host stays its own group.
      {
        ...project,
        id: "p-other",
        path: "/Users/me/other",
        key: "remote:github.com/jakiejj/other",
        root_commit: "def456",
      },
    ]);
    const grouped = buildWorkspaceStructure({
      sessions: [
        {
          serverId: "bakery",
          projects: bakery.projects.values(),
          workspaces: bakery.workspaces.values(),
        },
        {
          serverId: "m2max",
          projects: m2max.projects.values(),
          workspaces: m2max.workspaces.values(),
        },
      ],
    }).projects;
    expect(grouped).toHaveLength(2);
    const paseo = grouped.find((p) => p.projectKey === "root:abc123");
    expect(paseo?.hosts.map((h) => [h.serverId, h.projectId])).toEqual([
      ["bakery", "p-bakery"],
      ["m2max", "p-m2max"],
    ]);
    expect(paseo?.workspaceKeys.slice().sort()).toEqual([
      "bakery:p-bakery-main",
      "m2max:p-m2max-main",
    ]);
  });
});

describe("workspaceLandingTab", () => {
  const timedTerminal = (id: string, created_at: number, activity?: string) =>
    ({ ...terminalRow(id), created_at, activity }) as WireTerminal;

  it("picks the latest active tab across root agents, child agents and terminals", () => {
    const root = { ...agent("root", "idle"), last_turn_at: 1_000 };
    const child = {
      ...agent("child", "running"),
      last_turn_at: 3_000,
      parent: "root",
    } as WireAgent;
    const shell = timedTerminal("term", 2_000, "running");
    const tab = workspaceLandingTab([root, child], [shell], []);
    expect(tab).toMatchObject({ kind: "agent", id: "child", status: "running", activityAt: 3_000 });
    // A newer terminal beats both agents.
    expect(
      workspaceLandingTab([root, child], [timedTerminal("newer", 9_000, "needs_input")], []),
    ).toMatchObject({
      kind: "terminal",
      id: "newer",
      status: "needs_input",
    });
  });

  it("keeps older active work visible even when the landing tab is idle", () => {
    const busy = { ...agent("old", "running"), last_turn_at: 1_000 };
    const idle = { ...agent("new", "idle"), last_turn_at: 5_000 };
    expect(workspaceLandingTab([busy, idle], [], [])?.id).toBe("new");
    expect(workspaceStatus([busy, idle], [], [])).toBe("running");
    expect(workspaceStatus([busy], [], [])).toBe("running");
  });

  it("shows pending input and lands on the waiting agent even when its lifecycle reports idle", () => {
    const waiting = { ...agent("waiting", "idle"), last_turn_at: 1_000 };
    const done = { ...agent("done", "idle"), last_turn_at: 5_000 };
    const question = { ...attention("permission_pending"), target: waiting.id };
    const completion = { ...attention("agent_finished"), target: done.id };
    const directory = toWorkspaceDirectory({
      workspaces: [workspace("w1")],
      projects: [project],
      agents: [waiting, done],
      attention: [question, completion],
      terminals: [],
      setups: new Map(),
    });
    expect(directory.workspaces.get("w1")).toMatchObject({
      status: "needs_input",
      latestTab: { kind: "agent", id: waiting.id, status: "needs_input" },
      statusEnteredAt: new Date(5_000),
    });
    expect(workspaceStatus([waiting, done], [completion], [])).toBe("attention");
  });

  it("ignores archived agents and returns null with no tabs", () => {
    expect(workspaceLandingTab([{ ...agent("gone", "running", true) }], [], [])).toBeNull();
    expect(workspaceLandingTab([], [], [])).toBeNull();
  });

  it("is not moved by a record change that is not a turn", () => {
    const a = { ...agent("a", "idle"), last_turn_at: 5_000, updated_at: 5_000 };
    const b = { ...agent("b", "idle"), last_turn_at: 4_000, updated_at: 4_000 };
    const renamed = { ...a, title: "renamed", updated_at: 99_000 };
    expect(workspaceLandingTab([a, b], [], [])?.id).toBe("a");
    expect(workspaceLandingTab([renamed, b], [], [])?.id).toBe("a");
  });

  it("is what the directory publishes as the workspace's latestTab and status", () => {
    const busy = { ...agent("run", "running"), last_turn_at: 2_000 };
    const directory = toWorkspaceDirectory({
      workspaces: [workspace("w1")],
      projects: [project],
      agents: [busy],
      attention: [],
      terminals: [],
      setups: new Map(),
    });
    const descriptor = directory.workspaces.get("w1");
    expect(descriptor?.latestTab).toMatchObject({ kind: "agent", id: "run" });
    expect(descriptor?.status).toBe("running");
  });
});

it("groups managed workspace rows without fabricating a project after git init", () => {
  for (const branch of [undefined, "main"]) {
    const directory = toWorkspaceDirectory({
      workspaces: [workspace("scratch", { project_id: "", branch, title: "Parser spike" })],
      projects: [],
      agents: [],
      terminals: [],
      attention: [],
      setups: new Map(),
    });
    expect(directory.workspaces.get("scratch")?.project).toBeUndefined();
    expect(directory.workspaces.get("scratch")).toMatchObject({
      projectId: null,
      projectDisplayName: null,
      projectRootPath: null,
      projectKind: null,
      workspaceKind: branch ? "local_checkout" : "directory",
      gitRuntime: branch ? { currentBranch: branch } : null,
    });
    const groups = buildWorkspaceStructure({
      sessions: [
        {
          serverId: "host",
          projects: directory.projects.values(),
          workspaces: directory.workspaces.values(),
        },
      ],
    });
    expect(groups.projects).toEqual([]);
    expect(groups.unownedWorkspaceKeys).toHaveLength(1);
  }
});
