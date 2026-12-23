// The holder owns one worker per Claude session. Keep reading while a prompt
// runs so cancel and permission replies reach the same live TS provider.
import { randomUUID } from "node:crypto";
import { realpath } from "node:fs/promises";
import { createInterface } from "node:readline";
import { setImmediate as nextTick } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import { z } from "zod";
import type { SDKMessage } from "@anthropic-ai/claude-agent-sdk";
import type { AgentSession, AgentStreamEvent, McpServerConfig } from "../../agent-sdk-types.js";
import { CLAUDE_FAST_MODE_CONTROL } from "./feature-definitions.js";
import { RecordedClaudeRecovery } from "./rs-recovery.js";
import { RecordedClaudeRuntimeSafety } from "./rs-runtime-safety.js";
import { RecordedClaudePermissions } from "./rs-permission-shadow.js";
import { ClaudeSubagentRecorder } from "./rs-subagents.js";
import { ClaudeWorkerCatalog, defaultClaudeCatalogFile } from "./rs-worker-catalog.js";
import { createWorkerPaseoServer } from "./rs-worker-mcp.js";
import { ClaudeWorkerEvents } from "./rs-worker-events.js";
import { permissionRequest } from "./rs-worker-permissions.js";

const pairs = z
  .array(z.object({ name: z.string(), value: z.string() }))
  .default([])
  .transform((entries) => Object.fromEntries(entries.map(({ name, value }) => [name, value])));
const openParams = z.object({
  cwd: z.string().min(1),
  mcpServers: z
    .array(
      z.union([
        z.object({
          name: z.string(),
          type: z.literal("http"),
          url: z.string(),
          headers: pairs,
          paseoBuiltin: z.boolean().optional(),
        }),
        z.object({
          name: z.string(),
          type: z.literal("stdio").optional(),
          command: z.string(),
          args: z.array(z.string()).optional(),
          env: pairs,
        }),
      ]),
    )
    .default([]),
  _meta: z
    .object({
      paseo: z
        .object({
          rustSubagents: z.boolean().optional(),
          resumeMetadata: z.record(z.string(), z.unknown()).optional(),
        })
        .optional(),
    })
    .optional(),
});
// RS sends these on every open, so they stay out of the resume metadata it stores.
const RS_OWNED_CONFIG = new Set(["provider", "cwd", "mcpServers"]);
// RS sends `_meta.paseo` whenever it opens an agent's session and never when it probes the
// catalog (`probe_session` in runtime.rs). Only a probe may wait for model discovery.
const isCatalogProbe = (method: string, params: z.infer<typeof openParams>) =>
  method === "session/new" && params._meta?.paseo === undefined;
const resumeMetadataOf = (params: z.infer<typeof openParams>) =>
  params._meta?.paseo?.resumeMetadata ?? {};
const prompt = z
  .array(
    z.discriminatedUnion("type", [
      z.object({ type: z.literal("text"), text: z.string() }),
      z.object({ type: z.literal("image"), data: z.string(), mimeType: z.string() }),
    ]),
  )
  .min(1);
const frameSchema = z.object({
  id: z.union([z.string(), z.number()]).optional(),
  method: z.string().optional(),
  params: z.record(z.string(), z.unknown()).default({}),
  result: z.unknown().optional(),
});
type Frame = Record<string, unknown>;
const value = z.string().min(1);

// A failed turn's SDK error code (TS turn_failed.code), sent as the RPC error's
// data.errorKind, where RS reads it as it does from claude-agent-acp.
class ClaudeTurnError extends Error {
  constructor(
    message: string,
    readonly errorKind: string,
  ) {
    super(message);
  }
}

const TURN_END = {
  turn_completed: "completed",
  turn_failed: "failed",
  turn_canceled: "canceled",
} as const;

class WorkerSession {
  private readonly events: ClaudeWorkerEvents;
  private readonly unsubscribe: () => void;
  private readonly permissions = new Map<string, ReturnType<typeof permissionRequest>>();
  private refreshing = false;
  private closed = false;
  private busy = false;
  private fast = false;
  private effort = "default";
  private commandsRequested = false;
  private catalogRequested = false;
  private failureCode: string | undefined;
  private resumeMetadata: string;

