import type { Query, SDKMessage, SDKUserMessage } from "@anthropic-ai/claude-agent-sdk";
import { expect, test } from "vitest";

import { createTestLogger } from "../../../../test-utils/test-logger.js";
import { ClaudeAgentClient } from "./agent.js";
import { RecordedClaudeRuntimeSafety } from "./rs-runtime-safety.js";
import { ClaudeSubagentRecorder, type SubagentFrame } from "./rs-subagents.js";

const FIXTURE =
  "../../../../../../../rust/crates/agents/tests/fixtures/claude-subagent-decisions.jsonl";

/** A Claude session whose SDK query is fed by hand, recording subagent decisions as the worker does. */
async function recordedSession(frames: SubagentFrame[]) {
  let wake: (() => void) | undefined;
  const channel = { closed: false };
  const queue: Array<{ message: SDKMessage; consumed(): void }> = [];
  const pump = (async function* () {
    while (!channel.closed) {
      const entry = queue.shift();
      if (!entry) {
        await new Promise<void>((resolve) => {
          wake = resolve;
        });
        continue;
      }
      yield entry.message;
      entry.consumed();
    }
  })();
  const push = (message: unknown) =>
    new Promise<void>((consumed) => {
      queue.push({ message: message as SDKMessage, consumed });
      wake?.();
    });
  const end = () => {
    channel.closed = true;
    wake?.();
  };
  let nativeInput!: AsyncIterator<SDKUserMessage>;
  let connected!: () => void;
  const connection = new Promise<void>((resolve) => {
    connected = resolve;
  });
  const query = {
    next: () => pump.next(),
    return: async () => {
      end();
      return pump.return(undefined);
    },
    close: end,
    interrupt: async () => {},
    setPermissionMode: async () => {},
    setModel: async () => {},
    supportedModels: async () => [],
    supportedCommands: async () => [],
    [Symbol.asyncIterator]() {
      return this;
    },
  } as unknown as Query;
  const recorder = new ClaudeSubagentRecorder((frame) => frames.push(frame));
  const runtimeSafety = new RecordedClaudeRuntimeSafety(
    () => {},
    (message) => recorder.message(message),
  );
  const session = await new ClaudeAgentClient({
    logger: createTestLogger(),
    resolveBinary: async () => "/test/claude/bin",
    queryFactory: ({ prompt }) => {
      if (typeof prompt === "string") throw new Error("Expected streaming input");
      nativeInput = prompt[Symbol.asyncIterator]();
      connected();
      return query;
    },
  }).createSession(
    { provider: "claude", cwd: process.cwd() },
    { runtimeSafety, subagentDecisions: recorder },
  );
  const init = {
    type: "system",
    subtype: "init",
    session_id: "rs-subagents",
    claude_code_version: "2.1.292",
    permissionMode: "default",
  };
  const result = {
    type: "result",
    subtype: "success",
    usage: { input_tokens: 1, output_tokens: 1 },
    total_cost_usd: 0,
  };
  async function startTurn(prompt: string) {
    await session.startTurn(prompt);
    await connection;
    const input = await nativeInput.next();
    await push({ type: "command_lifecycle", command_uuid: input.value.uuid, state: "started" });
    await push(init);
  }
  return { session, push, startTurn, init, result, recorder };
}

const assistant = (content: object[], parent?: string) => ({
  type: "assistant",
  ...(parent ? { parent_tool_use_id: parent } : {}),
  message: { model: "claude-haiku-4-5", content },
});
const toolResult = (id: string, content: string, parent?: string, extra: object = {}) => ({
  type: "user",
  ...(parent ? { parent_tool_use_id: parent } : {}),
  message: { role: "user", content: [{ type: "tool_result", tool_use_id: id, content, ...extra }] },
});
const system = (subtype: string, fields: object) => ({ type: "system", subtype, ...fields });

