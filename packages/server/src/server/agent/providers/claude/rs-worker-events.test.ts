import { expect, it } from "vitest";
import type { AgentStreamEvent, AgentTimelineItem } from "../../agent-sdk-types.js";
import type { ProviderSubagentInputEvent } from "../../provider-subagents/store.js";
import { ClaudeWorkerEvents } from "./rs-worker-events.js";

function capture() {
  const updates: unknown[] = [];
  const events = new ClaudeWorkerEvents("session", (method, params) => {
    expect(method).toBe("session/update");
    expect(params.sessionId).toBe("session");
    updates.push(params.update);
  });
  const observe = (event: AgentStreamEvent) => events.observe(event);
  const timeline = (item: AgentTimelineItem) =>
    observe({ provider: "claude", type: "timeline", item });
  const child = (event: ProviderSubagentInputEvent) =>
    observe({ provider: "claude", type: "provider_subagent", event });
  return { events, observe, updates, timeline, child };
}

it("preserves provider deltas and tool ids without interpreting text as work", () => {
  const { timeline, updates } = capture();
  timeline({ type: "user_message", text: "already on the RS timeline", clientMessageId: "rs" });
  timeline({ type: "reasoning", text: "step" });
  timeline({ type: "assistant_message", text: "Async agent launched successfully." });
  const tool = { type: "tool_call", callId: "t", name: "Bash", error: null } as const;
  timeline({ ...tool, status: "running", detail: { type: "shell", command: "pwd" } });
  timeline({
    ...tool,
    status: "completed",
    detail: { type: "shell", command: "pwd", output: "/tmp", exitCode: 0 },
  });
  expect(updates).toMatchObject([
    { sessionUpdate: "agent_thought_chunk", content: { type: "text", text: "step" } },
    {
      sessionUpdate: "agent_message_chunk",
      content: { type: "text", text: "Async agent launched successfully." },
    },
    {
      sessionUpdate: "tool_call",
      toolCallId: "t",
      kind: "execute",
      status: "in_progress",
      rawInput: { command: "pwd" },
    },
    {
      sessionUpdate: "tool_call_update",
      toolCallId: "t",
      status: "completed",
      rawOutput: { output: "/tmp", exitCode: 0 },
    },
  ]);
});

it("forwards a live prompt RS did not send, such as a Claude Code plugin's", () => {
  const { timeline, updates } = capture();
  timeline({ type: "user_message", text: "sent by RS", clientMessageId: "rs" });
  timeline({ type: "user_message", text: "from a plugin" });
  expect(updates).toEqual([
    { sessionUpdate: "user_message_chunk", content: { type: "text", text: "from a plugin" } },
  ]);
});

it("replaces the inventory and keeps subagent status through partial updates", () => {
  const { observe, child, updates, events } = capture();
  observe({
    provider: "claude",
    type: "background_work",
    items: [
      { id: "bg", kind: "shell", canStop: true, description: "scan" },
      { id: "mcp", kind: "other", description: null },
    ],
  });
  child({
    type: "upsert",
    id: "c",
    status: "running",
    parentSubagentId: "p",
    timestamp: "2026-01-01T00:00:00Z",
  });
  child({ type: "timeline", id: "c", item: { type: "assistant_message", text: "private" } });
  expect(updates).toHaveLength(2);
  expect(updates.at(-1)).toMatchObject({
    sessionUpdate: "paseo_background_tasks",
    canStopRuntime: false,
    tasks: [
      { id: "bg", canStop: true },
      { id: "mcp", canStop: false },
    ],
    subagents: [
      { id: "c", status: "running", parent_subagent_id: "p", created_at: Date.UTC(2026, 0, 1) },
    ],
  });
  child({ type: "upsert", id: "c", status: "completed" });
  child({ type: "upsert", id: "c", title: "new", parentSubagentId: null });
  observe({ provider: "claude", type: "background_work", items: null });
  expect(updates.at(-1)).toMatchObject({
    tasks: [],
    subagents: [{ status: "completed", title: "new", parent_subagent_id: null }],
  });
  child({ type: "remove", id: "c" });
  events.setCanStopRuntime(true);
  expect(updates.at(-1)).toMatchObject({ tasks: [], subagents: [], canStopRuntime: true });
});

