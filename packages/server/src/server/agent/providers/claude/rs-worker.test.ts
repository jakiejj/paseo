import { randomUUID } from "node:crypto";
import { PassThrough } from "node:stream";
import type { Query, SDKUserMessage } from "@anthropic-ai/claude-agent-sdk";
import { expect, onTestFinished, test, vi } from "vitest";
import { createTestLogger } from "../../../../test-utils/test-logger.js";
import { ClaudeAgentClient } from "./agent.js";
import type { ClaudeOptions } from "./query.js";
import { ClaudeWorker } from "./rs-worker.js";
import { permissionRequest } from "./rs-worker-permissions.js";

async function open(resume?: string) {
  const frames: Record<string, unknown>[] = [];
  const output = new PassThrough({ objectMode: true });
  const close = vi.fn(() => output.end());
  const interrupt = vi.fn(async () => {});
  const setPermissionMode = vi.fn(async () => {});
  const applyFlagSettings = vi.fn(async () => {});
  const query = Object.assign(output[Symbol.asyncIterator](), {
    close,
    interrupt,
    setPermissionMode,
    applyFlagSettings,
    supportedCommands: async () => [
      { name: "check-docs", description: "Check docs", argumentHint: "directory" },
    ],
    setModel: async () => {},
  }) as unknown as Query;
  let messages!: AsyncIterator<SDKUserMessage>;
  let launch!: ClaudeOptions;
  let read!: (message: SDKUserMessage) => void;
  const input = new Promise<SDKUserMessage>((resolve) => {
    read = resolve;
  });
  const client = new ClaudeAgentClient({
    logger: createTestLogger(),
    resolveBinary: async () => "/test/claude",
    resolveVersion: async () => "2.1.346",
    queryFactory: ({ prompt, options }) => {
      launch = options;
      if (typeof prompt === "string") throw new Error("Expected stream");
      messages = prompt[Symbol.asyncIterator]();
      void messages.next().then((entry) => read(entry.value));
      return query;
    },
  });
  const worker = new ClaudeWorker((frame) => frames.push(frame), client);
  onTestFinished(async () => {
    await worker.close();
    output.destroy();
  });
  const send = (method: string, params: object, id?: number) =>
    worker.receive(JSON.stringify({ jsonrpc: "2.0", method, params, id }));
  await send("initialize", {}, 1);
  expect(frames.at(-1)).toMatchObject({
    id: 1,
    result: { _meta: { paseo: { claudeSdkWorker: 1 } }, agentCapabilities: { loadSession: true } },
  });
  await send(
    resume ? "session/load" : "session/new",
    {
      cwd: process.cwd(),
      sessionId: resume,
      mcpServers: [
        {
          name: "paseo",
          type: "http",
          url: "http://localhost/mcp",
          headers: [{ name: "X-Test", value: "example" }],
        },
        { name: "example", command: "fake", args: ["arg"], env: [{ name: "A", value: "B" }] },
      ],
    },
    2,
  );
  expect(frames.at(-1)).toMatchObject({
    id: 2,
    result: {
      sessionId: expect.any(String),
      _meta: {
        paseo: { inventory: { sessionUpdate: "paseo_background_tasks", canStopRuntime: true } },
      },
    },
  });
  const { sessionId } = frames.at(-1)!.result as { sessionId: string };
  const completion = send(
    "session/prompt",
    { sessionId, prompt: [{ type: "text", text: "hello" }] },
    3,
  );
  const message = await input;
  output.write({ type: "command_lifecycle", command_uuid: message.uuid, state: "started" });
  output.write({
    type: "system",
    subtype: "init",
    session_id: sessionId,
    claude_code_version: "2.1.346",
    permissionMode: "default",
  });
  const finish = async () => {
    output.write({
      type: "result",
      subtype: "success",
      session_id: sessionId,
      usage: { input_tokens: 1, output_tokens: 1 },
      total_cost_usd: 0,
    });
    await completion;
  };
  return {
    setPermissionMode,
    applyFlagSettings,
    messages,
    output,
    sessionId,
    frames,
    launch,
    worker,
    send,
    finish,
    close,
    interrupt,
  };
}