test("records subagent status, history and completion delivery for RS parity", async () => {
  const frames: SubagentFrame[] = [];
  const { session, push, startTurn, init, result, recorder } = await recordedSession(frames);
  try {
    // A background child launched by name, answered at once, that outlives the parent's turn.
    await startTurn("private delegate work");
    await push(
      assistant([
        {
          type: "tool_use",
          id: "toolu_bg",
          name: "Agent",
          input: {
            name: "private-scout",
            subagent_type: "general-purpose",
            description: "private survey",
            prompt: "private survey the docs",
            run_in_background: true,
          },
        },
      ]),
    );
    await push(
      system("task_started", {
        task_id: "task-bg",
        tool_use_id: "toolu_bg",
        task_type: "local_agent",
        subagent_type: "general-purpose",
        description: "  private survey  ",
        prompt: "private survey the docs",
        is_backgrounded: true,
      }),
    );
    await push(toolResult("toolu_bg", "Async agent launched successfully."));
    await push(
      assistant(
        [
          { type: "thinking", thinking: "private plan" },
          { type: "text", text: "  private looking  " },
          { type: "tool_use", id: "toolu_ls", name: "Bash", input: { command: "private ls" } },
          {
            type: "tool_use",
            id: "toolu_sleep",
            name: "Bash",
            input: { command: "private sleep" },
          },
        ],
        "toolu_bg",
      ),
    );
    await push(toolResult("toolu_ls", "private listing", "toolu_bg"));
    // The child starts a shell of its own, so that shell's completion goes to the child.
    await push(
      system("task_started", {
        task_id: "task-child-shell",
        tool_use_id: "toolu_sleep",
        task_type: "local_bash",
        description: "private sleep",
      }),
    );
    // A foreground child that the parent's interrupt cancels.
    await push(
      assistant([
        {
          type: "tool_use",
          id: "toolu_fg",
          name: "Agent",
          input: { subagent_type: "Explore", description: "private quick look" },
        },
      ]),
    );
    await push(
      system("task_started", {
        task_id: "task-fg",
        tool_use_id: "toolu_fg",
        task_type: "local_agent",
        subagent_type: "Explore",
        description: "private quick look",
        prompt: "private look around",
        is_backgrounded: false,
      }),
    );
    await push(system("task_progress", { task_id: "task-fg", usage: { total_tokens: 1200 } }));
    await push({
      type: "stream_event",
      parent_tool_use_id: "toolu_fg",
      event: {
        type: "content_block_start",
        index: 0,
        content_block: { type: "tool_use", id: "toolu_grep", name: "Grep", input: {} },
      },
    });
    await push(
      assistant(
        [{ type: "tool_use", id: "toolu_grep", name: "Grep", input: { pattern: "private" } }],
        "toolu_fg",
      ),
    );
    await push({
      type: "tool_progress",
      parent_tool_use_id: "toolu_fg",
      tool_use_id: "toolu_glob",
      tool_name: "Glob",
    });
    await push(toolResult("toolu_glob", "private hits", "toolu_fg", { is_error: true }));
    await session.interrupt();
    await push(result);

    // After the parent's turn: the background child hands back its report and finishes.
    await push(
      assistant(
        [
          {
            type: "tool_use",
            id: "toolu_handback",
            name: "SubagentHandback",
            input: { message: "private report: 3 docs" },
          },
        ],
        "toolu_bg",
      ),
    );
    await push(toolResult("toolu_handback", "Delivered.", "toolu_bg"));
    await push(
      system("task_notification", {
        task_id: "task-child-shell",
        tool_use_id: "toolu_sleep",
        status: "completed",
      }),
    );
    await push(system("task_updated", { task_id: "task-bg", patch: { status: "completed" } }));
    await push(
      system("task_notification", {
        task_id: "task-bg",
        tool_use_id: "toolu_bg",
        status: "completed",
        usage: { total_tokens: 4000 },
      }),
    );
    // The completion wakes the parent; a late frame for a finished child is dropped.
    await push(init);
    await push(assistant([{ type: "text", text: "private summary" }], "toolu_unknown"));
    await push(assistant([{ type: "text", text: "private done" }]));
    await push(result);
    // A notification Claude repeats changes nothing.
    await push(
      system("task_notification", {
        task_id: "task-bg",
        tool_use_id: "toolu_bg",
        status: "completed",
      }),
    );
    recorder.flush();
  } finally {
    await session.close();
  }

  const lines = frames.map((frame) => JSON.stringify(frame));
  expect(lines.join("")).not.toContain("private");
  const decisions = frames.flatMap((frame) => frame.expected);
  // The recording exercises each decision it replays.
  expect(decisions).toContainEqual({ kind: "status", id: "toolu_fg", status: "canceled" });
  expect(decisions).toContainEqual({ kind: "status", id: "toolu_bg", status: "completed" });
  expect(decisions).toContainEqual({ kind: "delivery", taskId: "task-bg", owner: null });
  expect(decisions).toContainEqual({
    kind: "delivery",
    taskId: "task-child-shell",
    owner: "toolu_bg",
  });
  expect(decisions.some((d) => d.kind === "timeline" && d.item.type === "assistant_message")).toBe(
    true,
  );
  await expect(lines.join("\n") + "\n").toMatchFileSnapshot(FIXTURE);
});