  constructor(
    readonly id: string,
    private readonly session: AgentSession,
    private readonly send: (message: Frame) => void,
    runtimeSafety: RecordedClaudeRuntimeSafety,
    private readonly permissionShadow: RecordedClaudePermissions,
    private readonly subagents: ClaudeSubagentRecorder,
    private readonly recovery: RecordedClaudeRecovery,
    private readonly catalog: ClaudeWorkerCatalog,
  ) {
    this.resumeMetadata = this.currentResumeMetadata();
    this.events = new ClaudeWorkerEvents(
      id,
      (method, params) => this.send({ method, params }),
      (item) => runtimeSafety.safetyId(item),
      recovery,
    );
    this.unsubscribe = session.subscribe((event) => this.observe(event));
  }

  async start(resuming: boolean) {
    if (resuming) {
      for await (const event of this.session.streamHistory()) this.events.observe(event, true);
    }
    await this.refreshSafety();
    const availableModes = (await this.session.getAvailableModes()).map(
      ({ id, label, description }) => ({ id, name: label, description }),
    );
    return {
      sessionId: this.id,
      _meta: {
        paseo: { inventory: this.events.inventory(), recovery: this.recovery.opened() },
      },
      modes: { currentModeId: await this.session.getCurrentMode(), availableModes },
      models: {
        currentModelId: (await this.session.getRuntimeInfo()).model ?? "default",
        availableModels: this.catalog.availableModels(),
      },
      configOptions: await this.options(),
    };
  }

  private async options() {
    const info = await this.session.getRuntimeInfo();
    const levels = this.catalog.thinkingOptions(info.model);
    // The session's own controls, so what is offered here is what applyOptions accepts.
    const fastMode = this.session.controls?.some(({ key }) => key === CLAUDE_FAST_MODE_CONTROL.key);
    return [
      {
        id: "effort",
        category: "thought_level",
        name: "Thinking",
        type: "select",
        currentValue: info.thinkingOptionId ?? this.effort,
        options: [
          { value: "default", name: "Default" },
          ...levels.map(({ id, label }) => ({ value: id, name: label })),
        ],
      },
      {
        id: "fast-mode",
        name: "Fast mode",
        type: "select",
        currentValue: this.fast ? "on" : "off",
        options: [
          ...(fastMode ? [{ value: "on", name: "On" }] : []),
          { value: "off", name: "Off" },
        ],
      },
    ];
  }

  // listCommands opens the SDK query. Share the first turn's launch, so an RS
  // catalog probe doesn't start Claude or race the persisted mode and model.
  private async publishCommands() {
    if (!this.session.listCommands || this.commandsRequested) return;
    this.commandsRequested = true;
    try {
      const commands = await this.session.listCommands();
      if (this.closed) return;
      this.send({
        method: "session/update",
        params: {
          sessionId: this.id,
          update: {
            sessionUpdate: "available_commands_update",
            availableCommands: commands.map(({ name, description, argumentHint, kind }) => ({
              name,
              description,
              input: { hint: argumentHint },
              _meta: { kind },
            })),
          },
        },
      });
    } catch {
      // Keep the last known commands and retry discovery on the next turn.
      this.commandsRequested = false;
    }
  }

  // A session opens with the saved catalog. When that is missing or outdated, discover the
  // models beside the first turn, so opening never waits and an unused session starts nothing.
  private async refreshCatalog() {
    if (this.catalogRequested || !this.catalog.outdated) return;
    this.catalogRequested = true;
    const before = JSON.stringify(await this.options());
    if (!(await this.catalog.refresh()) || this.closed) return;
    const configOptions = await this.options();
    if (this.closed || JSON.stringify(configOptions) === before) return;
    this.send({
      method: "session/update",
      params: {
        sessionId: this.id,
        update: { sessionUpdate: "config_option_update", configOptions },
      },
    });
  }

