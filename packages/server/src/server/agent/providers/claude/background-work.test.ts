import { describe, expect, test } from "vitest";

import { toBackgroundWorkInputs } from "./background-work.js";
import { ClaudeRuntimeSafety } from "./runtime-safety.js";

describe("toBackgroundWorkInputs", () => {
  test("maps shells, drops subagents and workflows", () => {
    expect(
      toBackgroundWorkInputs([
        { task_id: "bash-1", task_type: "local_bash", description: "sleep 20" },
        { task_id: "agent-1", task_type: "local_agent", description: "Explore" },
        { task_id: "wf-1", task_type: "local_workflow", description: "Run the spec workflow" },
        { task_id: "x-1", task_type: "remote_something", description: "  " },
        { task_id: "bash-2", task_type: "local_bash" },
      ]),
    ).toEqual([
      { id: "bash-1", kind: "shell", description: "sleep 20", canStop: true },
      { id: "x-1", kind: "other", description: null, canStop: false },
      { id: "bash-2", kind: "shell", description: null, canStop: true },
    ]);
  });
});

// The SDK sends inventory snapshots. RS sees the corresponding transcript deltas.
// Record each transition, including the interval when both tasks are active.
test("records Claude background work for RS parity", async () => {
  const shell = { task_id: "bash1", task_type: "local_bash", description: "Wait" };
  const mcp = { task_id: "mcp1", task_type: "mcp", description: "example/read" };
  function launch(
    name: string,
    id: string,
    description: string,
    content: string,
    toolUseResult: object,
  ) {
    return [
      {
        type: "assistant",
        message: { content: [{ type: "tool_use", id, name, input: { description } }] },
      },
      {
        type: "user",
        message: { content: [{ type: "tool_result", tool_use_id: id, content }] },
        toolUseResult,
      },
    ];
  }
  function finish(id: string) {
    return [
      {
        type: "queue-operation",
        operation: "enqueue",
        content: `<task-notification><task-id>${id}</task-id><status>completed</status></task-notification>`,
      },
    ];
  }
  const steps = [
    {
      rows: launch("Bash", "call1", "Wait", "Command running in background with ID: bash1.", {
        backgroundTaskId: "bash1",
        timedOutAfterMs: 180000,
      }),
      tasks: [shell],
    },
    {
      rows: launch(
        "mcp__example__read",
        "call2",
        "Read",
        'MCP tool "example/read" was moved to the background as task mcp1 so that a message that arrived while it was running can reach you.',
        {},
      ),
      tasks: [shell, mcp],
    },
    { rows: finish(shell.task_id), tasks: [mcp] },
    { rows: finish(mcp.task_id), tasks: [] },
  ];
  const records = steps.map(({ rows, tasks }) => ({
    rows,
    expected: toBackgroundWorkInputs(tasks).map(({ id, kind, description }) => ({
      id,
      kind,
      description,
    })),
  }));
  await expect(
    records.map((record) => JSON.stringify(record)).join("\n") + "\n",
  ).toMatchFileSnapshot(
    "../../../../../../../rust/crates/agents/tests/fixtures/claude-background.jsonl",
  );
});

// Claude publishes wakeups in Stop hooks separately from the task roster.
// Record both sources so an update to one cannot erase the other.
test("records Claude scheduled wakeups for RS parity", async () => {
  const runtime = new ClaudeRuntimeSafety();
  const wake = { id: "one", schedule: "12 19 14 12 *", recurring: false, prompt: "" };
  const recurring = { ...wake, id: "daily", schedule: "0 9 * * *", recurring: true };
  const steps = [
    { session_crons: [recurring, wake] },
    { tasks: [{ task_id: "bash1", task_type: "local_bash", description: "Wait" }] },
    { session_crons: [recurring, { ...wake, id: "two" }] },
    { session_crons: [recurring] },
  ];
  const records = steps.map((step) => {
    const items = step.tasks
      ? runtime.observe({
          type: "system",
          subtype: "background_tasks_changed",
          tasks: step.tasks,
          uuid: "00000000-0000-0000-0000-000000000001",
          session_id: "session",
        })
      : runtime.observeStop(step.session_crons);
    expect(items).toBeDefined();
    return {
      session_crons: step.session_crons,
      tasks: step.tasks,
      expected: items?.map(({ id, kind, description }) => ({ id, kind, description })),
    };
  });
  await expect(
    records.map((record) => JSON.stringify(record)).join("\n") + "\n",
  ).toMatchFileSnapshot(
    "../../../../../../../rust/crates/agents/tests/fixtures/claude-wakeups.jsonl",
  );
});
