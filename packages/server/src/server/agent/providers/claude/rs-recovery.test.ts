// Records the Claude worker's turn and session recovery decisions for the Rust shadow
// (rust/crates/agents/src/runtime/tasks/worker/recovery.rs), which replays the fixture.
import { createHash, randomUUID } from "node:crypto";
import { EventEmitter } from "node:events";
import type { ChildProcess } from "node:child_process";
import type {
  Options,
  Query,
  SpawnOptions as ClaudeSpawnOptions,
} from "@anthropic-ai/claude-agent-sdk";
import { afterEach, expect, test, vi } from "vitest";
import { createTempDir } from "../../../../test-utils/temp-dir.js";
import { createTestLogger } from "../../../../test-utils/test-logger.js";
import * as spawnUtils from "../../../../utils/spawn.js";
import type {
  AgentModelDefinition,
  AgentSession,
  AgentStreamEvent,
} from "../../agent-sdk-types.js";
import { ClaudeAgentClient } from "./agent.js";
import type { ClaudeQueryInput } from "./query.js";
import { RecordedClaudeRecovery, type RecoveryTransition } from "./rs-recovery.js";
import { ClaudeWorker } from "./rs-worker.js";
import { ClaudeWorkerCatalog } from "./rs-worker-catalog.js";

const FIXTURE = "../../../../../../../rust/crates/agents/tests/fixtures/claude-recovery.jsonl";
const sessions: string[][] = [];

afterEach(() => {
  vi.unstubAllEnvs();
  vi.restoreAllMocks();
});

// Each recorded worker session, in order. The Rust replay starts fresh at each blank line.
function record(frames: RecoveryTransition[]) {
  sessions.push(frames.map((frame) => JSON.stringify(frame)));
}

function workerFrames(frames: Record<string, unknown>[], kinds?: Set<string>) {
  const out: RecoveryTransition[] = [];
  for (const frame of frames) {
    const result = frame.result as { _meta?: { paseo?: { recovery?: RecoveryTransition[] } } };
    out.push(...(result?._meta?.paseo?.recovery ?? []));
    const update = (frame.params as { update?: Record<string, unknown> } | undefined)?.update;
    if (update?.sessionUpdate === "paseo_claude_recovery")
      out.push({ input: update.input, expected: update.expected } as RecoveryTransition);
  }
  return kinds ? out.filter((frame) => kinds.has(frame.input.type)) : out;
}

// A scripted provider session: the worker's own turn and replay decisions run on its events.
class ScriptedSession {
  readonly provider = "claude" as const;
  readonly capabilities = {};
  private readonly listeners = new Set<(event: AgentStreamEvent) => void>();
  history: AgentStreamEvent[] = [];
  duringHistory?: () => void;
  script: (emit: (event: AgentStreamEvent) => void) => Promise<{ canceled?: boolean }> =
    async () => ({});
  onInterrupt?: () => void;
  constructor(readonly id: string | null) {}
  subscribe(listener: (event: AgentStreamEvent) => void) {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }
  emit = (event: AgentStreamEvent) => {
    for (const listener of this.listeners) listener(event);
  };
  async *streamHistory() {
    for (const [index, event] of this.history.entries()) {
      if (index === 1) this.duringHistory?.();
      yield event;
    }
  }
  async getAvailableModes() {
    return [];
  }
  async getCurrentMode() {
    return "default";
  }
  async getRuntimeInfo() {
    return { provider: "claude" as const, sessionId: this.id, model: null, modeId: "default" };
  }
  describePersistence() {
    return null;
  }
  isRuntimeIdle() {
    return true;
  }
  async canStopRuntime() {
    return true;
  }
  async run() {
    return {
      sessionId: this.id ?? "",
      finalText: "",
      timeline: [],
      ...(await this.script(this.emit)),
    };
  }
  async interrupt() {
    this.onInterrupt?.();
  }
  async respondToPermission() {}
  async close() {}
}

