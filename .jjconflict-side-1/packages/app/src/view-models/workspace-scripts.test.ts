import { describe, expect, it } from "vitest";
import type { WireTerminal } from "@/subscriptions/wire";
import { changedScriptWorkspaces, toWorkspaceScripts } from "./workspace-scripts";

function terminal(
  id: string,
  fields: Partial<WireTerminal> & Pick<WireTerminal, "workspace_id">,
): WireTerminal {
  return {
    id,
    title: id,
    cols: 80,
    rows: 24,
    running: false,
    created_at: 1,
    ...fields,
  };
}

const byId = (...terminals: WireTerminal[]) => new Map(terminals.map((t) => [t.id, t]));

describe("toWorkspaceScripts", () => {
  it("maps a running script to its terminal and a stopped one to its newest run's exit code", () => {
    const scripts = toWorkspaceScripts(
      "w1",
      [
        { name: "dev", command: "npm run dev", terminal_id: "t3" },
        { name: "test", command: "npm test" },
        { name: "lint", command: "npm run lint" },
      ],
      [
        terminal("t1", { workspace_id: "w1", script: "test", exit_code: 1, created_at: 1 }),
        terminal("t2", { workspace_id: "w1", script: "test", exit_code: 0, created_at: 2 }),
        terminal("t3", { workspace_id: "w1", script: "dev", running: true }),
        terminal("t4", { workspace_id: "w2", script: "lint", exit_code: 2 }),
      ],
    );
    expect(scripts).toEqual([
      expect.objectContaining({
        scriptName: "dev",
        type: "script",
        lifecycle: "running",
        exitCode: null,
        terminalId: "t3",
      }),
      expect.objectContaining({ scriptName: "test", lifecycle: "stopped", exitCode: 0 }),
      expect.objectContaining({ scriptName: "lint", lifecycle: "stopped", exitCode: null }),
    ]);
  });
});

describe("changedScriptWorkspaces", () => {
  it("reports workspaces whose script terminals started, exited, appeared or went away", () => {
    const before = byId(
      terminal("t1", { workspace_id: "w1", script: "dev", running: true }),
      terminal("t2", { workspace_id: "w2", script: "dev", running: true }),
      terminal("t3", { workspace_id: "w3", script: "dev", running: true }),
      terminal("t4", { workspace_id: "w4" }),
    );
    const after = byId(
      terminal("t1", { workspace_id: "w1", script: "dev", running: false, exit_code: 1 }),
      terminal("t3", { workspace_id: "w3", script: "dev", running: true, title: "renamed" }),
      terminal("t4", { workspace_id: "w4", running: true }),
      terminal("t5", { workspace_id: "w5", script: "test", running: true }),
    );
    expect([...changedScriptWorkspaces(before, after)].sort()).toEqual(["w1", "w2", "w5"]);
  });
});