  // TS persists the session's handle metadata (Claude's prompt snapshot receipt among it) and
  // resumes with it. RS stores what this reports per agent and returns it on session/load.
  private currentResumeMetadata() {
    const handle = this.session.describePersistence();
    if (!handle || handle.sessionId !== this.id) return "{}";
    return JSON.stringify(
      Object.fromEntries(
        Object.entries(handle.metadata ?? {}).filter(([key]) => !RS_OWNED_CONFIG.has(key)),
      ),
    );
  }

  private publishResumeMetadata() {
    if (this.closed) return;
    const json = this.currentResumeMetadata();
    if (json === this.resumeMetadata) return;
    this.resumeMetadata = json;
    this.send({
      method: "session/update",
      params: {
        sessionId: this.id,
        update: { sessionUpdate: "paseo_resume_metadata", metadata: JSON.parse(json) },
      },
    });
  }

  /** Session state the Rust daemon derives idle from, compared with the worker's `idle`. */
  activity(input: Record<string, unknown>) {
    if (this.closed) return;
    this.send({
      method: "session/update",
      params: { sessionId: this.id, update: { sessionUpdate: "paseo_claude_activity", input } },
    });
  }

  /** The SDK messages that open and close turns and queued messages. */
  observeMessage(message: SDKMessage) {
    const record = message as unknown as Record<string, unknown>;
    if (message.type === "result") this.activity({ type: "result" });
    else if (message.type === "system" && message.subtype === "init")
      this.activity({ type: "init" });
    else if (
      record.type === "command_lifecycle" &&
      typeof record.command_uuid === "string" &&
      typeof record.state === "string"
    )
      this.activity({ type: "command", id: record.command_uuid, state: record.state });
  }

  private async refreshSafety() {
    const safe = await this.session.canStopRuntime?.().catch(() => false);
    const idle = this.session.isRuntimeIdle?.() === true;
    // Nothing is mid-route, so every decision for the last message is recorded.
    if (idle) this.subagents.flush();
    if (!this.closed)
      this.events.setCanStopRuntime(!this.busy && safe === true, !this.busy && idle);
  }

  private observe(event: AgentStreamEvent) {
    if (event.type === "permission_requested")
      this.activity({ type: "permission", id: event.request.id, open: true });
    if (event.type === "permission_resolved")
      this.activity({ type: "permission", id: event.requestId, open: false });
    if (event.type === "permission_requested") {
      const id = event.request.id;
      let shown: ReturnType<typeof permissionRequest> | null = null;
      try {
        const request = permissionRequest(this.id, event.request);
        shown = request;
        this.permissions.set(id, request);
        this.send({ id, method: request.method, params: request.params });
      } catch {
        shown = null;
        // Recorded before the denial, whose answer frame must follow the ask.
        this.permissionShadow.prompted(id, null);
        // The session emits permission_requested before it registers the request as
        // pending, in the same synchronous step; deny once it has.
        queueMicrotask(() => {
          void this.session.respondToPermission(id, { behavior: "deny" }).catch(() => undefined);
        });
      }
      if (shown) this.permissionShadow.prompted(id, shown);
    } else if (event.type === "permission_resolved" && this.permissions.delete(event.requestId)) {
      this.send({ method: "$/cancel_request", params: { requestId: event.requestId } });
    }
    if (event.type === "options_changed" && typeof event.patch.fast_mode === "boolean") {
      this.fast = event.patch.fast_mode;
    }
    if (event.type === "thinking_option_changed") this.effort = event.thinkingOptionId ?? "default";
    if (event.type === "turn_started") {
      void this.publishCommands();
      void this.refreshCatalog().catch(() => undefined);
    }
    // As ClaudeWorkerEvents.finishTurn, a stale terminal does not end the prompt's turn.
    const turnId = this.events.activeTurnId;
    if (
      event.type === "turn_failed" &&
      this.busy &&
      !(event.turnId && turnId && event.turnId !== turnId)
    ) {
      this.failureCode = event.code;
    }
    this.events.observe(event);
    this.recordTurn(event);
    this.publishResumeMetadata();
    // Claude's SDK message pump holds a safety veto during subscriber callbacks.
    // Probe after the pump releases it, coalescing events in the same tick.
    if (!this.refreshing) {
      this.refreshing = true;
      setImmediate(() => {
        this.refreshing = false;
        if (!this.closed) void this.refreshSafety();
      });
    }
  }

