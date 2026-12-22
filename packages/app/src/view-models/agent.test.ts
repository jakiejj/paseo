import { describe, expect, it } from "vitest";
import type { WireAgent, WireProject, WireWorkspace } from "@/subscriptions/wire";
import { agentStatus, splitEffort, toAgent } from "./agent";
import { attentionByAgent } from "./attention";

function wireAgent(overrides: Partial<WireAgent> = {}): WireAgent {
  return {
    id: "a1",
    workspace_id: "w1",
    provider: "claude",
    title: "Fix the build",
    status: "idle",
    capabilities: ["set_mode"],
    archived: false,
    created_at: 1_000,
    updated_at: 2_000,
    ...overrides,
  };
}

const project: WireProject = {
  id: "p1",
  path: "/repo",
  name: "repo",
  git: true,
  created_at: 1,
};

const worktree: WireWorkspace = {
  id: "w1",
  project_id: "p1",
  kind: "worktree",
  path: "/repo/.paseo/feature",
  title: "feature",
  branch: "feature",
  archived: false,
  created_by_daemon: true,
  created_at: 1,
};

describe("toAgent", () => {
  it("maps an idle agent in a worktree", () => {
    const agent = toAgent(wireAgent({ mode: "plan", session_id: "s1" }), {
      serverId: "h1",
      workspace: worktree,
      project,
      extras: {
        pendingPermissions: [],
        providerModes: [{ id: "default", name: "Default" }],
      },
    });
    expect(agent).toMatchObject({
      serverId: "h1",
      id: "a1",
      status: "idle",
      turn: { phase: "idle" },
      title: "Fix the build",
      cwd: "/repo/.paseo/feature",
      workspaceId: "w1",
      currentModeId: "plan",
      persistence: { provider: "claude", sessionId: "s1" },
      requiresAttention: false,
      attentionReason: null,
      archivedAt: null,
      parentAgentId: null,
      labels: {},
      projectPlacement: {
        projectKey: "p1",
        projectName: "repo",
        workspaceName: "feature",
        checkout: {
          cwd: "/repo/.paseo/feature",
          isGit: true,
          currentBranch: "feature",
          isPaseoOwnedWorktree: true,
          mainRepoRoot: "/repo",
        },
      },
    });
    expect(agent.capabilities.supportsDynamicModes).toBe(true);
    expect(agent.capabilities.supportsSessionPersistence).toBe(true);
    // The agent's mode joins the provider's list when the provider does not name it.
    expect(agent.availableModes.map((m) => m.id)).toEqual(["default", "plan"]);
  });

  it("opens the turn for a running or blocked agent from the prompt time", () => {
    const agent = toAgent(wireAgent({ status: "blocked" }), {
      serverId: "h1",
      extras: { pendingPermissions: [], lastUserMessageAt: 1_500 },
    });
    expect(agent.status).toBe("running");
    expect(agent.turn).toMatchObject({ phase: "open", startedAt: new Date(1_500) });
    expect(agent.lastUserMessageAt).toEqual(new Date(1_500));
  });

  it("carries the background flag, as TS's agent snapshot", () => {
    const extras = { pendingPermissions: [] };
    expect(toAgent(wireAgent({ background: true }), { serverId: "h1", extras }).background).toBe(
      true,
    );
    expect(toAgent(wireAgent({}), { serverId: "h1", extras }).background).toBe(false);
  });

  it("carries the hidden flag that keeps an agent's tab from opening on its own", () => {
    const extras = { pendingPermissions: [] };
    expect(toAgent(wireAgent({ hidden: true }), { serverId: "h1", extras }).hidden).toBe(true);
    expect(toAgent(wireAgent({}), { serverId: "h1", extras }).hidden).toBe(false);
  });

  it("counts heartbeats separately from tasks that keep the agent waiting", () => {
    const extras = { pendingPermissions: [], heartbeatCount: 2 };
    expect(toAgent(wireAgent({}), { serverId: "h1", extras })).toMatchObject({
      backgroundWork: { count: 2, runningCount: 0, heartbeatCount: 2 },
      waitingOn: 0,
    });
    expect(toAgent(wireAgent({ background_tasks: 1 }), { serverId: "h1", extras })).toMatchObject({
      backgroundWork: { count: 3, runningCount: 1, heartbeatCount: 2 },
      waitingOn: 1,
    });
  });

  it("carries the live background task count, as TS's backgroundWork summary", () => {
    const extras = { pendingPermissions: [] };
    const running = toAgent(wireAgent({ background_tasks: 2 }), { serverId: "h1", extras });
    expect(running.waitingOn).toBe(2);
    expect(toAgent(wireAgent({ awaited_agents: 3 }), { serverId: "h1", extras }).waitingOn).toBe(3);
    expect(running.backgroundWork).toEqual({ count: 2 });
    expect(toAgent(wireAgent({}), { serverId: "h1", extras }).backgroundWork).toBeUndefined();
    const archived = toAgent(wireAgent({ background_tasks: 1, archived: true }), {
      serverId: "h1",
      extras,
    });
    expect(archived.waitingOn).toBeUndefined();
    expect(archived.backgroundWork).toBeUndefined();
  });

  it("splits a model[effort] id and turns other options into controls", () => {
    const agent = toAgent(wireAgent({ model: "gpt-6[high]" }), {
      serverId: "h1",
      extras: {
        pendingPermissions: [],
        options: [
          {
            id: "speed",
            name: "Speed",
            category: "other",
            current: "fast",
            choices: [{ id: "fast", name: "Fast" }],
          },
          { id: "effort", name: "Effort", category: "thought_level", current: "low", choices: [] },
        ],
      },
    });
    expect(agent.model).toBe("gpt-6");
    expect(agent.thinkingOptionId).toBe("high");
    expect(agent.controls).toEqual([
      { type: "select", key: "speed", label: "Speed", choices: [{ value: "fast", label: "Fast" }] },
    ]);
    expect(agent.options).toEqual({ speed: "fast" });
  });

  it("shows the default model as null and labels the parent", () => {
    const agent = toAgent(wireAgent({ model: "default", parent: "a0" }), {
      serverId: "h1",
      extras: { pendingPermissions: [] },
    });
    expect(agent.model).toBeNull();
    expect(agent.parentAgentId).toBe("a0");
    expect(agent.labels).toEqual({ "paseo.parent-agent-id": "a0" });
  });

  it("resolves a host-qualified parent ref to the bare parent id", () => {
    const agent = toAgent(wireAgent({ parent: "hst_host1/a0" }), {
      serverId: "h1",
      extras: { pendingPermissions: [] },
    });
    expect(agent.parentAgentId).toBe("a0");
    expect(agent.parentServerId).toBe("hst_host1");
    expect(agent.labels).toEqual({
      "paseo.parent-agent-id": "a0",
      "paseo.parent-server-id": "hst_host1",
    });
  });

  it("keeps a parent on the child's own server without a server label", () => {
    const agent = toAgent(wireAgent({ parent: "a0" }), {
      serverId: "h1",
      extras: { pendingPermissions: [] },
    });
    expect(agent.parentAgentId).toBe("a0");
    expect(agent.parentServerId).toBeNull();
    expect(agent.labels).toEqual({ "paseo.parent-agent-id": "a0" });
  });

  it("places an agent whose workspace is unknown under its workspace id", () => {
    const agent = toAgent(wireAgent(), { serverId: "h1", extras: { pendingPermissions: [] } });
    expect(agent.cwd).toBe("");
    expect(agent.projectPlacement).toMatchObject({ projectKey: "w1", checkout: { isGit: false } });
  });

  it("carries the attention badge", () => {
    const attention = attentionByAgent([
      {
        id: "x1",
        kind: "agent_finished",
        target: "a1",
        workspace_id: "w1",
        title: "",
        created_at: 5,
      },
    ]).get("a1");
    const agent = toAgent(wireAgent(), {
      serverId: "h1",
      attention,
      extras: { pendingPermissions: [] },
    });
    expect(agent).toMatchObject({
      requiresAttention: true,
      attentionReason: "finished",
      attentionTimestamp: new Date(5),
    });
  });
});

describe("attentionByAgent", () => {
  it("keeps each agent's newest item with a badge and skips other kinds", () => {
    const item = (id: string, kind: string, created_at: number, target = "a1") => ({
      id,
      kind,
      target,
      workspace_id: "w1",
      title: "",
      created_at,
    });
    const byAgent = attentionByAgent([
      item("1", "agent_finished", 1),
      item("2", "permission_pending", 3),
      item("3", "agent_error", 2),
      item("4", "terminal_waiting", 9, "t1"),
    ]);
    expect([...byAgent.keys()]).toEqual(["a1"]);
    expect(byAgent.get("a1")).toEqual({ reason: "permission", at: new Date(3) });
  });
});

describe("helpers", () => {
  it("splits efforts and maps statuses", () => {
    expect(splitEffort("gpt-6[low]")).toEqual({ model: "gpt-6", effort: "low" });
    expect(splitEffort("opus")).toEqual({ model: "opus", effort: null });
    expect(agentStatus("starting")).toBe("initializing");
    expect(agentStatus("closed")).toBe("closed");
  });
});