test("Claude worker reserves the native ID, carries MCP config and routes approval replies during a prompt", async () => {
  const { sessionId, frames, launch, worker, finish, close } = await open();
  expect(launch.sessionId).toBe(sessionId);
  expect(launch.resume).toBeUndefined();
  expect(launch.mcpServers).toMatchObject({
    paseo: { type: "http", headers: { "X-Test": "example" } },
    example: { command: "fake", args: ["arg"], env: { A: "B" } },
  });
  const permission = launch.canUseTool!(
    "Bash",
    { command: "echo ok" },
    { signal: new AbortController().signal, toolUseID: "tool-1" },
  );
  await vi.waitFor(() =>
    expect(frames).toContainEqual(
      expect.objectContaining({ method: "session/request_permission" }),
    ),
  );
  const id = frames.find((frame) => frame.method === "session/request_permission")?.id;
  await worker.receive(
    JSON.stringify({
      jsonrpc: "2.0",
      id,
      result: { outcome: { outcome: "selected", optionId: "allow_once" } },
    }),
  );
  await expect(permission).resolves.toMatchObject({ behavior: "allow" });
  await finish();
  expect(frames.at(-1)).toMatchObject({ id: 3, result: { stopReason: "end_turn" } });
  expect(frames.at(-2)).toMatchObject({
    params: { update: { sessionUpdate: "paseo_background_tasks", canStopRuntime: true } },
  });
  await worker.close();
  expect(close).toHaveBeenCalled();
});

test("Claude worker resumes with the same ID and cancels while the prompt is pending", async () => {
  const id = randomUUID();
  const { launch, sessionId, send, interrupt, frames, finish } = await open(id);
  expect(sessionId).toBe(id);
  expect(launch.resume).toBe(id);
  expect(launch.sessionId).toBeUndefined();
  await send("session/cancel", { sessionId });
  await vi.waitFor(() => expect(interrupt).toHaveBeenCalledOnce());
  await finish();
  expect(frames.find((frame) => frame.id === 3)).toMatchObject({
    result: { stopReason: "cancelled" },
  });
});

test("Claude worker maps multi-select and custom answers by question text, declining empty replies", () => {
  const request = permissionRequest("test", {
    id: "ask",
    provider: "claude",
    kind: "question",
    name: "AskUserQuestion",
    input: {
      questions: [
        { question: "Which?", multiSelect: true, options: [{ label: "One" }, { label: "Two" }] },
      ],
    },
  });
  expect(request.method).toBe("elicitation/create");
  expect(
    request.answer({
      action: "accept",
      content: { question_0: ["One", "Two"], question_0_custom: "Three" },
    }),
  ).toEqual({ behavior: "allow", updatedInput: { answers: { "Which?": "One, Two, Three" } } });
  expect(request.answer({ action: "cancel" })).toEqual({ behavior: "deny" });
});

test("Claude worker steers the live query and requests normal delivery when idle", async () => {
  const { sessionId, frames, messages, output, send, finish, interrupt } = await open();
  expect(frames[0]).toMatchObject({ result: { _meta: { steering: { supported: true } } } });
  const steer = (id: number) =>
    send(
      "_session/steering",
      {
        sessionId,
        prompt: [{ type: "text", text: "steer me" }],
        _meta: { steering: { idleBehavior: "promptRequired" } },
      },
      id,
    );
  await steer(4);
  expect(frames.find((frame) => frame.id === 4)).toMatchObject({ result: { outcome: "injected" } });
  const { value } = await messages.next();
  expect(value).toMatchObject({
    priority: "next",
    message: { content: [{ type: "text", text: "steer me" }] },
  });
  output.write({ type: "command_lifecycle", command_uuid: value.uuid, state: "started" });
  await finish();
  await steer(5);
  expect(frames.find((frame) => frame.id === 5)).toMatchObject({
    result: { outcome: "promptRequired" },
  });
  expect(interrupt).not.toHaveBeenCalled();
});