test("records the worker's replay, turn, cancellation and prompt decisions for RS parity", async () => {
  const id = randomUUID();
  const session = new ScriptedSession(id);
  const child = (childId: string, status?: "running" | "completed" | "failed") =>
    ({
      type: "provider_subagent",
      provider: "claude",
      event: { type: "upsert", id: childId, title: "Agent", ...(status ? { status } : {}) },
    }) as AgentStreamEvent;
  const remove = (childId: string) =>
    ({
      type: "provider_subagent",
      provider: "claude",
      event: { type: "remove", id: childId },
    }) as AgentStreamEvent;
  // The transcript before the restart: one child still running, one finished, one later
  // removed, and one the live session reports again before its history replays.
  session.history = [
    child("toolu_running", "running"),
    child("toolu_done", "running"),
    child("toolu_done", "completed"),
    child("toolu_live", "running"),
    child("toolu_gone", "completed"),
    remove("toolu_gone"),
    child("toolu_untouched"),
  ];
  session.duringHistory = () => session.emit(child("toolu_live", "running"));
  const client = {
    resumeSession: async () => session,
    createSession: async () => session,
    fetchCatalog: async () => ({ models: [], modes: [] }),
    getCatalogBinaryFingerprint: async () => "",
    resolveConfiguredModel: (model: AgentModelDefinition) => model,
    shutdown: async () => {},
  } as unknown as ClaudeAgentClient;
  const frames: Record<string, unknown>[] = [];
  const worker = new ClaudeWorker(
    (frame) => frames.push(frame),
    new ClaudeWorkerCatalog({ createClient: () => client }),
  );
  const send = (method: string, params: object, rpc?: number) =>
    worker.receive(JSON.stringify({ jsonrpc: "2.0", method, params, id: rpc }));
  await send("session/load", { cwd: process.cwd(), sessionId: id }, 1);
  expect(frames.at(-1)).toMatchObject({ id: 1, result: { sessionId: id } });
  const turn = (type: "turn_started" | "turn_completed" | "turn_canceled", turnId?: string) =>
    ({ type, provider: "claude", ...(turnId ? { turnId } : {}) }) as AgentStreamEvent;
  const failed = (turnId: string | undefined, code?: string) =>
    ({
      type: "turn_failed",
      provider: "claude",
      error: "failed",
      ...(turnId ? { turnId } : {}),
      ...(code ? { code } : {}),
    }) as AgentStreamEvent;
  let rpc = 10;
  const prompt = (text: string) =>
    send("session/prompt", { sessionId: id, prompt: [{ type: "text", text }] }, ++rpc);
  const result = () => frames.at(-1) as { result?: { stopReason?: string }; error?: unknown };

  // A completed prompt.
  session.script = async (emit) => {
    emit(turn("turn_started", "t1"));
    emit(turn("turn_completed", "t1"));
    return {};
  };
  await prompt("one");
  expect(result().result?.stopReason).toBe("end_turn");

  // Cancelled mid-turn: the SDK reports the run as finished, or throws after the cancel.
  for (const canceled of [false, true, undefined]) {
    session.script = (emit) =>
      new Promise((resolve, reject) => {
        emit(turn("turn_started", "t2"));
        session.onInterrupt = () => {
          emit(turn("turn_canceled", "t2"));
          if (canceled === undefined) reject(new Error("aborted"));
          else resolve({ canceled });
        };
      });
    const running = prompt("cancel me");
    await vi.waitFor(() => expect(session.onInterrupt).toBeDefined());
    await send("session/cancel", { sessionId: id }, 2);
    await running;
    session.onInterrupt = undefined;
    expect(result().result?.stopReason).toBe("cancelled");
  }

  // A failed turn keeps its SDK error code; one without a code, or a stale one, does not.
  for (const [code, staleCode] of [
    ["rate_limit", undefined],
    [undefined, undefined],
    [undefined, "overloaded"],
  ] as const) {
    session.script = async (emit) => {
      emit(turn("turn_started", "t3"));
      if (staleCode) emit(failed("t-old", staleCode));
      emit(failed("t3", code));
      throw new Error("turn failed");
    };
    await prompt("fail");
    expect(result().error).toBeDefined();
  }
  // A non-Error rejection carries no code.
  session.script = async (emit) => {
    emit(turn("turn_started", "t4"));
    emit(failed("t4", "rate_limit"));
    throw Object.assign(Object.create(null), { message: "not an error" });
  };
  await prompt("fail differently");

  // A stale terminal does not end the prompt's turn.
  session.script = async (emit) => {
    emit(turn("turn_started", "t5"));
    emit(turn("turn_completed", "t-old"));
    emit(turn("turn_completed", "t5"));
    return {};
  };
  await prompt("stale");

  // Autonomous turns between prompts: completed, cancelled, failed and unnamed.
  session.emit(turn("turn_started", "a1"));
  session.emit(turn("turn_completed", "a1"));
  session.emit(turn("turn_started", "a2"));
  session.emit(turn("turn_canceled", "a2"));
  session.emit(turn("turn_started", "a3"));
  session.emit(failed("a3", "server_error"));
  session.emit(turn("turn_started"));
  session.emit(turn("turn_completed"));

  // The live session settles the replayed children.
  session.emit(child("toolu_running", "completed"));
  session.emit(remove("toolu_done"));
  session.emit(child("toolu_new"));
  await worker.close();
  record(
    workerFrames(
      frames,
      new Set(["child", "prompt_start", "turn_start", "turn_end", "prompt_end"]),
    ),
  );
});