test("Rust selects status and completion owner while the comparison retains TypeScript's answers", async () => {
  const frames: SubagentFrame[] = [];
  const recorder = new ClaudeSubagentRecorder(
    (f) => frames.push(f),
    async () => ({
      decisions: [
        { kind: "status", id: "child", status: "failed" },
        { kind: "delivery", taskId: "job", owner: "child" },
      ],
      running: [],
      foreground: [],
    }),
  );
  const source = recorder.source({});
  const message = {
    type: "system",
    subtype: "task_notification",
    task_id: "job",
    status: "completed",
  } as SDKMessage;
  recorder.message(message);
  await recorder.prepare();
  expect(source.observe(message)).toContainEqual({ kind: "status", id: "child", status: "failed" });
  expect(source.resolveTaskOwner("job")).toBe("child");
  recorder.flush();
  expect(frames[0]?.expected).toEqual([{ kind: "delivery", taskId: "job", owner: null }]);
});

test("a missing Rust answer keeps the SDK decision and records fallback", async () => {
  const frames: SubagentFrame[] = [];
  const recorder = new ClaudeSubagentRecorder(
    (f) => frames.push(f),
    async () => null,
  );
  const source = recorder.source({});
  const message = {
    type: "system",
    subtype: "task_started",
    task_id: "job",
    tool_use_id: "child",
    task_type: "local_agent",
    subagent_type: "Explore",
  } as SDKMessage;
  recorder.message(message);
  await recorder.prepare();
  expect(source.observe(message)).toContainEqual(
    expect.objectContaining({ kind: "declared", id: "child" }),
  );
  recorder.flush();
  expect(frames[0]?.routedBy).toBe("fallback");
  // TEMP(subagent-fallback-reason): remove once the cause of bakery's fallbacks is known.
  expect(frames[0]?.fallback).toEqual({ reason: "empty", waitMs: expect.any(Number) });
});

test("the Rust history route keeps the real text while the reference records the SDK owner", async () => {
  const frames: SubagentFrame[] = [];
  const recorder = new ClaudeSubagentRecorder(
    (f) => frames.push(f),
    async () => ({
      decisions: [
        { kind: "timeline", id: "canonical", item: { type: "assistant_message", text: "s1" } },
      ],
    }),
  );
  const tracker = recorder.tracker({
    getToolInput: () => null,
    isDescriptorOwnedElsewhere: () => true,
    needsSyntheticParentToolCard: () => false,
  });
  const message = assistant([{ type: "text", text: "private payload" }], "alias") as SDKMessage;
  recorder.message(message);
  await recorder.prepare();
  const events = tracker.handleMessage(message, "alias");
  expect(events).toMatchObject([{ event: { id: "canonical", item: { text: "private payload" } } }]);
  recorder.flush();
  expect(frames[0]).toMatchObject({
    routedBy: "rust",
    expected: [{ kind: "timeline", id: "alias", item: { text: "s1" } }],
  });
  expect(JSON.stringify(frames)).not.toContain("private payload");
});

test("child text deltas stay off the request path", () => {
  const recorder = new ClaudeSubagentRecorder(
    () => {},
    async () => {
      throw new Error("unexpected request");
    },
  );
  recorder.message({
    type: "stream_event",
    parent_tool_use_id: "child",
    event: { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "chunk" } },
  } as SDKMessage);
  expect(recorder.prepare()).toBeUndefined();
});