  private turnState() {
    return {
      active: this.recovery.label(this.events.activeTurnId),
      autonomous: this.events.autonomous,
      cancelled: this.events.cancelled,
      failure: this.failureCode !== undefined,
    };
  }

  private recordTurn(event: AgentStreamEvent) {
    if (event.type === "turn_started") {
      this.recovery.record({
        input: { type: "turn_start", turn: this.recovery.label(event.turnId) },
        expected: this.turnState(),
      });
    } else if (
      event.type === "turn_completed" ||
      event.type === "turn_failed" ||
      event.type === "turn_canceled"
    ) {
      this.recovery.record({
        input: {
          type: "turn_end",
          event: TURN_END[event.type],
          turn: this.recovery.label(event.turnId),
          code: event.type === "turn_failed" && event.code !== undefined,
        },
        expected: { ...this.turnState(), ...this.events.lastTurnEnd },
      });
    }
  }

  private promptEnd(
    input: { outcome: "returned" | "threw"; canceled: boolean; error: boolean },
    stopReason: "cancelled" | "end_turn" | null,
    errorKind: boolean,
  ) {
    this.recovery.record({
      input: { type: "prompt_end", ...input },
      expected: { stopReason, errorKind },
    });
  }

  async resolve(id: string, result: unknown) {
    const request = this.permissions.get(id);
    if (!request) return;
    this.permissions.delete(id);
    this.activity({ type: "permission", id, open: false });
    const response = request.answer(result);
    this.permissionShadow.answering(id, result, response);
    await this.session.respondToPermission(id, response);
  }

  private async sendPrompt(params: Frame) {
    if (this.busy) throw new Error("Claude prompt already active");
    const blocks = prompt.parse(params.prompt);
    this.busy = true;
    this.activity({ type: "prompt", active: true });
    this.failureCode = undefined;
    this.events.setForeground(true);
    this.recovery.record({ input: { type: "prompt_start" }, expected: this.turnState() });
    this.events.setCanStopRuntime(false);
    try {
      const result = await this.session.run(blocks, { clientMessageId: randomUUID() });
      const stopReason = result.canceled || this.events.cancelled ? "cancelled" : "end_turn";
      const canceled = result.canceled === true;
      this.promptEnd({ outcome: "returned", canceled, error: false }, stopReason, false);
      return { stopReason };
    } catch (error) {
      const threw = { outcome: "threw" as const, canceled: false, error: error instanceof Error };
      if (this.events.cancelled) {
        this.promptEnd(threw, "cancelled", false);
        return { stopReason: "cancelled" };
      }
      const errorKind = Boolean(this.failureCode) && error instanceof Error;
      this.promptEnd(threw, null, errorKind);
      if (this.failureCode && error instanceof Error) {
        throw new ClaudeTurnError(error.message, this.failureCode);
      }
      throw error;
    } finally {
      this.events.setForeground(false);
      this.busy = false;
      this.activity({ type: "prompt", active: false });
      await nextTick();
      await this.refreshSafety();
    }
  }

  private async setOption(params: Frame) {
    if (
      (params.configId === "thought_level" || params.configId === "effort") &&
      this.session.setThinkingOption
    ) {
      const effort = value.parse(params.value);
      await this.session.setThinkingOption(effort);
      this.effort = effort;
    } else if (params.configId === "fast-mode" && this.session.applyOptions) {
      const enabled = z.enum(["on", "off"]).parse(params.value) === "on";
      await this.session.applyOptions({ fast_mode: enabled });
      this.fast = enabled;
    } else throw new Error("Unknown Claude option");
    return { configOptions: await this.options() };
  }

  async request(method: string, params: Frame) {
    try {
      return await this.dispatch(method, params);
    } finally {
      this.publishResumeMetadata();
    }
  }

