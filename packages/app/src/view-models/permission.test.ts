import { describe, expect, it } from "vitest";
import type { WirePendingPermission, WireTimelineItem } from "@/subscriptions/wire";
import { toPermissionRequest } from "./permission";

function row(overrides: Partial<WirePendingPermission> = {}): WirePendingPermission {
  return {
    agent_id: "a1",
    request_id: "r1",
    item_id: "i1",
    title: "Run tests",
    created_at: 1,
    options: [
      { id: "yes", kind: "allow_once", name: "Allow" },
      { id: "no", kind: "reject_once", name: "Reject" },
    ],
    ...overrides,
  };
}

function item(id: string, data: Record<string, unknown>): WireTimelineItem {
  return { id, agent_id: "a1", index: 0, kind: "permission", done: false, created_at: 1, data };
}

describe("toPermissionRequest", () => {
  it("falls back to the row's title and options without a timeline item", () => {
    const request = toPermissionRequest(row(), "claude");
    expect(request).toMatchObject({
      id: "r1",
      provider: "claude",
      name: "Run tests",
      kind: "tool",
      title: "Run tests",
      actions: [
        { id: "yes", label: "Allow", behavior: "allow" },
        { id: "no", label: "Reject", behavior: "deny" },
      ],
    });
  });

  it("shows a plan request as a plan card", () => {
    const request = toPermissionRequest(
      row(),
      "claude",
      item("i1", { title: "Ready to code?", detail: { type: "plan", text: "1. Do it" } }),
    );
    expect(request.kind).toBe("plan");
    expect(request.title).toBe("Ready to code?");
    expect(request.input).toMatchObject({ plan: "1. Do it" });
  });

  it("takes the detail from the tool call when the permission item only names it", () => {
    const tool: WireTimelineItem = {
      ...item("t1", { tool_call_id: "c1", detail: { type: "plan", text: "Plan" } }),
      kind: "tool_call",
    };
    const request = toPermissionRequest(row({ tool_call_id: "c1" }), "claude", undefined, tool);
    expect(request.kind).toBe("plan");
  });

  it("names the MCP server and tool of the request, or of the call it names", () => {
    const mcp = { server: "test_mcp", tool: "echo_ping" };
    const own = toPermissionRequest(row(), "claude", item("i1", { title: "echo", mcp }));
    expect(own.mcp).toEqual(mcp);
    expect(toPermissionRequest(row({ mcp }), "claude").mcp).toEqual(mcp);
    const tool: WireTimelineItem = {
      ...item("t1", { tool_call_id: "c1", kind: "other", mcp }),
      kind: "tool_call",
    };
    const fromCall = toPermissionRequest(row({ tool_call_id: "c1" }), "claude", undefined, tool);
    expect(fromCall.mcp).toEqual(mcp);
    expect(toPermissionRequest(row(), "claude")).not.toHaveProperty("mcp");
  });

  it("builds the question form from the row's questions with unique headers", () => {
    const request = toPermissionRequest(
      row({
        title: "Pick",
        options: [{ id: "submit", kind: "allow_once", name: "Submit" }],
        questions: [
          { field: "path", question: "Which path?", header: "Path", options: [] },
          { field: "path2", question: "Other path?", header: "Path", multiSelect: true },
        ],
      }),
      "codex",
    );
    expect(request.kind).toBe("question");
    expect(request.input).toEqual({
      questions: [
        {
          question: "Which path?",
          header: "Path",
          options: [],
          multiSelect: false,
          allowOther: true,
          field: "path",
        },
        {
          question: "Other path?",
          header: "Path (2)",
          options: [],
          multiSelect: true,
          allowOther: true,
          field: "path2",
        },
      ],
    });
  });
});