// The real provider session decides the resumed session id and model, the resume binding and
// whether Claude Code keeps its recorded system prompt.
test("records resume, recorded prompt and fork decisions for RS parity", async () => {
  const home = await createTempDir("claude-recovery-");
  vi.stubEnv("CLAUDE_CONFIG_DIR", home);
  const append = createHash("sha256").update("").digest("hex");
  const open = async (resume: string | undefined, metadata?: Record<string, unknown>) => {
    const frames: Record<string, unknown>[] = [];
    let launch: Options | undefined;
    const catalog = new ClaudeWorkerCatalog({
      discover: async () => ({ models: [] }),
      createClient: (discoverModels) =>
        new ClaudeAgentClient({
          logger: createTestLogger(),
          discoverModels,
          resolveBinary: async () => "/test/claude",
          resolveVersion: async () => "2.1.346",
          queryFactory: ({ prompt, options }) => {
            launch = options;
            return createAcknowledgingQuery(
              prompt,
              completedTurn(resume ?? options.sessionId ?? ""),
            );
          },
        }),
    });
    const worker = new ClaudeWorker((frame) => frames.push(frame), catalog);
    const send = (method: string, params: object, rpc?: number) =>
      worker.receive(JSON.stringify({ jsonrpc: "2.0", method, params, id: rpc }));
    await send(
      resume ? "session/load" : "session/new",
      {
        cwd: process.cwd(),
        sessionId: resume,
        ...(metadata ? { _meta: { paseo: { resumeMetadata: metadata } } } : {}),
      },
      1,
    );
    const { sessionId } = (frames.at(-1) as { result: { sessionId: string } }).result;
    await send("session/prompt", { sessionId, prompt: [{ type: "text", text: "hi" }] }, 2);
    expect(frames.at(-1)).toMatchObject({ id: 2, result: { stopReason: "end_turn" } });
    await worker.close();
    record(workerFrames(frames, new Set(["open", "launch"])));
    return launch;
  };
  const fresh = await open(undefined);
  expect(fresh?.sessionId).toBeDefined();
  const id = randomUUID();
  const kept = await open(id, {
    model: "opus",
    claudePromptSnapshot: { sessionId: id, appendHash: append },
  });
  expect(kept?.resume).toBe(id);
  expect(snapshotOf(kept)).toBeUndefined();
  const changed = await open(id, {
    claudePromptSnapshot: { sessionId: id, appendHash: "0".repeat(64) },
  });
  expect(snapshotOf(changed)).toBe(false);
  await open(id, { model: "sonnet", claudePromptSnapshot: { sessionId: id, detached: true } });
  // A fork's own id resumes, and the parent's receipt says nothing about its record.
  const fork = randomUUID();
  const forked = await open(fork, { claudePromptSnapshot: { sessionId: id, appendHash: append } });
  expect(forked?.resume).toBe(fork);
  expect(snapshotOf(forked)).toBe(false);
  await open(randomUUID(), {});
});