it("reports idle apart from background work and labels each task for Rust", () => {
  const updates: unknown[] = [];
  const events = new ClaudeWorkerEvents(
    "session",
    (_method, params) => updates.push(params.update),
    (item) => "label-" + item.id,
  );
  events.observe({
    provider: "claude",
    type: "background_work",
    items: [{ id: "bg", kind: "shell", canStop: true }],
  });
  events.setCanStopRuntime(false, true);
  expect(updates.at(-1)).toMatchObject({
    tasks: [{ id: "bg", safetyId: "label-bg" }],
    canStopRuntime: false,
    idle: true,
  });
  events.observe({ type: "turn_started", provider: "claude", turnId: "a" });
  expect(events.inventory()).toMatchObject({ canStopRuntime: false, idle: false });
});

it("sends safety before turn ends and reserves async tasks for autonomous turns", () => {
  const { observe, updates, events } = capture();
  events.setForeground(true);
  observe({ type: "turn_started", provider: "claude" });
  observe({ type: "turn_completed", provider: "claude" });
  expect(updates).toMatchObject([
    { sessionUpdate: "paseo_background_tasks", canStopRuntime: false },
  ]);
  events.setForeground(false);
  events.setCanStopRuntime(true);
  observe({ type: "turn_started", provider: "claude", turnId: "a" });
  observe({ type: "turn_canceled", provider: "claude", turnId: "a", reason: "stop" });
  expect(updates.slice(-3)).toMatchObject([
    { sessionUpdate: "async_task_spawned", taskType: "turn", asyncTaskId: "a" },
    { sessionUpdate: "paseo_background_tasks", canStopRuntime: false },
    { sessionUpdate: "async_task_state_update", asyncTaskId: "a", state: "stopped" },
  ]);
});

it("ignores stale terminals without ending the current Claude turn or publishing old usage", () => {
  const { observe, updates, events } = capture();
  observe({ type: "turn_started", provider: "claude", turnId: "current" });
  observe({
    type: "turn_completed",
    provider: "claude",
    turnId: "prior",
    usage: { contextWindowUsedTokens: 10, contextWindowMaxTokens: 100 },
  });
  observe({ type: "turn_failed", provider: "claude", turnId: "prior", error: "late failure" });
  observe({ type: "turn_canceled", provider: "claude", turnId: "prior", reason: "late cancel" });
  expect(updates).toHaveLength(1);
  expect(events.activeTurnId).toBe("current");
  observe({ type: "turn_completed", provider: "claude", turnId: "current" });
  expect(updates.at(-1)).toMatchObject({
    sessionUpdate: "async_task_state_update",
    asyncTaskId: "current",
    state: "completed",
  });
  events.setForeground(true);
  observe({ type: "turn_started", provider: "claude", turnId: "next" });
  observe({ type: "turn_canceled", provider: "claude", turnId: "current", reason: "late cancel" });
  expect(events.cancelled).toBe(false);
  expect(events.activeTurnId).toBe("next");
  observe({ type: "turn_canceled", provider: "claude", reason: "untagged" });
  expect(events.cancelled).toBe(true);
  expect(events.activeTurnId).toBeUndefined();
});

it("replays historical prompts without reopening old autonomous work", () => {
  const { events, updates } = capture();
  events.observe(
    { type: "timeline", provider: "claude", item: { type: "user_message", text: "prompt" } },
    true,
  );
  events.observe({ type: "turn_started", provider: "claude" }, true);
  events.observe(
    {
      type: "provider_subagent",
      provider: "claude",
      event: { type: "upsert", id: "old", status: "running" },
    },
    true,
  );
  events.setCanStopRuntime(true);
  expect(updates).toMatchObject([
    { sessionUpdate: "user_message_chunk", content: { type: "text", text: "prompt" } },
    { sessionUpdate: "paseo_background_tasks", canStopRuntime: true, subagents: [] },
  ]);
});