  private async dispatch(method: string, params: Frame) {
    if (this.closed || params.sessionId !== this.id) throw new Error("Unknown Claude session");
    switch (method) {
      case "session/prompt":
        return this.sendPrompt(params);
      case "_session/steering": {
        const expectedTurnId = this.events.activeTurnId;
        if (expectedTurnId && this.session.steerActiveTurn) {
          const result = await this.session.steerActiveTurn(prompt.parse(params.prompt), {
            expectedTurnId,
          });
          if (result.status === "accepted") return { outcome: "injected" };
        }
        // RS owns fallback delivery. Starting a new turn here would bypass its queue.
        return { outcome: "promptRequired" };
      }
      case "session/cancel":
        await this.session.interrupt();
        return {};
      case "_session/async_task/stop":
        if (!this.session.stopBackgroundWork) throw new Error("Stopping tasks unavailable");
        await this.session.stopBackgroundWork(value.parse(params.asyncTaskId));
        return {};
      case "session/set_mode":
        await this.session.setMode(value.parse(params.modeId));
        return {};
      case "session/set_model":
        if (!this.session.setModel) throw new Error("Setting model unavailable");
        await this.session.setModel(
          params.modelId === "default" ? null : value.parse(params.modelId),
        );
        return { configOptions: await this.options() };
      case "session/set_config_option":
        return this.setOption(params);
      default:
        throw new Error("Unsupported Claude worker method");
    }
  }
  async close() {
    if (this.closed) return;
    this.subagents.flush();
    this.closed = true;
    this.unsubscribe();
    this.permissions.clear();
    await this.session.close();
  }
}

export class ClaudeWorker {
  // The SDK pump serializes messages. Permission replies and interrupts must
  // keep flowing while a child route is outstanding.
  private readonly childRequests = new Map<string, (result: unknown) => void>();

  private childRouter(open: z.infer<typeof openParams>, sessionId: string) {
    if (!open._meta?.paseo?.rustSubagents) return undefined;
    return async (input: unknown) => {
      const id = "child-" + randomUUID();
      const answer = new Promise<unknown>((resolve) => {
        this.childRequests.set(id, resolve);
      });
      const timeout = setTimeout(() => this.childRequests.get(id)?.("timeout"), 2000);
      try {
        this.send({ id, method: "_paseo/claude/subagents", params: { sessionId, input } });
        return await answer;
      } finally {
        clearTimeout(timeout);
        this.childRequests.delete(id);
      }
    };
  }

  private live?: WorkerSession;
  private opening = false;
  private closed = false;
  constructor(
    private readonly write: (frame: Frame) => void,
    private readonly catalog = new ClaudeWorkerCatalog({ file: defaultClaudeCatalogFile() }),
  ) {}
  private send = (frame: Frame) => {
    if (!this.closed) this.write({ jsonrpc: "2.0", ...frame });
  };