test("Claude worker publishes commands and re-applies persisted mode, effort and fast-mode on resume", async () => {
  const { sessionId, frames, send, finish, setPermissionMode, applyFlagSettings } =
    await open(randomUUID());
  await vi.waitFor(() =>
    expect(frames).toContainEqual(
      expect.objectContaining({
        params: {
          sessionId,
          update: {
            sessionUpdate: "available_commands_update",
            availableCommands: expect.arrayContaining([
              {
                name: "check-docs",
                description: "Check docs",
                input: { hint: "directory" },
                _meta: { kind: "skill" },
              },
            ]),
          },
        },
      }),
    ),
  );
  await send("session/set_mode", { sessionId, modeId: "acceptEdits" }, 4);
  expect(setPermissionMode).toHaveBeenCalledWith("acceptEdits");
  await send("session/set_model", { sessionId, modelId: "claude-opus-5" }, 5);
  await send("session/set_config_option", { sessionId, configId: "effort", value: "high" }, 6);
  await send("session/set_config_option", { sessionId, configId: "fast-mode", value: "on" }, 7);
  expect(applyFlagSettings).toHaveBeenCalledWith({ fastMode: true });
  expect(frames.find((frame) => frame.id === 7)).toMatchObject({
    result: {
      configOptions: [
        { id: "effort", category: "thought_level", currentValue: "high" },
        { id: "fast-mode", currentValue: "on" },
      ],
    },
  });
  await send("session/set_model", { sessionId, modelId: "claude-haiku-4-5" }, 8);
  expect(frames.find((frame) => frame.id === 8)).toMatchObject({
    result: {
      configOptions: [
        { id: "effort", currentValue: "high" },
        { id: "fast-mode", currentValue: "off" },
      ],
    },
  });
  expect(applyFlagSettings).toHaveBeenCalledWith({ fastMode: false });
  await finish();
});

test.each([undefined, "00000000-0000-4000-8000-000000000002"])(
  "Claude worker sends private-data-free safety transitions for RS parity on session %s",
  async (resume) => {
    const { frames, sessionId, launch, finish } = await open(resume);
    const shadow = () =>
      frames.flatMap((frame) => {
        const params = frame.params as
          | { sessionId: string; update?: { sessionUpdate: string; input: { type: string } } }
          | undefined;
        return params?.sessionId === sessionId &&
          params.update?.sessionUpdate === "paseo_claude_runtime_safety"
          ? [params.update]
          : [];
      });
    await vi.waitFor(() =>
      expect(shadow().map((item) => item.input.type)).toEqual(["reset", "prompt_sent", "init"]),
    );
    await launch.hooks!.Stop![0]!.hooks[0]!(
      {
        hook_event_name: "Stop",
        session_id: sessionId,
        transcript_path: "",
        cwd: process.cwd(),
        stop_hook_active: false,
        session_crons: [
          {
            id: "private-wake",
            schedule: "private-schedule",
            prompt: "private-prompt",
            recurring: false,
          },
        ],
      },
      undefined,
      { signal: new AbortController().signal },
    );
    await finish();
    expect(shadow().at(-1)).toMatchObject({
      input: { type: "stop" },
      expected: { canStopRuntime: false, hasPendingWakeup: true },
    });
    expect(JSON.stringify(shadow())).not.toContain("private");
    expect(frames.at(-2)).toMatchObject({
      params: {
        update: {
          sessionUpdate: "paseo_background_tasks",
          canStopRuntime: false,
          tasks: [{ id: "wakeup:private-wake" }],
        },
      },
    });
  },
);