// What the session does when the Claude Code process exits, mid-turn or between prompts.
test("records the CLI exit decisions for RS parity", async () => {
  const exits: RecoveryTransition[] = [];
  const recovery = new RecordedClaudeRecovery((frame) => exits.push(frame));
  recovery.opened();
  const run = async (
    events: unknown[],
    exit: (
      child: ReturnType<typeof createChildProcessStub>,
      session: AgentSession,
    ) => Promise<void>,
    tail?: Promise<unknown>,
  ) => {
    let options: Options | undefined;
    const child = createChildProcessStub();
    vi.spyOn(spawnUtils, "spawnProcess").mockReturnValue(child);
    const client = new ClaudeAgentClient({
      logger: createTestLogger(),
      resolveBinary: async () => "/test/claude/bin",
      queryFactory: ({ prompt, options: launch }: ClaudeQueryInput) => {
        options = launch;
        return createAcknowledgingQuery(prompt, events, tail);
      },
    });
    const session = await client.createSession(
      { provider: "claude", cwd: process.cwd() },
      { recovery },
    );
    const spawn = () => options?.spawnClaudeCodeProcess?.(SPAWN_OPTIONS);
    try {
      await exit(Object.assign(child, { spawn }), session);
    } finally {
      await session.close();
      vi.restoreAllMocks();
    }
  };
  const SESSION = "claude-recovery-exit";
  // Idle with nothing running, clean exit: quiet.
  await run(completedTurn(SESSION), async (child, session) => {
    await session.run("first");
    await expect.poll(() => session.canStopRuntime?.(), { timeout: 10_000 }).toBe(true);
    child.spawn();
    child.emit("exit", 0, null);
    // The same process again: no longer the session's.
    child.emit("exit", 0, null);
  });
  // Between prompts with a child (a background workflow) still running, clean or not.
  for (const code of [0, 1]) {
    await run(runningWorkflowTurn(SESSION), async (child, session) => {
      await session.run("run a workflow in the background");
      await expect.poll(() => session.canStopRuntime?.(), { timeout: 10_000 }).toBe(true);
      child.spawn();
      child.emit("exit", code, null);
    });
  }
  // Idle, killed by a signal.
  await run(completedTurn(SESSION), async (child, session) => {
    await session.run("first");
    child.spawn();
    child.emit("exit", null, "SIGKILL");
  });
  // Mid-turn: the query pump reports it, as the SDK stream fails with the process.
  let dies!: (error: Error) => void;
  const stream = new Promise<never>((_resolve, reject) => {
    dies = reject;
  });
  stream.catch(() => undefined);
  await run(
    completedTurn(SESSION).slice(0, 2),
    async (child, session) => {
      const turn = session.run("long").catch(() => undefined);
      await vi.waitFor(() => expect(session.isRuntimeIdle?.()).toBe(false));
      child.spawn();
      child.emit("exit", 1, null);
      dies(new Error("Claude Code process exited with code 1"));
      await turn;
    },
    stream,
  );
  // During teardown.
  await run(completedTurn(SESSION), async (child, session) => {
    await session.run("first");
    child.spawn();
    await session.close();
    child.emit("exit", 0, null);
  });
  const outcomes = exits.flatMap((frame) =>
    frame.input.type === "exit" ? [frame.expected.outcome] : [],
  );
  expect(new Set(outcomes)).toEqual(new Set(["clean", "ignored", "failed", "pump"]));
  record(exits);
  await expect(sessions.map((lines) => lines.join("\n")).join("\n\n") + "\n").toMatchFileSnapshot(
    FIXTURE,
  );
});

