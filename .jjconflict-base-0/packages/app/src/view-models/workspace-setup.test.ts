import { describe, expect, it } from "vitest";
import type { WireWorkspace, WireWorkspaceSetup } from "@/subscriptions/wire";
import { toSetupSnapshot } from "./workspace-setup";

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

function run(status: WireWorkspaceSetup["status"]): WireWorkspaceSetup {
  return {
    workspace_id: "w2",
    status,
    started_at: 1,
    commands: [
      { command: "npm i", status: "succeeded", exit_code: 0, duration_ms: 40, log: "ok\n" },
      { command: "make", status, log: "boom\n", ...(status === "failed" ? { exit_code: 2 } : {}) },
      { command: "echo never", status: "pending", log: "" },
    ],
  };
}

describe("toSetupSnapshot", () => {
  it("lists the commands that started, 1-based, with the worktree as cwd", () => {
    expect(toSetupSnapshot(run("running"), worktree)).toEqual({
      status: "running",
      error: null,
      detail: {
        type: "worktree_setup",
        worktreePath: "/wt/x",
        branchName: "x",
        log: "ok\nboom\n",
        commands: [
          {
            index: 1,
            command: "npm i",
            cwd: "/wt/x",
            log: "ok\n",
            status: "completed",
            exitCode: 0,
            durationMs: 40,
          },
          {
            index: 2,
            command: "make",
            cwd: "/wt/x",
            log: "boom\n",
            status: "running",
            exitCode: null,
          },
        ],
      },
    });
  });

  it("maps a failed run and flags a truncated log", () => {
    const failed = run("failed");
    failed.commands[1] = { ...failed.commands[1], truncated: true };
    failed.error = "spawn failed";
    const snapshot = toSetupSnapshot(failed, undefined);
    expect(snapshot).toMatchObject({
      status: "failed",
      error: "spawn failed",
      detail: {
        worktreePath: "",
        branchName: "",
        truncated: true,
        commands: [{ index: 1 }, { index: 2, status: "failed", exitCode: 2 }],
      },
    });
  });
});