it("keeps finished children on reload and preserves a fresher live upsert", () => {
  const { events, updates, child } = capture();
  child({ type: "upsert", id: "live", status: "running" });
  for (const id of ["past", "live"]) {
    events.observe(
      {
        type: "provider_subagent",
        provider: "claude",
        event: { type: "upsert", id, status: "completed" },
      },
      true,
    );
  }
  events.setCanStopRuntime(true);
  expect(updates.at(-1)).toMatchObject({
    canStopRuntime: false,
    subagents: [
      { id: "live", status: "running" },
      { id: "past", status: "completed" },
    ],
  });
  events.setCanStopRuntime(true);
  expect(updates).toHaveLength(2);
});

it("requires a fresh provider safety check when the last task disappears", () => {
  const { events, observe, updates } = capture();
  events.setCanStopRuntime(true);
  observe({
    provider: "claude",
    type: "background_work",
    items: [{ id: "wake", kind: "other", description: null }],
  });
  observe({ provider: "claude", type: "background_work", items: [] });
  expect(updates.at(-1)).toMatchObject({ tasks: [], canStopRuntime: false });
  events.setCanStopRuntime(true);
  expect(updates.at(-1)).toMatchObject({ tasks: [], canStopRuntime: true });
});

it("reports Claude context usage during streaming and at turn completion", () => {
  const { observe, updates } = capture();
  observe({
    type: "usage_updated",
    provider: "claude",
    usage: { contextWindowMaxTokens: 5000, contextWindowUsedTokens: 100 },
  });
  observe({
    type: "turn_completed",
    provider: "claude",
    usage: { contextWindowMaxTokens: 5000, contextWindowUsedTokens: 113, totalCostUsd: 0.02 },
  });
  expect(updates.slice(0, 2)).toEqual([
    { sessionUpdate: "usage_update", used: 100, size: 5000 },
    {
      sessionUpdate: "usage_update",
      used: 113,
      size: 5000,
      cost: { amount: 0.02, currency: "USD" },
    },
  ]);
});

it("relays the full session metrics and their removal independently of usage", () => {
  const { observe, updates } = capture();
  const metrics = [{ label: "Cache", value: "80%" }];
  observe({ type: "session_metrics_updated", provider: "claude", metrics });
  observe({ type: "session_metrics_updated", provider: "claude", metrics: [] });
  expect(updates).toEqual([
    { sessionUpdate: "paseo_session_metrics", metrics },
    { sessionUpdate: "paseo_session_metrics", metrics: [] },
  ]);
});

it("ignores a denied result after cancellation of the same tool for RS parity", () => {
  const { timeline, observe, updates } = capture();
  const tool = {
    type: "tool_call",
    name: "Bash",
    callId: "a",
    error: null,
    detail: { type: "shell", command: "cat seed" },
  } as const;
  timeline({ ...tool, status: "running" });
  timeline({ ...tool, status: "canceled" });
  observe({ type: "turn_canceled", provider: "claude", reason: "stop" });
  const count = updates.length;
  timeline({ ...tool, name: "tool", status: "failed", error: "Permission request denied" });
  expect(updates).toHaveLength(count);
  timeline({ ...tool, callId: "b", status: "failed" });
  expect(updates.at(-1)).toMatchObject({ toolCallId: "b", status: "failed" });
  timeline({ ...tool, status: "canceled" });
  observe({ type: "turn_started", provider: "claude" });
  timeline({ ...tool, status: "failed" });
  expect(updates.at(-1)).toMatchObject({ toolCallId: "a", status: "failed" });
});

// claude/agent.test.ts "maps a WebSearch result from the structured Output on the SDK user message".
it("keeps a WebSearch's results, annotations and tool name for the RS search detail", () => {
  const { timeline, updates } = capture();
  timeline({
    type: "tool_call",
    callId: "srvtoolu_web",
    name: "WebSearch",
    status: "completed",
    error: null,
    detail: {
      type: "search",
      query: "react native onLayout nativeEvent",
      toolName: "web_search",
      webResults: [{ title: "Improved width measurement", url: "https://example.com/onlayout" }],
      annotations: ["Here's what the search found."],
      durationSeconds: 3.1,
    },
  });
  expect(updates).toMatchObject([
    {
      sessionUpdate: "tool_call",
      kind: "search",
      rawInput: { query: "react native onLayout nativeEvent" },
      rawOutput: {
        toolName: "web_search",
        results: [{ title: "Improved width measurement", url: "https://example.com/onlayout" }],
        annotations: ["Here's what the search found."],
      },
    },
  ]);
});
