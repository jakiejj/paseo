import { describe, expect, it } from "vitest";
import type {
  WireAgent,
  WireAttention,
  WireProject,
  WireTerminal,
  WireWorkspace,
} from "@/subscriptions/wire";
import { buildWorkspaceStructureProjects } from "@/projects/workspace-structure";
import { toWorkspaceDirectory, workspaceStatus } from "./workspace";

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

  it("ranks needs input over failed over running", () => {
    expect(workspaceStatus([agent("a", "running"), agent("b", "blocked")], [], [])).toBe(
      "needs_input",
    );
    expect(workspaceStatus([agent("a", "running"), agent("b", "error")], [], [])).toBe("failed");
    expect(workspaceStatus([agent("a", "starting")], [attention("agent_finished")], [])).toBe(
      "running",
    );
  });
});

describe("toWorkspaceDirectory", () => {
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

  it("counts an open on any device: a workspace another device opened is recent here", () => {
    // Client B never saw client A's click: only the host's stored open reaches it.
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
    expect(directory.workspaces.get("w1")?.statusEnteredAt?.getTime()).toBe(7_000);
    expect(directory.workspaces.get("w2")?.statusEnteredAt).toBeNull();
  });

  it("takes the later of an open and a turn, and a turn does not undo an open", () => {
    const later_turn = toWorkspaceDirectory({
      workspaces: [{ ...workspace("w1"), last_opened_at: 2_000 }],
      projects: [project],
      agents: [{ ...agent("a1", "idle"), last_turn_at: 9_000 }],
      attention: [],
      terminals: [],
      setups: new Map(),
    });
    expect(later_turn.workspaces.get("w1")?.statusEnteredAt?.getTime()).toBe(9_000);
    const later_open = toWorkspaceDirectory({
      workspaces: [{ ...workspace("w1"), last_opened_at: 9_000 }],
      projects: [project],
      agents: [{ ...agent("a1", "idle"), last_turn_at: 2_000 }],
      attention: [],
      terminals: [],
      setups: new Map(),
    });
    expect(later_open.workspaces.get("w1")?.statusEnteredAt?.getTime()).toBe(9_000);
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

    const grouped = buildWorkspaceStructureProjects({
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
    });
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
    const grouped = buildWorkspaceStructureProjects({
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
    });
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