function snapshotOf(options: Options | undefined) {
  const prompt = options?.systemPrompt;
  return typeof prompt === "object" && "snapshot" in prompt ? prompt.snapshot : undefined;
}

function completedTurn(sessionId: string) {
  return [
    {
      type: "system",
      subtype: "init",
      session_id: sessionId,
      permissionMode: "default",
      model: "opus",
    },
    { type: "assistant", message: { content: "done" } },
    {
      type: "result",
      subtype: "success",
      usage: { input_tokens: 1, cache_read_input_tokens: 0, output_tokens: 1 },
      total_cost_usd: 0,
    },
  ];
}

function runningWorkflowTurn(sessionId: string) {
  const [init, , result] = completedTurn(sessionId);
  return [
    init,
    {
      type: "assistant",
      message: {
        content: [
          { type: "tool_use", id: "toolu_workflow", name: "Workflow", input: { workflow: "spec" } },
        ],
      },
    },
    {
      type: "system",
      subtype: "task_started",
      task_id: "wf-1",
      tool_use_id: "toolu_workflow",
      task_type: "local_workflow",
      description: "Run the spec workflow",
    },
    {
      type: "system",
      subtype: "task_updated",
      task_id: "wf-1",
      patch: { status: "running", is_backgrounded: true },
    },
    result,
  ];
}

const SPAWN_OPTIONS: ClaudeSpawnOptions = {
  command: "node",
  args: ["claude.js"],
  cwd: process.cwd(),
  env: {},
  signal: new AbortController().signal,
};

function createQueryMock(events: unknown[], tail?: Promise<unknown>): Query {
  let index = 0;
  return {
    next: vi.fn(async () => {
      if (index < events.length) return { done: false, value: events[index++] };
      if (tail) await tail;
      return { done: true, value: undefined };
    }),
    return: vi.fn(async () => ({ done: true, value: undefined })),
    interrupt: vi.fn(async () => undefined),
    close: vi.fn(() => undefined),
    setPermissionMode: vi.fn(async () => undefined),
    setModel: vi.fn(async () => undefined),
    applyFlagSettings: vi.fn(async () => undefined),
    supportedModels: vi.fn(async () => [{ value: "opus", displayName: "Opus" }]),
    supportedCommands: vi.fn(async () => []),
    rewindFiles: vi.fn(async () => ({ canRewind: true })),
    [Symbol.asyncIterator]() {
      return this;
    },
  } as Query;
}

function createAcknowledgingQuery(
  prompt: ClaudeQueryInput["prompt"],
  events: unknown[],
  tail?: Promise<unknown>,
): Query {
  if (typeof prompt === "string") throw new Error("Expected a streaming prompt");
  const submitted = prompt[Symbol.asyncIterator]().next();
  const query = createQueryMock(
    [{ ...(events[0] as object), claude_code_version: "2.1.310" }, ...events.slice(1)],
    tail,
  );
  const nextEvent = query.next.bind(query);
  let acknowledged = false;
  query.next = async () => {
    if (acknowledged) return nextEvent();
    acknowledged = true;
    const { value } = await submitted;
    return {
      done: false,
      value: { type: "command_lifecycle", command_uuid: value.uuid, state: "started" },
    } as Awaited<ReturnType<Query["next"]>>;
  };
  return query;
}

function createChildProcessStub(): ChildProcess {
  const child = new EventEmitter() as ChildProcess;
  child.stderr = new EventEmitter() as ChildProcess["stderr"];
  child.kill = (() => {
    child.emit("exit", null, "SIGTERM");
    return true;
  }) as ChildProcess["kill"];
  return child;
}
