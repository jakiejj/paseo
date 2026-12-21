// Records each runtime safety transition for the Rust daemon, which decides from these frames
// and compares with `expected`. Inputs and decisions carry equality-preserving labels for private
// strings, never SDK messages, commands, descriptions or cron prompts. Each frame's `labels`
// resolves the labels it introduced, so Rust can show a task's real id, description and command;
// Rust keeps them in memory and never logs them. Cron prompts never get a label.
import { createHash } from "node:crypto";
import type { SDKMessage, SessionCronSummary } from "@anthropic-ai/claude-agent-sdk";
import type { AgentBackgroundWorkInput } from "../../background-work/index.js";
import { parseClaudeCodeVersion } from "./model-manifest.js";
import { ClaudeRuntimeSafety } from "./runtime-safety.js";

interface Tool {
  id: string;
  name: string;
  input?: { description?: string; command?: string };
}

type Input =
  | { type: "reset" | "retire" | "prompt_sent" | "prompt_withdrawn" }
  | { type: "init"; version: string }
  | { type: "tasks"; tasks: { task_id: string; task_type: string; description?: string }[] }
  | { type: "started"; taskId: string; toolId: string }
  | { type: "notification"; id: string }
  | { type: "stop"; crons?: { id: string; recurring: boolean }[] }
  | { type: "tools"; tools: Tool[] };

export interface Transition {
  input: Input;
  /** The real value of each label first used since the last frame. */
  labels?: Record<string, string>;
  /** When the worker recorded the transition, ms since the epoch: a new task's start time. */
  at: number;
  expected: {
    canStopRuntime: boolean;
    hasPendingWakeup: boolean;
    inventory?: AgentBackgroundWorkInput[];
  };
}

const TOOLS = new Set(["Bash", "Monitor", "CronCreate", "CronDelete", "ScheduleWakeup"]);
const TYPES = new Set(["local_agent", "local_workflow", "local_bash"]);

export class RecordedClaudeRuntimeSafety extends ClaudeRuntimeSafety {
  private readonly labels = new Map<string, string>();
  private fresh: Record<string, string> = {};
  /**
   * @param publish receives each transition and, for tests, the real inventory it produced.
   * @param observeMessage sees every SDK message the session pumps, before it is routed.
   */
  constructor(
    private readonly publish: (transition: Transition, items?: AgentBackgroundWorkInput[]) => void,
    private readonly observeMessage?: (message: SDKMessage) => void,
  ) {
    super();
  }

  private label(value: string) {
    if (typeof value !== "string" || !value) return "";
    // Keep stable identities until the process retires without retaining command text.
    const key = createHash("sha256").update(value).digest("hex");
    let id = this.labels.get(key);
    if (!id) {
      id = "v" + (this.labels.size + 1);
      this.labels.set(key, id);
      this.fresh[id] = value;
    }
    return id;
  }

  private text(value: unknown) {
    if (typeof value !== "string") return undefined;
    const trimmed = value.trim();
    const label = this.label(trimmed);
    return trimmed === value ? label : " " + label + " ";
  }

  private system(message: Extract<SDKMessage, { type: "system" }>): Input | undefined {
    switch (message.subtype) {
      case "init":
        return {
          type: "init",
          version: parseClaudeCodeVersion(message.claude_code_version ?? "")?.join(".") ?? "",
        };
      case "task_started":
        if (!message.tool_use_id) return;
        return {
          type: "started",
          taskId: this.label(message.task_id),
          toolId: this.label(message.tool_use_id),
        };
      case "task_notification":
        return { type: "notification", id: this.label(message.task_id) };
      case "background_tasks_changed":
        return {
          type: "tasks",
          tasks: message.tasks.map((task) => ({
            task_id: this.label(task.task_id),
            task_type: TYPES.has(task.task_type) ? task.task_type : "other",
            description: this.text(task.description),
          })),
        };
    }
  }

  private input(message: SDKMessage): Input | undefined {
    if (message.type === "system") return this.system(message);
    if (message.type === "assistant") {
      const tools: Tool[] = [];
      for (const block of message.message.content) {
        if (block.type !== "tool_use" || !TOOLS.has(block.name)) continue;
        const input = block.input as Record<string, unknown> | null;
        tools.push({
          name: block.name,
          id: this.label(block.id),
          input: {
            description: this.text(input?.description),
            command: this.text(input?.command),
          },
        });
      }
      if (tools.length) return { type: "tools", tools };
    }
    if (message.type === "stream_event" && message.event.type === "content_block_start") {
      const block = message.event.content_block;
      if (block.type === "tool_use" && block.name === "Monitor")
        return { type: "tools", tools: [{ name: "Monitor", id: this.label(block.id) }] };
    }
    return;
  }

  private static wakeup(item: AgentBackgroundWorkInput) {
    return item.id.startsWith("wakeup:") && item.description === "Scheduled wakeup";
  }

  /** The item's id in recorded inventories. The worker's inventory carries it so Rust,
   * which decides from these labels, can find each task's real fields. */
  safetyId(item: AgentBackgroundWorkInput) {
    return RecordedClaudeRuntimeSafety.wakeup(item)
      ? "wakeup:" + this.label(item.id.slice(7))
      : this.label(item.id);
  }

  private record(input: Input, items?: AgentBackgroundWorkInput[]) {
    const inventory = items?.map((item) => ({
      id: this.safetyId(item),
      kind: item.kind,
      canStop: item.canStop,
      description: RecordedClaudeRuntimeSafety.wakeup(item)
        ? "Scheduled wakeup"
        : (this.text(item.description) ?? null),
      command: this.text(item.command),
    }));
    const labels = Object.keys(this.fresh).length ? this.fresh : undefined;
    this.fresh = {};
    this.publish(
      {
        input,
        ...(labels ? { labels } : {}),
        at: Date.now(),
        expected: {
          canStopRuntime: this.canStopRuntime(),
          hasPendingWakeup: this.hasPendingWakeup(),
          inventory,
        },
      },
      items,
    );
  }

  override reset() {
    super.reset();
    this.labels.clear();
    this.fresh = {};
    this.record({ type: "reset" });
  }

  override retire() {
    super.retire();
    this.labels.clear();
    this.fresh = {};
    this.record({ type: "retire" });
  }

  override notePromptSent() {
    super.notePromptSent();
    this.record({ type: "prompt_sent" });
  }

  override notePromptWithdrawn() {
    super.notePromptWithdrawn();
    this.record({ type: "prompt_withdrawn" });
  }

  override observeStop(crons: readonly SessionCronSummary[] | undefined) {
    const items = super.observeStop(crons);
    this.record(
      {
        type: "stop",
        crons: crons?.map((cron) => ({
          id: this.label(cron.id),
          recurring: Boolean(cron.recurring),
        })),
      },
      items,
    );
    return items;
  }

  override observe(message: SDKMessage) {
    this.observeMessage?.(message);
    const items = super.observe(message);
    const input = this.input(message);
    if (input) this.record(input, items);
    return items;
  }
}
