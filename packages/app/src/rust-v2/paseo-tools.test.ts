import { describe, expect, it } from "vitest";
import {
  buildPaseoToolDisplay,
  getPaseoToolCreatedAgentModel,
  getPaseoToolTargetAgentId,
  PASEO_TOOL_NAMES,
} from "@getpaseo/protocol/paseo-tool-presentation/index";
import type { ToolCallDetail } from "@getpaseo/protocol/agent-types";
import { toCatalogToolCall } from "./paseo-tools";

function shown(tool: string, input: unknown, output: unknown = null) {
  const call = toCatalogToolCall({
    name: `mcp__paseo__${tool}`,
    mcp: { server: "paseo", tool },
    detail: { type: "unknown", input, output },
  });
  return { ...call, display: buildPaseoToolDisplay({ ...call, toolName: call.name }) };
}

describe("Paseo tool calls of the Rust daemon", () => {
  it("shows the provider, model and host of a created agent", () => {
    const call = shown("agent_create", {
      provider: "claude",
      model: "claude-opus-5-6",
      title: "Fix the build",
      prompt: "Do it",
      workspace_id: "wks_1",
      host: "hst_2",
    });
    expect(call.display).toEqual({ displayName: "Create agent", summary: "Fix the build" });
    expect(getPaseoToolCreatedAgentModel(call.name, call.detail, call.mcp)).toEqual({
      provider: "claude",
      model: "claude-opus-5-6",
      serverId: "hst_2",
    });
    expect(call.detail).toMatchObject({
      input: { initialPrompt: "Do it", workspaceId: "wks_1" },
    });
  });

  it("names the agent a call acts on and summarizes a message", () => {
    const sent = shown("agent_prompt", { id: "agt_1", text: "Ship it" });
    expect(sent.display).toEqual({ displayName: "Send message", summary: "Ship it" });
    expect(getPaseoToolTargetAgentId(sent.name, sent.detail, sent.mcp)).toBe("agt_1");
  });

  it("reads a schedule's cadence and tells resuming from pausing", () => {
    expect(
      shown("schedule_create", {
        prompt: "Check",
        cadence: { type: "cron", expression: "0 9 * * *", timezone: "UTC" },
      }),
    ).toMatchObject({
      display: { displayName: "Create schedule", summary: "0 9 * * *" },
      detail: { input: { cron: "0 9 * * *", timezone: "UTC" } },
    });
    expect(shown("schedule_pause", { id: "s", paused: true }).display?.displayName).toBe(
      "Pause schedule",
    );
    expect(shown("schedule_pause", { id: "s", paused: false }).display?.displayName).toBe(
      "Resume schedule",
    );
  });

  it("gives the catalog the fields of a wrapped result, and keeps any other result", () => {
    const fields = { agentId: "agt_1", status: "running" };
    const result = { id: "agt_1", status: "running" };
    for (const output of [{ output: result }, { output: JSON.stringify(result) }, result]) {
      expect(shown("agent_create", {}, output).detail).toMatchObject({ output: fields });
    }
    const text = { output: "refused" };
    expect(shown("agent_create", {}, text).detail).toMatchObject({ output: text });
  });

  it("leaves other calls alone", () => {
    const detail: ToolCallDetail = { type: "unknown", input: { id: "1" }, output: null };
    const calls = [
      { name: "Read", detail },
      { name: "mcp__other__agent_create", mcp: { server: "other", tool: "agent_create" }, detail },
      { name: "mcp__paseo__agent_wait", mcp: { server: "paseo", tool: "agent_wait" }, detail },
    ];
    for (const call of calls) expect(toCatalogToolCall(call)).toBe(call);
  });

  it("translates only to tools the catalog has", () => {
    const tools = ["agent_steer", "workspace_create", "script_start", "terminal_input"];
    for (const tool of [...tools, "agent_permission_respond", "heartbeat_delete", "host_list"]) {
      const { mcp } = shown(tool, {});
      expect(PASEO_TOOL_NAMES).toContain(mcp?.tool);
    }
  });
});
