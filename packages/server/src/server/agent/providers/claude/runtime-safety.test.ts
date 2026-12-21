import { RecordedClaudeRuntimeSafety } from "./rs-runtime-safety.js";
import type { SDKMessage } from "@anthropic-ai/claude-agent-sdk";
import { expect, test } from "vitest";
import { ClaudeRuntimeSafety } from "./runtime-safety.js";

const message = (value: unknown) => value as SDKMessage;

test("enriches only live tasks with their correlated launch metadata", () => {
  const runtime = new ClaudeRuntimeSafety();
  runtime.observe(
    message({
      type: "assistant",
      message: {
        content: [
          {
            type: "tool_use",
            id: "tool-1",
            name: "Monitor",
            input: { description: "Watch build", command: "tail -f build.log" },
          },
          { type: "tool_use", id: "old", name: "Bash", input: { command: "old command" } },
        ],
      },
    }),
  );
  runtime.observe(
    message({ type: "system", subtype: "task_started", task_id: "task-1", tool_use_id: "tool-1" }),
  );
  expect(
    runtime.observe(
      message({
        type: "system",
        subtype: "background_tasks_changed",
        tasks: [{ task_id: "task-1", task_type: "local_bash", description: "Watch build" }],
      }),
    ),
  ).toEqual([
    {
      id: "task-1",
      kind: "monitor",
      description: "Watch build",
      command: "tail -f build.log",
      canStop: true,
    },
  ]);
  expect(
    runtime.observe(message({ type: "system", subtype: "background_tasks_changed", tasks: [] })),
  ).toEqual([]);
});

test("keeps the runtime while Claude's last Stop hook lists session crons", () => {
  const runtime = new ClaudeRuntimeSafety();
  runtime.observe(message({ type: "system", subtype: "init", claude_code_version: "2.1.321" }));
  const cron = { id: "99eb0b69", schedule: "0 */6 * * *", recurring: true, prompt: "say hi" };

  runtime.observeStop([cron]);
  expect(runtime.canStopRuntime()).toBe(false);

  runtime.observeStop(undefined);
  expect(runtime.canStopRuntime()).toBe(false);

  runtime.observeStop([]);
  expect(runtime.canStopRuntime()).toBe(true);

  runtime.observeStop([cron]);
  runtime.reset();
  runtime.observe(message({ type: "system", subtype: "init", claude_code_version: "2.1.321" }));
  expect(runtime.canStopRuntime()).toBe(true);
});

test("holds the runtime when a turn that called a cron tool ends without a Stop hook", () => {
  const runtime = new ClaudeRuntimeSafety();
  runtime.observe(message({ type: "system", subtype: "init", claude_code_version: "2.1.321" }));
  const callTool = (name: string) =>
    runtime.observe(
      message({
        type: "assistant",
        message: { content: [{ type: "tool_use", id: `${name}-1`, name, input: {} }] },
      }),
    );

  // The turn schedules a cron and is interrupted, so no Stop hook reports it.
  callTool("CronCreate");
  expect(runtime.canStopRuntime()).toBe(false);

  runtime.observeStop([{ id: "99eb0b69", schedule: "0 */6 * * *", recurring: true, prompt: "hi" }]);
  callTool("CronDelete");
  runtime.observeStop([]);
  expect(runtime.canStopRuntime()).toBe(true);

  callTool("ScheduleWakeup");
  expect(runtime.canStopRuntime()).toBe(false);
});

test("withdrawing a prompt before init restores stoppability", () => {
  const runtime = new ClaudeRuntimeSafety();
  runtime.notePromptSent();
  expect(runtime.canStopRuntime()).toBe(false);

  runtime.notePromptWithdrawn();
  expect(runtime.canStopRuntime()).toBe(true);
});

test("a withdrawn prompt does not clear a turn the process already announced", () => {
  // A CLI older than 2.1.292 never publishes a roster, so the turn-seen mark is the only thing
  // holding its runtime. `init` is the process saying it took a turn: withdrawing a prompt after
  // that must not hand the runtime to idle cleanup while its work may still be running.
  const runtime = new ClaudeRuntimeSafety();
  runtime.observe(message({ type: "system", subtype: "init", claude_code_version: "2.1.220" }));
  runtime.notePromptSent();

  runtime.notePromptWithdrawn();

  expect(runtime.canStopRuntime()).toBe(false);
});

