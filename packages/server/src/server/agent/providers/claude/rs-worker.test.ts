import { randomUUID } from "node:crypto";
import { createServer } from "node:http";
import { once } from "node:events";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { InMemoryTransport } from "@modelcontextprotocol/sdk/inMemory.js";
import { chmod, copyFile, mkdir, readFile, readdir, utimes, writeFile } from "node:fs/promises";
import { join } from "node:path";
import type { AgentSession, AgentStreamEvent } from "../../agent-sdk-types.js";
import { PassThrough } from "node:stream";
import type { Query, SDKUserMessage } from "@anthropic-ai/claude-agent-sdk";
import { expect, onTestFinished, test, vi } from "vitest";
import { createTempDir } from "../../../../test-utils/temp-dir.js";
import { waitForProcessExit } from "../../../../test-utils/process-probe.js";
import { createTestLogger } from "../../../../test-utils/test-logger.js";
import { ClaudeAgentClient } from "./agent.js";
import type { ClaudeOptions } from "./query.js";
import { discoverClaudeModels } from "./model-discovery.js";
import { getClaudeManifestModels } from "./model-manifest.js";
import { ClaudeWorker } from "./rs-worker.js";
import { ClaudeWorkerCatalog } from "./rs-worker-catalog.js";
import { createFakeClaudeExecutable } from "./test-utils/fake-claude-executable.js";
import { permissionRequest } from "./rs-worker-permissions.js";

async function open(
  resume?: string,
  native?: { url: string; version: string; custom?: boolean },
  resumeMetadata?: Record<string, unknown>,
  models?: { file?: string; discover: typeof discoverClaudeModels },
) {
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
  const catalog = new ClaudeWorkerCatalog({
    file: models?.file,
    discover: models?.discover ?? (async () => ({ models: [] })),
    createClient: (discoverModels) =>
      new ClaudeAgentClient({
        logger: createTestLogger(),
        discoverModels,
        resolveBinary: async () => "/test/claude",
        resolveVersion: async () => native?.version ?? "2.1.346",
        queryFactory: ({ prompt, options }) => {
          launch = options;
          if (typeof prompt === "string") throw new Error("Expected stream");
          messages = prompt[Symbol.asyncIterator]();
          void messages.next().then((entry) => read(entry.value));
          return query;
        },
      }),
  });
  const worker = new ClaudeWorker((frame) => frames.push(frame), catalog);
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
      // RS sends _meta.paseo with every agent session, which is what sets it apart from a probe.
      _meta: { paseo: { rustSubagents: false, ...(resumeMetadata ? { resumeMetadata } : {}) } },
      mcpServers: [
        {
          name: "paseo",
          type: "http",
          url: native?.url ?? "http://localhost/mcp",
          paseoBuiltin: !!native,
          headers: [{ name: "X-Test", value: "example" }],
        },
        ...(native?.custom ? [{ name: "paseo", command: "custom" }] : []),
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

test("keeps built-in SDK tools on old Claude during resume for RS parity", async () => {
  const requests: unknown[] = [];
  const server = createServer(async (req, res) => {
    let body = "";
    for await (const chunk of req) body += chunk;
    const { method, params, id } = JSON.parse(body);
    requests.push([method, req.headers["x-test"], params]);
    const result =
      method === "tools/list"
        ? { tools: [{ name: "agent_list", inputSchema: { type: "object", properties: {} } }] }
        : { content: [{ type: "text", text: "ok" }], structuredContent: { count: 1 } };
    const progressToken = params._meta?.progressToken;
    if (progressToken !== undefined && req.headers.accept?.includes("text/event-stream")) {
      // The daemon streams a call that asked for progress. Split a line across writes.
      const note = { method: "notifications/progress", params: { progressToken, progress: 1 } };
      const events = [
        { jsonrpc: "2.0", ...note },
        { jsonrpc: "2.0", id, result },
      ].map((event) => `data: ${JSON.stringify(event)}\n\n`);
      res.writeHead(200, { "content-type": "text/event-stream" });
      res.write(events[0] + events[1].slice(0, 20));
      setTimeout(() => res.end(events[1].slice(20)), 20);
      return;
    }
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ jsonrpc: "2.0", id, result }));
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  onTestFinished(() => {
    server.close();
  });
  const address = server.address();
  if (!address || typeof address === "string") throw new Error("No test listener");
  const { launch, worker, finish } = await open(randomUUID(), {
    url: `http://127.0.0.1:${address.port}/mcp`,
    version: "2.1.325",
  });
  expect(launch.mcpServersDelivery).toBeUndefined();
  expect(Object.keys(launch.mcpServers ?? {})).toEqual(["paseo"]);
  const native = launch.mcpServers?.paseo;
  if (native?.type !== "sdk" || !("instance" in native)) throw new Error("Expected native MCP");
  const client = new Client({ name: "test", version: "1" });
  const [local, remote] = InMemoryTransport.createLinkedPair();
  await native.instance.connect(remote);
  await client.connect(local);
  expect((await client.listTools()).tools[0]?.name).toBe("agent_list");
  expect(await client.callTool({ name: "agent_list", arguments: {} })).toMatchObject({
    structuredContent: { count: 1 },
  });
  expect(requests).toEqual([
    ["tools/list", "example", expect.anything()],
    ["tools/call", "example", expect.objectContaining({ name: "agent_list", arguments: {} })],
  ]);
  // Claude asks for progress on every call.
  const onprogress = vi.fn();
  expect(
    await client.callTool({ name: "agent_list", arguments: {} }, undefined, { onprogress }),
  ).toMatchObject({ structuredContent: { count: 1 } });
  expect(onprogress).toHaveBeenCalledWith(expect.objectContaining({ progress: 1 }));
  const close = vi.spyOn(native.instance, "close");
  await finish();
  await worker.close();
  expect(close).toHaveBeenCalled();
  await client.close();
});

test("custom paseo overrides built-in tools for RS parity", async () => {
  const { launch, finish } = await open(undefined, {
    url: "http://localhost/mcp",
    version: "2.1.346",
    custom: true,
  });
  expect(launch.mcpServers?.paseo).toMatchObject({ type: "stdio", command: "custom" });
  await finish();
});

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
  // Shadow frames have their own recordings (rs-recovery.test.ts, rs-subagents.test.ts).
  const updates = frames.filter((frame) => {
    const kind = (frame.params as { update?: { sessionUpdate?: string } } | undefined)?.update
      ?.sessionUpdate;
    return (
      kind !== "paseo_claude_activity" &&
      kind !== "paseo_claude_subagents" &&
      kind !== "paseo_claude_recovery"
    );
  });
  expect(updates.at(-1)).toMatchObject({ id: 3, result: { stopReason: "end_turn" } });
  // The runtime can stop only once the prompt has ended, so the result's metrics come first.
  expect(updates.at(-2)).toMatchObject({
    params: { update: { sessionUpdate: "paseo_background_tasks", canStopRuntime: true } },
  });
  expect(updates.at(-3)).toMatchObject({
    params: {
      sessionId,
      update: { sessionUpdate: "paseo_session_metrics", metrics: expect.any(Array) },
    },
  });
  await worker.close();
  expect(close).toHaveBeenCalled();
});

