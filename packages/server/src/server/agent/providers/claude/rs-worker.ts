// The holder owns one worker per Claude session. Keep reading while a prompt
// runs so cancel and permission replies reach the same live TS provider.
import { randomUUID } from "node:crypto";
import { createInterface } from "node:readline";
import { setImmediate as nextTick } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import pino from "pino";
import { z } from "zod";
import type { AgentSession, AgentStreamEvent, McpServerConfig } from "../../agent-sdk-types.js";
import { ClaudeAgentClient } from "./agent.js";
import { getClaudeManifestModels, getClaudeCustomModelThinkingOptions } from "./model-manifest.js";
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
        z.object({ name: z.string(), type: z.literal("http"), url: z.string(), headers: pairs }),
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
});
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

class WorkerSession {
  private readonly events: ClaudeWorkerEvents;
  private readonly unsubscribe: () => void;
  private readonly permissions = new Map<string, ReturnType<typeof permissionRequest>>();
  private refreshing = false;
  private closed = false;
  private busy = false;
  private cancelled = false;
  private fast = false;

  constructor(
    readonly id: string,
    private readonly session: AgentSession,
    private readonly send: (message: Frame) => void,
  ) {
    this.events = new ClaudeWorkerEvents(id, (method, params) => this.send({ method, params }));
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
    const availableModels = getClaudeManifestModels().map(({ id, label, description }) => ({
      modelId: id,
      name: label,
      description,
    }));
    for (const alias of ["default", "opus", "sonnet", "haiku"]) {
      if (!availableModels.some((model) => model.modelId === alias))
        availableModels.push({ modelId: alias, name: alias, description: undefined });
    }
    return {
      sessionId: this.id,
      _meta: { paseo: { inventory: this.events.inventory() } },
      modes: { currentModeId: await this.session.getCurrentMode(), availableModes },
      models: {
        currentModelId: (await this.session.getRuntimeInfo()).model ?? "default",
        availableModels,
      },
      configOptions: await this.options(),
    };
  }

  private async options() {
    const info = await this.session.getRuntimeInfo();
    const model = getClaudeManifestModels().find((candidate) => candidate.id === info.model);
    const levels = model?.thinkingOptions ?? getClaudeCustomModelThinkingOptions();
    return [
      {
        id: "thought_level",
        category: "thought_level",
        name: "Thinking",
        type: "select",
        currentValue: info.thinkingOptionId ?? "default",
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
          { value: "on", name: "On" },
          { value: "off", name: "Off" },
        ],
      },
    ];
  }

  private async refreshSafety() {
    const safe = await this.session.canStopRuntime?.().catch(() => false);
    if (!this.closed) this.events.setCanStopRuntime(!this.busy && safe === true);
  }

  private observe(event: AgentStreamEvent) {
    if (event.type === "permission_requested") {
      const id = event.request.id;
      try {
        const request = permissionRequest(this.id, event.request);
        this.permissions.set(id, request);
        this.send({ id, method: request.method, params: request.params });
      } catch {
        void this.session.respondToPermission(id, { behavior: "deny" }).catch(() => undefined);
      }
    } else if (event.type === "permission_resolved" && this.permissions.delete(event.requestId)) {
      this.send({ method: "$/cancel_request", params: { requestId: event.requestId } });
    }
    if (event.type === "turn_canceled") this.cancelled = true;
    this.events.observe(event);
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

  async resolve(id: string, result: unknown) {
    const request = this.permissions.get(id);
    if (!request) return;
    this.permissions.delete(id);
    await this.session.respondToPermission(id, request.answer(result));
  }

  private async sendPrompt(params: Frame) {
    if (this.busy) throw new Error("Claude prompt already active");
    const blocks = prompt.parse(params.prompt);
    this.busy = true;
    this.cancelled = false;
    this.events.setForeground(true);
    this.events.setCanStopRuntime(false);
    try {
      const result = await this.session.run(blocks);
      return { stopReason: result.canceled || this.cancelled ? "cancelled" : "end_turn" };
    } catch (error) {
      if (this.cancelled) return { stopReason: "cancelled" };
      throw error;
    } finally {
      this.events.setForeground(false);
      this.busy = false;
      await nextTick();
      await this.refreshSafety();
    }
  }

  async request(method: string, params: Frame) {
    if (this.closed || params.sessionId !== this.id) throw new Error("Unknown Claude session");
    switch (method) {
      case "session/prompt":
        return this.sendPrompt(params);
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
        if (params.configId === "thought_level" && this.session.setThinkingOption) {
          await this.session.setThinkingOption(value.parse(params.value));
        } else if (params.configId === "fast-mode" && this.session.applyOptions) {
          const enabled = z.enum(["on", "off"]).parse(params.value) === "on";
          await this.session.applyOptions({ fast_mode: enabled });
          this.fast = enabled;
        } else throw new Error("Unknown Claude option");
        return { configOptions: await this.options() };
      default:
        throw new Error("Unsupported Claude worker method");
    }
  }
  async close() {
    if (this.closed) return;
    this.closed = true;
    this.unsubscribe();
    this.permissions.clear();
    await this.session.close();
  }
}

export class ClaudeWorker {
  private live?: WorkerSession;
  private opening = false;
  private closed = false;
  constructor(
    private readonly write: (frame: Frame) => void,
    private readonly client = new ClaudeAgentClient({ logger: pino({ level: "silent" }) }),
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
        _meta: { paseo: { claudeSdkWorker: 1 } },
      };
    if (method === "session/new" || method === "session/load") {
      if (this.opening || this.live) throw new Error("Claude session already open");
      const { cwd, mcpServers } = openParams.parse(params);
      const servers: Record<string, McpServerConfig> = Object.fromEntries(
        mcpServers.map(({ name, ...server }) => [
          name,
          server.type === "http" ? server : { ...server, type: "stdio" as const },
        ]),
      );
      const config = { provider: "claude", cwd, mcpServers: servers };
      const resuming = method === "session/load";
      const id = resuming ? value.parse(params.sessionId) : randomUUID();
      this.opening = true;
      try {
        const session = resuming
          ? await this.client.resumeSession({ provider: "claude", sessionId: id }, config)
          : await this.client.createSession(config, undefined, { freshSessionId: id });
        const worker = new WorkerSession(id, session, this.send);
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
        if (typeof id === "string") await this.live?.resolve(id, frame.result);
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
          },
        });
      }
    }
  }
  async close() {
    this.closed = true;
    await this.live?.close();
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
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
