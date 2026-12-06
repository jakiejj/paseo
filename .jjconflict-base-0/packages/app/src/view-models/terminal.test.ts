import { describe, expect, it } from "vitest";
import type { WireAttention, WireTerminal, WireWorkspace } from "@/subscriptions/wire";
import { toTerminalList, toTerminalListEntry } from "./terminal";

function terminal(id: string, overrides: Partial<WireTerminal> = {}): WireTerminal {
  return {
    id,
    workspace_id: "w1",
    title: "sh",
    cols: 80,
    rows: 24,
    running: true,
    created_at: 1,
    ...overrides,
  };
}

function workspace(id: string, path: string): WireWorkspace {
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

function waiting(target: string, reason?: string): WireAttention {
  return {
    id: `at-${target}`,
    kind: "terminal_waiting",
    target,
    workspace_id: "w1",
    title: "sh",
    created_at: 1000,
    ...(reason ? { reason } : {}),
  };
}

const repo = workspace("w1", "/repo");

describe("toTerminalListEntry", () => {
  it("maps a terminal with its workspace path and script name", () => {
    expect(
      toTerminalListEntry(terminal("t1", { script: "dev", title: "npm run dev" }), {
        workspace: repo,
        waiting: undefined,
      }),
    ).toEqual({
      id: "t1",
      name: "dev",
      title: "npm run dev",
      cwd: "/repo",
      workspaceId: "w1",
      createdAt: new Date(1).toISOString(),
      isScript: true,
      activity: null,
    });
  });

  it("shows terminal_waiting attention with its reason", () => {
    const entry = (reason?: string) =>
      toTerminalListEntry(terminal("t1"), { workspace: repo, waiting: waiting("t1", reason) })
        .activity;
    expect(entry("finished")).toEqual({
      state: "attention",
      attentionReason: "finished",
      changedAt: 1000,
    });
    expect(entry("needs_input")).toEqual({
      state: "attention",
      attentionReason: "needs_input",
      changedAt: 1000,
    });
    expect(entry()).toMatchObject({ attentionReason: "finished" });
  });

  it("maps shell-integration activity, which wins over a waiting item", () => {
    const activity = (value: string, item?: WireAttention) =>
      toTerminalListEntry(terminal("t1", { activity: value }), { workspace: repo, waiting: item })
        .activity;
    expect(activity("running")).toEqual({ state: "working", changedAt: 1 });
    expect(activity("needs_input")).toEqual({
      state: "attention",
      attentionReason: "needs_input",
      changedAt: 1,
    });
    expect(activity("idle")).toEqual({ state: "idle", changedAt: 1 });
    expect(activity("running", waiting("t1", "finished"))).toEqual({
      state: "working",
      changedAt: 1000,
    });
    expect(activity("idle", waiting("t1", "finished"))).toMatchObject({ state: "attention" });
  });
});

describe("toTerminalList", () => {
  const topics = {
    terminals: new Map([
      ["t1", terminal("t1")],
      ["t2", terminal("t2", { workspace_id: "w2" })],
    ]),
    workspaces: new Map([
      ["w1", repo],
      ["w2", workspace("w2", "/other")],
    ]),
    attention: new Map([["at-t2", waiting("t2")]]),
  };

  it("lists one workspace's terminals, or all of them", () => {
    expect(toTerminalList({ workspaceId: "w1" }, topics).map((t) => t.id)).toEqual(["t1"]);
    const all = toTerminalList({ workspaceId: null }, topics);
    expect(all.map((t) => [t.id, t.cwd])).toEqual([
      ["t1", "/repo"],
      ["t2", "/other"],
    ]);
    expect(all[1].activity).toMatchObject({ state: "attention" });
  });
});