test("Claude worker denies an AskUserQuestion it cannot show, and the turn goes on", async () => {
  const { launch, frames, finish } = await open();
  const question = launch.canUseTool!(
    "AskUserQuestion",
    { questions: [{ question: "Which one?", header: "Pick" }] },
    { signal: new AbortController().signal, toolUseID: "tool-q" },
  );
  await expect(question).resolves.toMatchObject({ behavior: "deny" });
  expect(frames).not.toContainEqual(expect.objectContaining({ method: "elicitation/create" }));
  await finish();
  expect(frames.at(-1)).toMatchObject({ id: 3, result: { stopReason: "end_turn" } });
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

function reportedResumeMetadata(frames: Record<string, unknown>[]) {
  return frames.flatMap((frame) => {
    const update = (frame.params as { update?: { sessionUpdate?: string; metadata?: unknown } })
      ?.update;
    return update?.sessionUpdate === "paseo_resume_metadata" ? [update.metadata] : [];
  });
}

// claude/agent.prompt-snapshot.test.ts: the TS daemon stores the handle metadata and resumes
// with it, so an unchanged append keeps Claude Code's recorded system prompt.
test("Claude worker reports and resumes with the prompt snapshot receipt for TS parity", async () => {
  const fresh = await open();
  expect(fresh.launch.systemPrompt).toEqual({ type: "preset", preset: "claude_code", append: "" });
  await fresh.finish();
  // The SDK's init reported the permission mode, which TS persists with the session.
  const receipt = {
    modeId: "default",
    claudePromptSnapshot: {
      sessionId: fresh.sessionId,
      appendHash: expect.stringMatching(/^[0-9a-f]{64}$/),
    },
  };
  expect(reportedResumeMetadata(fresh.frames)).toEqual([receipt]);
  const stored = JSON.parse(JSON.stringify(reportedResumeMetadata(fresh.frames)[0]));
  await fresh.worker.close();

  const resumed = await open(fresh.sessionId, undefined, stored);
  expect(resumed.launch.resume).toBe(fresh.sessionId);
  expect(resumed.launch.systemPrompt).toEqual({
    type: "preset",
    preset: "claude_code",
    append: "",
  });
  await resumed.finish();
  // Unchanged: nothing new for RS to store.
  expect(reportedResumeMetadata(resumed.frames)).toEqual([]);

  // A receipt for another session, or none (sessions saved before the receipt), detaches.
  const other = await open(randomUUID(), undefined, stored);
  expect(other.launch.systemPrompt).toMatchObject({ snapshot: false });
  await other.finish();
  expect(reportedResumeMetadata(other.frames).at(-1)).toEqual({
    modeId: "default",
    claudePromptSnapshot: { sessionId: other.sessionId, detached: true },
  });
});

test("Claude worker keeps a tool policy's refusal message", () => {
  const request = permissionRequest("test", {
    id: "bash",
    provider: "claude",
    kind: "tool",
    name: "Bash",
    input: { command: "ls" },
  });
  expect(
    request.answer({
      outcome: { outcome: "selected", optionId: "reject_once" },
      _meta: { paseo: { denyMessage: "Skip it." } },
    }),
  ).toEqual({ behavior: "deny", message: "Skip it." });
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
  expect(
    request.answer({ action: "decline", _meta: { paseo: { denyMessage: "Skip it." } } }),
  ).toEqual({ behavior: "deny", message: "Skip it." });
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
          | {
              sessionId: string;
              update?: {
                sessionUpdate: string;
                input: { type: string };
                labels?: Record<string, string>;
              };
            }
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
    // Decisions carry labels only. A label's real value travels beside them for Rust to show,
    // and a cron's prompt and schedule never leave the worker.
    expect(JSON.stringify(shadow().map(({ labels: _labels, ...frame }) => frame))).not.toContain(
      "private",
    );
    expect(JSON.stringify(shadow())).not.toMatch(/private-(prompt|schedule)/);
    // The activity and subagent shadows interleave with the frames below.
    const visible = frames.filter((frame) => {
      const kind = (frame.params as { update?: { sessionUpdate?: string } } | undefined)?.update
        ?.sessionUpdate;
      return (
        kind !== "paseo_claude_activity" &&
        kind !== "paseo_claude_subagents" &&
        kind !== "paseo_claude_recovery"
      );
    });
    expect(visible.at(-3)).toMatchObject({
      params: {
        sessionId,
        update: { sessionUpdate: "paseo_session_metrics", metrics: expect.any(Array) },
      },
    });
    // Rust decides from the labels and takes the real fields by them. The session is
    // idle; the wakeup alone holds the runtime.
    const label = (shadow().at(-1) as unknown as { expected: { inventory: { id: string }[] } })
      .expected.inventory[0].id;
    expect(label).toMatch(/^wakeup:v\d+$/);
    expect(shadow().at(-1)?.labels).toEqual({ [label.slice("wakeup:".length)]: "private-wake" });
    expect(visible.at(-2)).toMatchObject({
      params: {
        update: {
          sessionUpdate: "paseo_background_tasks",
          canStopRuntime: false,
          idle: true,
          tasks: [{ id: "wakeup:private-wake", safetyId: label }],
        },
      },
    });
  },
);

// The packaged worker lifecycle test runs the same CLI with the Rust daemon.
test("records Claude interrupted approval and in-flight resume for RS parity", async () => {
  const cwd = await createTempDir("claude-worker-parity-");
  const fixtures = "../../../../../../../rust/crates/agents/tests/fixtures/";
  const binary = join(cwd, "claude.cjs");
  await copyFile(new URL(fixtures + "claude-sdk-cli.cjs", import.meta.url), binary);
  await chmod(binary, 0o755);
  const client = new ClaudeAgentClient({
    logger: createTestLogger(),
    resolveBinary: async () => binary,
    resolveVersion: async () => "2.1.346",
  });
  const config = { provider: "claude", cwd };
  const sessionId = randomUUID();
  const rows: string[] = [];
  let tasks: string[] = [];
  const events: string[] = [];
  const observe = (event: AgentStreamEvent) => {
    switch (event.type) {
      case "permission_requested":
        events.push("pending");
        break;
      case "permission_resolved":
        events.push(event.resolution.behavior);
        break;
      case "timeline":
        if (event.item.type === "assistant_message") events.push(event.item.text);
        break;
      case "turn_started":
      case "turn_completed":
      case "turn_failed":
      case "turn_canceled":
        events.push(event.type);
        break;
      case "background_work":
        tasks = (event.items ?? []).map((item) => item.id);
        break;
    }
  };
  const checkpoint = (session: AgentSession) => {
    expect(session.id).toBe(sessionId);
    rows.push(
      JSON.stringify({
        events: events.splice(0),
        pending: session.getPendingPermissions().length,
        tasks,
      }),
    );
  };
  const run = async (session: AgentSession, resumed: boolean) => {
    const stop = session.subscribe(observe);
    try {
      const turn = session.run("worker-approval");
      await vi.waitFor(() => expect(session.getPendingPermissions()).toHaveLength(1), {
        timeout: 5000,
      });
      const [approval] = session.getPendingPermissions();
      checkpoint(session);
      expect(tasks).toEqual(["resumed-shell"]);
      if (resumed) {
        await session.respondToPermission(approval!.id, {
          behavior: "allow",
          selectedActionId: "allow_once",
        });
      } else {
        await session.interrupt();
      }
      await turn;
      checkpoint(session);
      expect(await session.canStopRuntime!()).toBe(false);
      if (resumed) {
        await session.run("finish");
        checkpoint(session);
      }
      expect(session.getPendingPermissions()).toEqual([]);
    } finally {
      stop();
      await session.close();
    }
  };
  const context = {
    paseoTools: {
      tools: new Map(),
      getTool: () => undefined,
      executeTool: async () => ({ content: [] }),
    },
  };
  await run(await client.createSession(config, context, { freshSessionId: sessionId }), false);
  await run(await client.resumeSession({ provider: "claude", sessionId }, config, context), true);
  for (const phase of ["new", "resume"]) {
    expect(await readFile(`${binary}.${phase}.sdk`, "utf8")).toBe("paseo");
  }
  await expect(rows.join("\n") + "\n").toMatchFileSnapshot(fixtures + "claude-resume.jsonl");
}, 20000);

test("offers only an exact session Bash grant for RS parity", async () => {
  const { launch, frames, worker, finish } = await open();
  const command = "node -p 73";
  const rules = [{ toolName: "Bash", ruleContent: command }];
  const result = launch.canUseTool!(
    "Bash",
    { command },
    {
      signal: new AbortController().signal,
      toolUseID: "tool-1",
      suggestions: [{ type: "addRules", rules, behavior: "allow", destination: "localSettings" }],
    },
  );
  const frame = () => frames.find((entry) => entry.method === "session/request_permission");
  await vi.waitFor(() => expect(frame()).toBeDefined());
  expect(frame()).toMatchObject({
    params: {
      options: expect.arrayContaining([
        expect.objectContaining({ optionId: "allow_for_session", kind: "allow_always" }),
      ]),
    },
  });
  await worker.receive(
    JSON.stringify({
      jsonrpc: "2.0",
      id: frame()?.id,
      result: { outcome: { outcome: "selected", optionId: "allow_for_session" } },
    }),
  );
  await expect(result).resolves.toMatchObject({
    behavior: "allow",
    updatedPermissions: [{ type: "addRules", rules, behavior: "allow", destination: "session" }],
  });
  // A plugin-originated ask can carry the same suggestion even though Claude
  // will not retain a rule from its answer, including a session-only rule.
  const restricted = launch.canUseTool!(
    "Bash",
    { command },
    {
      signal: new AbortController().signal,
      toolUseID: "tool-2",
      suppressAlwaysAllowRule: true,
      suggestions: [{ type: "addRules", rules, behavior: "allow", destination: "localSettings" }],
    },
  );
  const restrictedFrame = () =>
    frames.find(
      (entry) => entry.method === "session/request_permission" && entry.id !== frame()?.id,
    );
  await vi.waitFor(() => expect(restrictedFrame()).toBeDefined());
  await worker.receive(
    JSON.stringify({
      jsonrpc: "2.0",
      id: restrictedFrame()?.id,
      result: { outcome: { outcome: "selected", optionId: "allow_for_session" } },
    }),
  );
  const response = await restricted;
  expect(restrictedFrame()).toMatchObject({
    params: { options: [{ optionId: "allow_once" }, { optionId: "reject_once" }] },
  });
  expect(response).toMatchObject({ behavior: "deny" });
  await finish();
});

test("declines unoffered session choices for RS parity", () => {
  for (const [command, ruleContent] of [
    ["node -p 73", "node -p 74"],
    ["node -p 73", "node *"],
    ["node *", "node *"],
    ["printf S >> tally", "printf S >> tally"],
  ]) {
    const request = permissionRequest("session", {
      id: "p",
      provider: "claude",
      kind: "tool",
      name: "Bash",
      input: { command },
      suggestions: [
        {
          type: "addRules",
          rules: [{ toolName: "Bash", ruleContent }],
          behavior: "allow",
          destination: "localSettings",
        },
      ],
    });
    expect(request.params.options).toHaveLength(2);
    expect(
      request.answer({ outcome: { outcome: "selected", optionId: "allow_for_session" } }),
    ).toEqual({ behavior: "deny" });
  }
});

// claude/agent.plugin-prompt.real.e2e.test.ts: a Claude Code plugin's prompt starts an idle
// turn, and only the replay stream carries it. RS saved its own prompt when it sent it.
test("Claude worker streams a plugin prompt into the live timeline once, without echoing RS prompts", async () => {
  const { sessionId, frames, output, finish } = await open();
  await finish();
  const userChunks = () =>
    frames.flatMap((frame) => {
      const update = (frame.params as { update?: { sessionUpdate?: string; content?: unknown } })
        ?.update;
      return update?.sessionUpdate === "user_message_chunk" ? [update.content] : [];
    });
  expect(userChunks()).toEqual([]);
  output.write({
    type: "user",
    isReplay: true,
    origin: { kind: "plugin" },
    uuid: randomUUID(),
    session_id: sessionId,
    parent_tool_use_id: null,
    message: { role: "user", content: "For the plugin probe, reply with PLUGIN_REPLY." },
  });
  await vi.waitFor(() =>
    expect(userChunks()).toEqual([
      { type: "text", text: "For the plugin probe, reply with PLUGIN_REPLY." },
    ]),
  );
});

// claude/agent.interrupt-restart-regression.test.ts "scopes SDK error codes to the failed
// parent turn": RS reads the code from data.errorKind, as from claude-agent-acp.
test.each([
  [
    { type: "assistant", error: "authentication_failed", message: { content: "Denied" } },
    "authentication_failed",
  ],
  [{ type: "rate_limit_event", rate_limit_info: { status: "rejected" } }, "rate_limit"],
  [{ type: "rate_limit_event", rate_limit_info: { status: "allowed_warning" } }, undefined],
  [
    {
      type: "assistant",
      error: "rate_limit",
      parent_tool_use_id: "tool-1",
      message: { content: "Denied" },
    },
    undefined,
  ],
] as const)(
  "Claude worker keeps the SDK error code of a failed prompt (%#)",
  async (frame, code) => {
    const { sessionId, frames, output } = await open();
    output.write({ ...frame, session_id: sessionId });
    output.write({
      type: "result",
      subtype: "error_during_execution",
      errors: ["Something broke while the turn was running."],
      num_turns: 0,
      is_error: true,
      usage: { input_tokens: 1, output_tokens: 1 },
      total_cost_usd: 0,
      session_id: sessionId,
    });
    await vi.waitFor(() => expect(frames.find((f) => f.id === 3)).toBeDefined());
    const { error } = frames.find((f) => f.id === 3) as { error: { data?: unknown } };
    expect(error.data).toEqual(code ? { errorKind: code } : undefined);
  },
);

// Each permission decision the worker made, recorded for the Rust shadow's replay
// (rust/crates/agents/src/runtime/tasks/worker/permissions.rs). Covers every prompt type,
// bypass, a session grant retained for the next matching ask but not an unrelated one, and a
// fresh session that holds no grant.
test("records permission decisions for the Rust shadow", async () => {
  const records: string[] = [];
  const ids = new Map<string, string>();
  const stable = (text: string) =>
    text.replace(/permission-[0-9a-f-]{36}/g, (id) => {
      if (!ids.has(id)) ids.set(id, `permission-${ids.size + 1}`);
      return ids.get(id)!;
    });
  const record = (session: number, frames: Record<string, unknown>[], from: number) => {
    for (const frame of frames.slice(from)) {
      const update = (frame.params as { update?: Record<string, unknown> } | undefined)?.update;
      if (update?.sessionUpdate !== "paseo_claude_permission") continue;
      records.push(
        stable(JSON.stringify({ session, input: update.input, expected: update.expected })),
      );
    }
  };
  const drive = async (session: number, resume?: string) => {
    const opened = await open(resume);
    const { launch, frames, worker, send, sessionId } = opened;
    let rpc = 10;
    const seen = new Set<unknown>();
    const ask = async (
      toolName: string,
      input: Record<string, unknown>,
      options: Record<string, unknown>,
      result: unknown,
    ) => {
      // Not awaited: a refused answer leaves the ask pending.
      void launch.canUseTool!(toolName, input, {
        signal: new AbortController().signal,
        ...options,
      }).catch(() => undefined);
      if (result === undefined) return;
      const request = () =>
        frames.find(
          (f) =>
            (f.method === "session/request_permission" || f.method === "elicitation/create") &&
            !seen.has(f.id),
        );
      await vi.waitFor(() => expect(request()).toBeDefined());
      const id = request()!.id;
      seen.add(id);
      await worker.receive(JSON.stringify({ jsonrpc: "2.0", id, result }));
    };
    const mode = (modeId: string) => send("session/set_mode", { sessionId, modeId }, rpc++);
    const pick = (optionId: string) => ({ outcome: { outcome: "selected", optionId } });
    const npm = {
      toolUseID: "tool-npm",
      suggestions: [
        {
          type: "addRules",
          rules: [{ toolName: "Bash", ruleContent: "npm test" }],
          behavior: "allow",
          destination: "localSettings",
        },
      ],
    };
    return { ...opened, ask, mode, pick, npm };
  };

  const first = await drive(1);
  const { ask, mode, pick, npm } = first;
  // Tool: allow for the session, then the same command again and an unrelated one.
  await ask("Bash", { command: "npm test" }, npm, pick("allow_for_session"));
  await ask("Bash", { command: "npm test" }, npm, pick("allow_once"));
  await ask("Bash", { command: "ls -la" }, { toolUseID: "tool-ls" }, pick("reject_once"));
  await ask(
    "Bash",
    { command: "rm -rf build > log" },
    { decisionReason: "\u001b[1mDangerous\u001b[0m  ", suppressAlwaysAllowRule: true, ...npm },
    pick("allow_once"),
  );
  await ask(
    "mcp__example__write_note",
    { text: "x".repeat(20_000) },
    { toolUseID: "tool-mcp", mcpServer: { name: "example" } },
    pick("allow_once"),
  );
  await ask(
    "Write",
    { file_path: "/tmp/a", content: "a" },
    {},
    { outcome: { outcome: "cancelled" } },
  );
  // Question: options, multi select, free text and a header; then declined and malformed.
  const questions = [
    {
      question: "Which database?",
      header: "Database",
      options: [{ label: "Postgres", description: "Relational" }, { label: "Redis" }],
    },
    {
      question: "Which extras?",
      header: "Extras",
      multiSelect: true,
      options: [{ label: "Cache" }, { label: "Queue" }],
    },
  ];
  await ask(
    "AskUserQuestion",
    { questions },
    { toolUseID: "tool-ask" },
    {
      action: "accept",
      content: {
        question_0: "Postgres",
        question_1: ["Cache", "Queue"],
        question_1_custom: "Logs",
      },
    },
  );
  await ask(
    "AskUserQuestion",
    { questions: [questions[0]] },
    { toolUseID: "tool-ask-2" },
    { action: "decline" },
  );
  await ask(
    "AskUserQuestion",
    { questions: [{ question: "Free text?", header: "Note", options: [] }] },
    {},
    { action: "accept", content: { question_0_custom: "  " } },
  );
  await ask("AskUserQuestion", { questions: [{ question: "No options" }] }, {}, undefined);
  // Plan: from Bypass, implement and resume Bypass; from the default mode, reject.
  await mode("bypassPermissions");
  await ask("Bash", { command: "rm -rf dist" }, { decisionReasonType: "safetyCheck" }, undefined);
  await ask(
    "Bash",
    { command: "rm -rf dist" },
    { decisionReasonType: "rule", matchedAskRule: true },
    pick("allow_once"),
  );
  await mode("plan");
  await ask(
    "ExitPlanMode",
    { plan: "1. Build\n2. Ship" },
    { toolUseID: "tool-plan" },
    pick("implement_resume"),
  );
  await mode("default");
  await mode("plan");
  await ask("ExitPlanMode", { plan: "Again" }, {}, pick("reject"));
  record(1, first.frames, 0);
  await first.finish();

  // A fresh session: the grant is gone.
  const second = await drive(2);
  await second.ask("Bash", { command: "npm test" }, second.npm, second.pick("allow_once"));
  record(2, second.frames, 0);
  await second.finish();

  const text = records.join("\n") + "\n";
  expect(text).toContain('"retained":true');
  await expect(text).toMatchFileSnapshot(
    "../../../../../../../rust/crates/agents/tests/fixtures/claude-permissions.jsonl",
  );
});

interface OpenedModels {
  sessionId: string;
  models: {
    currentModelId: string;
    availableModels: {
      modelId: string;
      name: string;
      _meta: { reasoningEfforts?: { id: string }[]; reasoningEffort?: string };
    }[];
  };
  configOptions: { id: string; currentValue: string; options: { value: string }[] }[];
}

const optionValues = (response: Pick<OpenedModels, "configOptions">, id: string) =>
  response.configOptions.find((option) => option.id === id)?.options.map(({ value }) => value);

/** A worker on the real discovery, against a `claude` that answers only the handshake. */
async function probeWorker(models: string[], discover = discoverClaudeModels) {
  const dir = await createTempDir("claude-worker-models-");
  vi.stubEnv("CLAUDE_CONFIG_DIR", dir);
  vi.stubEnv("TMPDIR", dir);
  onTestFinished(() => {
    vi.unstubAllEnvs();
  });
  const claude = await createFakeClaudeExecutable(dir, models);
  const file = join(dir, "cache", "models.json");
  const start = () => {
    const frames: Record<string, unknown>[] = [];
    const worker = new ClaudeWorker(
      (frame) => frames.push(frame),
      new ClaudeWorkerCatalog({
        file,
        discover,
        createClient: (discoverModels) =>
          new ClaudeAgentClient({
            logger: createTestLogger(),
            discoverModels,
            resolveBinary: async () => claude.path,
            resolveVersion: async () => "2.1.400",
          }),
      }),
    );
    onTestFinished(() => worker.close());
    let id = 0;
    const request = async (method: string, params: object) => {
      id += 1;
      const rpc = id;
      await worker.receive(JSON.stringify({ jsonrpc: "2.0", id: rpc, method, params }));
      const reply = frames.find((frame) => frame.id === rpc);
      expect(reply?.error).toBeUndefined();
      return reply?.result as OpenedModels;
    };
    return { worker, request };
  };
  const discoveryDirs = async () =>
    (await readdir(dir)).filter((name) => name.startsWith("paseo-claude-model-discovery-"));
  return { dir, claude, file, start, discoveryDirs };
}

const PROBE = { cwd: process.cwd(), mcpServers: [] };
const SESSION = { ...PROBE, _meta: { paseo: { rustSubagents: false } } };

test.skipIf(process.platform === "win32")(
  "a catalog probe offers discovered models, and later sessions reuse them",
  async () => {
    const { claude, start, discoveryDirs } = await probeWorker([
      "claude-opus-5-6",
      "claude-nova-9",
    ]);
    expect(getClaudeManifestModels().map(({ id }) => id)).not.toContain("claude-nova-9");
    const probe = start();
    const offered = await probe.request("session/new", PROBE);
    expect(offered.models.availableModels.map(({ modelId }) => modelId)).toEqual([
      "claude-opus-5-6",
      "claude-nova-9",
      "default",
      "opus",
      "sonnet",
      "haiku",
    ]);
    expect(offered.models.availableModels[1]?._meta).toMatchObject({
      reasoningEfforts: [{ id: "low" }, { id: "medium" }, { id: "high" }],
      reasoningEffort: "high",
    });
    // The reply waits for Claude Code to exit, since RS kills the probe once it has it.
    expect(await discoveryDirs()).toEqual([]);

    const { sessionId } = offered;
    const selected = await probe.request("session/set_model", {
      sessionId,
      modelId: "claude-nova-9",
    });
    expect(optionValues(selected, "effort")).toEqual(["default", "low", "medium", "high"]);
    expect(optionValues(selected, "fast-mode")).toEqual(["on", "off"]);
    const fast = await probe.request("session/set_config_option", {
      sessionId,
      configId: "fast-mode",
      value: "on",
    });
    expect(fast.configOptions[1]).toMatchObject({ id: "fast-mode", currentValue: "on" });

    const handshakes = await claude.probeCount();
    const session = await start().request("session/new", SESSION);
    expect(session.models).toEqual(offered.models);
    expect(await claude.probeCount()).toBe(handshakes);
  },
);

test.skipIf(process.platform === "win32")(
  "a failed discovery falls back to the manifest, then keeps the last discovered models",
  async () => {
    const { claude, start } = await probeWorker(["claude-nova-9"]);
    const ids = async () =>
      (await start().request("session/new", PROBE)).models.availableModels.map(
        ({ modelId }) => modelId,
      );
    await claude.setBroken(true);
    expect(await ids()).toEqual([
      ...getClaudeManifestModels("2.1.400").map(({ id }) => id),
      "default",
      "opus",
      "sonnet",
      "haiku",
    ]);
    await claude.setBroken(false);
    expect(await ids()).toContain("claude-nova-9");
    await claude.setBroken(true);
    expect(await ids()).toEqual(["claude-nova-9", "default", "opus", "sonnet", "haiku"]);
  },
);

test("options follow the selected model, and a custom model stays selected", async () => {
  const { start } = await probeWorker([], async () => ({
    claudeCodeVersion: "2.1.400",
    apiProvider: "firstParty",
    models: [
      {
        value: "default",
        resolvedModel: "claude-nova-9",
        displayName: "Nova",
        description: "",
        supportsEffort: true,
        supportedEffortLevels: ["low", "high"],
        supportsFastMode: true,
      },
      {
        value: "haiku",
        resolvedModel: "claude-haiku-9",
        displayName: "Haiku",
        description: "",
        supportsEffort: false,
        supportsThinkingOff: false,
      },
    ],
  }));
  const probe = start();
  const { sessionId, models, configOptions } = await probe.request("session/new", PROBE);
  expect(models.currentModelId).toBe("default");
  expect(optionValues({ configOptions }, "effort")).toEqual(["default", "low", "high"]);
  const meta = (id: string) => models.availableModels.find(({ modelId }) => modelId === id)?._meta;
  expect(meta("claude-haiku-9")).toEqual({ supportsReasoningEffort: false });
  // An alias has the levels of the model it stands for.
  expect(meta("haiku")).toEqual({ supportsReasoningEffort: false });
  expect(meta("default")?.reasoningEfforts?.map(({ id }) => id)).toEqual([
    "default",
    "low",
    "high",
  ]);
  const haiku = await probe.request("session/set_model", { sessionId, modelId: "claude-haiku-9" });
  expect(optionValues(haiku, "effort")).toEqual(["default"]);
  expect(optionValues(haiku, "fast-mode")).toEqual(["off"]);
  await probe.worker.close();

  const custom = await start().request("session/load", {
    ...SESSION,
    sessionId: randomUUID(),
    _meta: { paseo: { resumeMetadata: { model: "glm-9" } } },
  });
  expect(custom.models.currentModelId).toBe("glm-9");
  expect(optionValues(custom, "effort")).toEqual([
    "default",
    "off",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
  ]);
});

// The manifest cases of models.test.ts, as the worker offers them.
test.each([
  ["gateway/claude-opus-5-5[1m]", ["default", "low", "medium", "high", "xhigh", "max"]],
  ["proxy/claude-opus-5-5", ["default", "low", "medium", "high", "xhigh", "max"]],
  ["gateway/claude-haiku-4-5", ["default", "low", "medium", "high", "max"]],
])("a gateway-prefixed model has the manifest's thinking options: %s", async (model, expected) => {
  const { start } = await probeWorker([], async () => ({ models: [] }));
  const session = await start().request("session/load", {
    ...SESSION,
    sessionId: randomUUID(),
    _meta: { paseo: { resumeMetadata: { model } } },
  });
  expect(session.models.currentModelId).toBe(model);
  expect(optionValues(session, "effort")).toEqual(expected);
  if (expected.includes("xhigh")) {
    const effort = session.configOptions.find(({ id }) => id === "effort");
    expect(JSON.stringify(effort)).toContain("Extra High");
  }
});

test("slow discovery does not hold a session open, and its models arrive during the turn", async () => {
  let answer!: (models: Awaited<ReturnType<typeof discoverClaudeModels>>) => void;
  const discover = vi.fn(
    () =>
      new Promise<Awaited<ReturnType<typeof discoverClaudeModels>>>((resolve) => {
        answer = resolve;
      }),
  );
  // open() returns once session/load has replied and the first turn has started.
  const { frames, sessionId, finish } = await open(
    randomUUID(),
    undefined,
    { model: "claude-nova-9" },
    { discover },
  );
  const opened = frames.find((frame) => frame.id === 2)?.result as OpenedModels;
  expect(opened.models.currentModelId).toBe("claude-nova-9");
  expect(opened.models.availableModels.map(({ modelId }) => modelId)).toContain("claude-opus-5-5");
  expect(optionValues(opened, "fast-mode")).toEqual(["off"]);
  await vi.waitFor(() => expect(discover).toHaveBeenCalledOnce());
  answer({
    models: [
      {
        value: "claude-nova-9",
        displayName: "Nova",
        description: "",
        supportedEffortLevels: ["low", "high"],
        supportsFastMode: true,
      },
    ],
  });
  await vi.waitFor(() =>
    expect(frames).toContainEqual({
      jsonrpc: "2.0",
      method: "session/update",
      params: {
        sessionId,
        update: {
          sessionUpdate: "config_option_update",
          configOptions: [
            expect.objectContaining({
              id: "effort",
              options: [
                { value: "default", name: "Default" },
                { value: "low", name: "Low" },
                { value: "high", name: "High" },
              ],
            }),
            expect.objectContaining({
              id: "fast-mode",
              options: [
                { value: "on", name: "On" },
                { value: "off", name: "Off" },
              ],
            }),
          ],
        },
      },
    }),
  );
  await finish();
});

test.skipIf(process.platform === "win32")(
  "closing during discovery ends its process and removes its directory",
  async () => {
    const { dir, claude, start, discoveryDirs } = await probeWorker(["claude-nova-9"]);
    // Answers nothing and ignores the end of its input, as a hung Claude Code would.
    const portFile = join(dir, "port");
    await writeFile(
      claude.path,
      `#!${process.execPath}
const server = require("node:net").createServer().listen(0, "127.0.0.1", () =>
  require("node:fs").writeFileSync(${JSON.stringify(portFile)}, String(server.address().port)));
`,
    );
    // What a worker killed outright leaves behind goes with the next discovery.
    const abandoned = join(dir, "paseo-claude-model-discovery-old");
    await mkdir(abandoned);
    await utimes(abandoned, 0, 0);
    const { worker } = start();
    const probe = worker.receive(
      JSON.stringify({ jsonrpc: "2.0", id: 1, method: "session/new", params: PROBE }),
    );
    const port = await vi.waitFor(async () => {
      const value = Number(await readFile(portFile, "utf8"));
      expect(value).toBeGreaterThan(0);
      return value;
    });
    await vi.waitFor(async () => expect(await discoveryDirs()).toHaveLength(1));
    await worker.close();
    await probe;
    await waitForProcessExit({ kind: "tcp", port });
    expect(await discoveryDirs()).toEqual([]);
  },
);