// One session's SDK transitions, replayed by both recordings below.
function playRecordedSession(runtime: RecordedClaudeRuntimeSafety) {
  const system = (subtype: string, fields: object) =>
    runtime.observe(message({ type: "system", subtype, ...fields }));
  const tasks = (...items: object[]) => system("background_tasks_changed", { tasks: items });
  const done = (task_id: string) => system("task_notification", { task_id });
  const tools = (...content: object[]) =>
    runtime.observe(
      message({
        type: "assistant",
        message: { content: content.map((block) => Object.assign({ type: "tool_use" }, block)) },
      }),
    );
  const init = (claude_code_version: string) => system("init", { claude_code_version });
  const shell = {
    task_id: "private-shell",
    task_type: "local_bash",
    description: "  private summary  ",
  };
  const agent = { task_id: "private-agent", task_type: "local_agent" };
  const workflow = { task_id: "private-workflow", task_type: "local_workflow" };
  const other = { task_id: "private-mcp", task_type: "private-plugin", description: 123 };
  const wake = {
    id: "private-wake",
    recurring: false,
    schedule: "private schedule",
    prompt: "private prompt",
  };
  const daily = { ...wake, id: "private-daily", recurring: true };
  runtime.reset();
  runtime.notePromptSent();
  runtime.notePromptWithdrawn();
  init("malformed private");
  runtime.notePromptWithdrawn();
  init("2.1.291");
  init("2.1.292 (Claude Code) private");
  init("2.1.346");
  tasks(shell, agent, workflow, other);
  tasks(shell, agent, workflow, other);
  done(agent.task_id);
  system("task_started", { task_id: shell.task_id, tool_use_id: "private-bash" });
  tools(
    {
      name: "Bash",
      id: "private-bash",
      input: { description: " private label ", command: " private command " },
    },
    { name: "Monitor", id: "private-other", input: { command: "another private command" } },
  );
  system("task_started", { task_id: shell.task_id, tool_use_id: "private-monitor" });
  runtime.observe(
    message({
      type: "stream_event",
      event: {
        type: "content_block_start",
        content_block: { type: "tool_use", name: "Monitor", id: "private-monitor" },
      },
    }),
  );
  tools({
    name: "Monitor",
    id: "private-monitor",
    input: { description: " ", command: "private command" },
  });
  tools({ name: "Monitor", id: "private-monitor", input: {} });
  tasks(shell, other);
  done(agent.task_id);
  done(shell.task_id);
  tasks();
  done(workflow.task_id);
  done(other.task_id);
  done("private-unknown");
  tools({ name: "CronCreate", id: "private-cron", input: { prompt: "private prompt" } });
  runtime.observeStop([daily]);
  runtime.observeStop(undefined);
  tools({ name: "ScheduleWakeup", id: "private-plan", input: { prompt: "private prompt" } });
  runtime.observeStop([daily, wake]);
  tasks(shell);
  runtime.observeStop([{ ...wake, id: "private-next" }]);
  runtime.observeStop([]);
  tasks();
  done(shell.task_id);
  tools({ name: "CronDelete", id: "private-delete" });
  runtime.observeStop(undefined);
  runtime.retire();
  tasks(shell);
  runtime.observeStop([wake]);
  runtime.reset();
  runtime.notePromptSent();
  init("2.1.220");
  runtime.notePromptWithdrawn();
  tasks();
  expect(runtime.canStopRuntime()).toBe(true);
}

test("records Claude process shutdown vetoes and inventory transitions for RS parity", async () => {
  const records: string[] = [];
  // Labels carry the private values; this recording keeps only the decisions.
  playRecordedSession(
    new RecordedClaudeRuntimeSafety(({ input, expected }) =>
      records.push(JSON.stringify({ input, expected })),
    ),
  );
  expect(records.join("")).not.toContain("private");
  await expect(records.join("\n") + "\n").toMatchFileSnapshot(
    "../../../../../../../rust/crates/agents/tests/fixtures/claude-runtime-safety.jsonl",
  );
});

test("records the labels that resolve each task's real fields for RS parity", async () => {
  const records: string[] = [];
  playRecordedSession(
    new RecordedClaudeRuntimeSafety(({ input, labels }, tasks) =>
      records.push(JSON.stringify({ input, labels, tasks })),
    ),
  );
  // Rust resolves its inventory from these labels and compares it with `tasks`.
  expect(records.join("")).toContain("private command");
  await expect(records.join("\n") + "\n").toMatchFileSnapshot(
    "../../../../../../../rust/crates/agents/tests/fixtures/claude-task-details.jsonl",
  );
});