  private async request(method: string, params: Frame) {
    if (method === "initialize")
      return {
        protocolVersion: 1,
        agentCapabilities: {
          loadSession: true,
          mcpCapabilities: { http: true },
          promptCapabilities: { image: true },
        },
        _meta: { paseo: { claudeSdkWorker: 1 }, steering: { supported: true } },
      };
    if (method === "session/new" || method === "session/load") {
      if (this.opening || this.live) throw new Error("Claude session already open");
      const open = openParams.parse(params);
      const { cwd, mcpServers } = open;
      const external: [string, McpServerConfig][] = [];
      let builtin: (() => ReturnType<typeof createWorkerPaseoServer>) | undefined;
      for (const server of mcpServers) {
        if (server.type === "http") {
          const { name, url, headers, paseoBuiltin } = server;
          if (name === "paseo" && paseoBuiltin) {
            builtin = () => createWorkerPaseoServer({ url, headers });
          } else {
            external.push([name, { type: "http", url, headers }]);
          }
        } else {
          const { name, ...stdio } = server;
          external.push([name, { ...stdio, type: "stdio" }]);
        }
      }
      const servers = Object.fromEntries(external);
      const resuming = method === "session/load";
      const resumeMetadata = resuming ? resumeMetadataOf(open) : {};
      // As the TS daemon resumes: the stored metadata, then this launch's settings.
      const config = { ...resumeMetadata, provider: "claude", cwd, mcpServers: servers };
      const id = resuming ? value.parse(params.sessionId) : randomUUID();
      this.opening = true;
      try {
        const update = (body: Record<string, unknown>) =>
          this.send({ method: "session/update", params: { sessionId: id, update: body } });
        const subagents = new ClaudeSubagentRecorder(
          (frame) => update({ sessionUpdate: "paseo_claude_subagents", ...frame }),
          this.childRouter(open, id),
        );
        let worker: WorkerSession | undefined;
        const runtimeSafety = new RecordedClaudeRuntimeSafety(
          (transition) => update({ sessionUpdate: "paseo_claude_runtime_safety", ...transition }),
          (message) => {
            subagents.message(message);
            worker?.observeMessage(message);
          },
        );
        const permissionShadow = new RecordedClaudePermissions(({ input, expected }) =>
          update({ sessionUpdate: "paseo_claude_permission", input, expected }),
        );
        const recovery = new RecordedClaudeRecovery(({ input, expected }) =>
          update({ sessionUpdate: "paseo_claude_recovery", input, expected }),
        );
        const context = {
          runtimeSafety,
          permissionShadow,
          subagentDecisions: subagents,
          recovery,
          createWorkerPaseoServer: servers.paseo ? undefined : builtin,
        };
        // Before the session, which reads its model's capabilities as it opens.
        await this.catalog.open(isCatalogProbe(method, open));
        const { client } = this.catalog;
        const session = resuming
          ? await client.resumeSession(
              { provider: "claude", sessionId: id, metadata: resumeMetadata },
              config,
              context,
            )
          : await client.createSession(config, context, { freshSessionId: id });
        const storedModel = resumeMetadata.model;
        recovery.record({
          input: {
            type: "open",
            resuming,
            requested: recovery.label(id),
            storedModel: recovery.label(typeof storedModel === "string" ? storedModel : null),
          },
          expected: {
            session: recovery.label(session.id),
            model: recovery.label((await session.getRuntimeInfo()).model ?? null),
          },
        });
        worker = new WorkerSession(
          id,
          session,
          this.send,
          runtimeSafety,
          permissionShadow,
          subagents,
          recovery,
          this.catalog,
        );
        try {
          if (this.closed) throw new Error("Worker closed");
          const response = await worker.start(resuming);
          if (this.closed) throw new Error("Worker closed");
          this.live = worker;
          return response;
        } catch (error) {
          await worker.close();
          throw error;
        }
      } finally {
        this.opening = false;
      }
    }
    if (!this.live) throw new Error("No open Claude session");
    return this.live.request(method, params);
  }

  async receive(line: string) {
    let id: string | number | undefined;
    try {
      const frame = frameSchema.parse(JSON.parse(line));
      id = frame.id;
      if (!frame.method) {
        if (typeof id === "string") {
          const finish = this.childRequests.get(id);
          if (finish) finish(frame.result);
          else await this.live?.resolve(id, frame.result);
        }
        return;
      }
      const result = await this.request(frame.method, frame.params);
      if (id !== undefined) this.send({ id, result });
    } catch (error) {
      if (error instanceof SyntaxError)
        this.send({ id: null, error: { code: -32700, message: "Invalid JSON" } });
      else if (id !== undefined) {
        const message = error instanceof Error ? error.message : "Claude worker failed";
        this.send({
          id,
          error: {
            code: -32000,
            message: error instanceof z.ZodError ? "Invalid Claude worker parameters" : message,
            ...(error instanceof ClaudeTurnError ? { data: { errorKind: error.errorKind } } : {}),
          },
        });
      }
    }
  }
  async close() {
    this.closed = true;
    for (const finish of this.childRequests.values()) finish("closed");
    await Promise.all([this.catalog.close(), this.live?.close()]);
  }
}

const entry = process.argv[1] && (await realpath(process.argv[1]).catch(() => undefined));
if (entry && import.meta.url === pathToFileURL(entry).href) {
  const worker = new ClaudeWorker((frame) => process.stdout.write(JSON.stringify(frame) + "\n"));
  const lines = createInterface({ input: process.stdin, crlfDelay: Infinity });
  lines.on("line", (line) => {
    void worker.receive(line);
  });
  lines.once("close", () => {
    void worker.close();
  });
  process.once("SIGTERM", () => {
    lines.close();
    process.stdin.pause();
  });
}
