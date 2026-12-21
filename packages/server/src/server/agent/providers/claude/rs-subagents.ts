// Records the subagent decisions of a Claude SDK worker session for the Rust daemon's shadow:
// each SDK message and lifecycle call the task protocol source and sidechain tracker see, and
// what TypeScript decided (child status, child history entries, and whether a finished task's
// completion goes to the parent or to the subagent that started it). Rust replays the inputs
// with its own port and counts how the decisions compare. TypeScript stays in charge.
//
// Private text (titles, descriptions, prompts, replies, reasoning, handback reports) becomes an
// equality-preserving label. Tool and task ids and statuses are sent as they are.
import { createHash } from "node:crypto";
import type { SDKMessage } from "@anthropic-ai/claude-agent-sdk";
import type { AgentStreamEvent, AgentTimelineItem } from "../../agent-sdk-types.js";
import { ClaudeSidechainTracker } from "./sidechain-tracker.js";
import { readClaudeSubagentHandback } from "./subagent-handback.js";
import {
  ClaudeTaskProtocolSource,
  type ClaudeRestoredSubagent,
  type ClaudeTaskProtocolSourceInput,
} from "./subagents/live-source.js";
import type { SubagentObservation } from "./subagents/observation.js";

type TrackerInput = ConstructorParameters<typeof ClaudeSidechainTracker>[0];

type Block =
  | { t: "text" | "thinking"; text?: string }
  | {
      t: "tool";
      kind: string;
      id?: string;
      name: string;
      input: boolean;
      /** The tool input's `name`, which titles a subagent. */
      named?: string;
      handback?: { report: string | null };
    }
  | { t: "result"; kind: string; callId?: string; toolName?: string; error: boolean }
  | { t: "start"; id?: string; name: string; input: boolean; index: number }
  | { t: "progress"; id?: string; name?: string };

type TaskMessage =
  | {
      subtype: "task_started";
      taskId: string;
      toolId?: string;
      taskType?: string;
      subagentType?: string;
      prompt?: string;
      description?: string;
      skipTranscript: boolean;
      backgrounded?: boolean;
    }
  | { subtype: "task_updated"; taskId: string; status?: string; backgrounded?: boolean }
  | { subtype: "task_notification"; taskId: string; toolId?: string; status?: string };

export type SubagentInput =
  | {
      type: "message";
      kind: string;
      /** The subagent tool call a sidechain frame belongs to. */
      parent?: string;
      system?: TaskMessage;
      blocks?: Block[];
    }
  | { type: "cancel_foreground" | "fail_running" | "reset" | "clear" | "finish_all" }
  | { type: "restore"; subagents: { taskId: string; id: string }[] };

type HistoryEntry =
  | { type: "user_message" | "assistant_message" | "reasoning"; text: string }
  | { type: "tool_call"; callId: string; status: string }
  | { type: string };

export type SubagentDecision =
  | {
      kind: "declared";
      id: string;
      title?: string;
      description?: string;
      toolCallId?: string;
      parentSubagentId?: string;
    }
  | { kind: "status"; id: string; status: string }
  | { kind: "timeline"; id: string; item: HistoryEntry }
  | { kind: "delivery"; taskId: string; owner: string | null };

export interface SubagentFrame {
  inputs: SubagentInput[];
  expected: SubagentDecision[];
}

const TOOL_BLOCKS = new Set(["tool_use", "mcp_tool_use", "server_tool_use"]);

function trimmed(value: unknown): string | undefined {
  return typeof value === "string" && value.trim().length > 0 ? value.trim() : undefined;
}

function record(value: unknown): Record<string, unknown> | undefined {
  return value && typeof value === "object" ? (value as Record<string, unknown>) : undefined;
}

/** As the session reads it: a long main-thread call's liveness tick is not a sidechain frame. */
function sidechainParent(message: SDKMessage): string | undefined {
  if (message.type === "tool_progress" && (message as { heartbeat?: unknown }).heartbeat === true)
    return undefined;
  const parent = (message as { parent_tool_use_id?: unknown }).parent_tool_use_id;
  return typeof parent === "string" && parent.length > 0 ? parent : undefined;
}

function streamStart(message: Extract<SDKMessage, { type: "stream_event" }>): Block[] {
  const event = message.event as unknown as Record<string, unknown>;
  const block = record(event.content_block);
  if (
    event.type !== "content_block_start" ||
    !block ||
    !TOOL_BLOCKS.has(String(block.type)) ||
    typeof block.name !== "string"
  )
    return [];
  const input = record(block.input);
  return [
    {
      t: "start",
      ...(trimmed(block.id) ? { id: trimmed(block.id) } : {}),
      name: block.name,
      input: Boolean(input && Object.keys(input).length > 0),
      index: typeof event.index === "number" ? event.index : 0,
    },
  ];
}

function progress(message: SDKMessage): Block {
  const m = message as unknown as Record<string, unknown>;
  return {
    t: "progress",
    ...(trimmed(m.tool_use_id) ? { id: trimmed(m.tool_use_id) } : {}),
    ...(trimmed(m.tool_name) ? { name: trimmed(m.tool_name) } : {}),
  };
}

/** The main thread reads only Claude's own result blocks, to end a child's frames. */
function result(
  block: Record<string, unknown>,
  kind: string,
  sidechain: boolean,
): Block | undefined {
  let callId: string | undefined;
  if (sidechain) callId = trimmed(block.tool_use_id);
  else if (kind === "tool_result" && typeof block.tool_use_id === "string")
    callId = block.tool_use_id;
  else return undefined;
  return {
    t: "result",
    kind,
    ...(callId ? { callId } : {}),
    ...(trimmed(block.tool_name) ? { toolName: trimmed(block.tool_name) } : {}),
    error: Boolean(block.is_error),
  };
}

export class ClaudeSubagentRecorder {
  private readonly labels = new Map<string, string>();
  private pending: SubagentFrame | undefined;

  constructor(private readonly publish: (frame: SubagentFrame) => void) {}

  private label(value: string): string {
    const key = createHash("sha256").update(value).digest("hex");
    let id = this.labels.get(key);
    if (!id) {
      id = "s" + (this.labels.size + 1);
      this.labels.set(key, id);
    }
    return id;
  }

  private text(value: unknown): string | undefined {
    const text = trimmed(value);
    return text === undefined ? undefined : this.label(text);
  }

  private frame(): SubagentFrame {
    this.pending ??= { inputs: [], expected: [] };
    return this.pending;
  }

  /** Sends the decisions recorded so far. The session's next message starts a new frame. */
  flush(): void {
    const frame = this.pending;
    this.pending = undefined;
    if (frame?.inputs.length) this.publish(frame);
  }

  /** Called with every SDK message, before the session routes it. */
  message(message: SDKMessage): void {
    const input = this.project(message);
    if (!input) return;
    this.flush();
    this.frame().inputs.push(input);
  }

  lifecycle(input: SubagentInput): void {
    this.frame().inputs.push(input);
  }

  reset(): void {
    this.lifecycle({ type: "reset" });
    this.flush();
    this.labels.clear();
  }

  restore(subagents: Iterable<ClaudeRestoredSubagent>): void {
    this.lifecycle({
      type: "restore",
      subagents: [...subagents].map(({ taskId, id }) => ({ taskId, id })),
    });
  }

  decide(observations: readonly SubagentObservation[], skipTimeline = false): void {
    for (const observation of observations) {
      switch (observation.kind) {
        case "declared":
          this.frame().expected.push({
            kind: "declared",
            id: observation.id,
            ...(observation.title !== undefined
              ? {
                  title:
                    observation.title === "Workflow" ? "Workflow" : this.label(observation.title),
                }
              : {}),
            ...(observation.description !== undefined
              ? { description: this.label(observation.description) }
              : {}),
            ...(observation.toolCallId !== undefined ? { toolCallId: observation.toolCallId } : {}),
            ...(observation.parentSubagentId !== undefined
              ? { parentSubagentId: observation.parentSubagentId }
              : {}),
          });
          break;
        case "status":
          this.frame().expected.push({
            kind: "status",
            id: observation.id,
            status: observation.status,
          });
          break;
        case "timeline":
          if (!skipTimeline) this.history(observation.id, observation.item);
          break;
        case "subtitle":
          // Model, effort and usage presentation stays out of the comparison.
          break;
      }
    }
  }

  history(id: string, item: AgentTimelineItem): void {
    let entry: HistoryEntry;
    if (
      item.type === "user_message" ||
      item.type === "assistant_message" ||
      item.type === "reasoning"
    ) {
      entry = { type: item.type, text: this.label(item.text) };
    } else if (item.type === "tool_call") {
      entry = { type: "tool_call", callId: item.callId, status: item.status };
    } else {
      entry = { type: item.type };
    }
    this.frame().expected.push({ kind: "timeline", id, item: entry });
  }

  delivery(taskId: string, owner: string | undefined): void {
    this.frame().expected.push({ kind: "delivery", taskId, owner: owner ?? null });
  }

  private project(message: SDKMessage): SubagentInput | undefined {
    // The session skips the replayed echo of a prompt it sent.
    const raw = message as unknown as Record<string, unknown>;
    if (message.type === "user" && raw.isReplay && record(raw.origin)?.kind !== "plugin") return;
    const parent = sidechainParent(message);
    const system = parent ? undefined : this.system(message);
    const blocks = this.blocks(message, parent !== undefined);
    if (!parent && !system && !blocks.length) return;
    return {
      type: "message",
      kind: message.type,
      ...(parent ? { parent } : {}),
      ...(system ? { system } : {}),
      ...(blocks.length ? { blocks } : {}),
    };
  }

  private system(message: SDKMessage): TaskMessage | undefined {
    if (message.type !== "system") return;
    const m = message as unknown as Record<string, unknown>;
    const taskId = m.task_id as string;
    switch (m.subtype) {
      case "task_started":
        return {
          subtype: "task_started",
          taskId,
          ...(trimmed(m.tool_use_id) ? { toolId: trimmed(m.tool_use_id) } : {}),
          ...(m.task_type ? { taskType: String(m.task_type) } : {}),
          ...(trimmed(m.subagent_type) ? { subagentType: this.text(m.subagent_type) } : {}),
          ...(trimmed(m.prompt) ? { prompt: this.text(m.prompt) } : {}),
          ...(trimmed(m.description) ? { description: this.text(m.description) } : {}),
          skipTranscript: m.skip_transcript === true,
          ...(typeof m.is_backgrounded === "boolean" ? { backgrounded: m.is_backgrounded } : {}),
        };
      case "task_updated": {
        const patch = record(m.patch);
        return {
          subtype: "task_updated",
          taskId,
          ...(typeof patch?.status === "string" ? { status: patch.status } : {}),
          ...(typeof patch?.is_backgrounded === "boolean"
            ? { backgrounded: patch.is_backgrounded }
            : {}),
        };
      }
      case "task_notification":
        return {
          subtype: "task_notification",
          taskId,
          ...(typeof m.tool_use_id === "string" ? { toolId: m.tool_use_id } : {}),
          ...(typeof m.status === "string" ? { status: m.status } : {}),
        };
    }
  }

  private blocks(message: SDKMessage, sidechain: boolean): Block[] {
    if (message.type === "stream_event") return sidechain ? streamStart(message) : [];
    if (message.type === "tool_progress") return sidechain ? [progress(message)] : [];
    const content = record(record(message)?.message)?.content;
    if (!Array.isArray(content)) return [];
    const blocks: Block[] = [];
    for (const value of content) {
      const block = record(value);
      if (!block || typeof block.type !== "string") continue;
      const projected = block.type.endsWith("tool_result")
        ? result(block, block.type, sidechain)
        : message.type === "assistant" && this.content(block, block.type, sidechain);
      if (projected) blocks.push(projected);
    }
    return blocks;
  }

  /** An assistant content block other than a tool result. */
  private content(
    block: Record<string, unknown>,
    type: string,
    sidechain: boolean,
  ): Block | undefined {
    if (TOOL_BLOCKS.has(type) && typeof block.name === "string") {
      const named = this.text(record(block.input)?.name);
      // The main thread's tool input names the subagent it launches.
      if (!sidechain)
        return named && typeof block.id === "string"
          ? { t: "tool", kind: type, id: block.id, name: "", input: true, named }
          : undefined;
      const handback = readClaudeSubagentHandback(block as { type: string });
      return {
        t: "tool",
        kind: type,
        ...(trimmed(block.id) ? { id: trimmed(block.id) } : {}),
        name: block.name,
        input: block.input !== undefined && block.input !== null,
        ...(handback
          ? { handback: { report: handback.report === null ? null : this.label(handback.report) } }
          : {}),
      };
    }
    if (!sidechain || (type !== "text" && type !== "thinking")) return undefined;
    const text = this.text(type === "text" ? block.text : block.thinking);
    return { t: type, ...(text ? { text } : {}) };
  }

  source(input: ClaudeTaskProtocolSourceInput): ClaudeTaskProtocolSource {
    return new RecordedTaskProtocolSource(input, this);
  }

  tracker(input: TrackerInput): ClaudeSidechainTracker {
    return new RecordedSidechainTracker(input, this);
  }
}

class RecordedTaskProtocolSource extends ClaudeTaskProtocolSource {
  constructor(
    input: ClaudeTaskProtocolSourceInput,
    private readonly recorder: ClaudeSubagentRecorder,
  ) {
    super(input);
  }

  override observe(message: SDKMessage) {
    const observations = super.observe(message);
    const notification =
      message.type === "system" && message.subtype === "task_notification" ? message : undefined;
    // A workflow's result is read from its output file, which Rust does not open.
    this.recorder.decide(observations, notification !== undefined);
    if (notification) {
      this.recorder.delivery(
        notification.task_id,
        this.resolveTaskOwner(notification.task_id, notification.tool_use_id),
      );
    }
    return observations;
  }

  override cancelRunningForegroundTasks() {
    this.recorder.lifecycle({ type: "cancel_foreground" });
    const observations = super.cancelRunningForegroundTasks();
    this.recorder.decide(observations);
    return observations;
  }

  override failRunningTasks() {
    this.recorder.lifecycle({ type: "fail_running" });
    const observations = super.failRunningTasks();
    this.recorder.decide(observations);
    return observations;
  }

  override restore(subagents: Iterable<ClaudeRestoredSubagent>) {
    const list = [...subagents];
    this.recorder.restore(list);
    super.restore(list);
  }

  override reset() {
    super.reset();
    // The base constructor does not reset, so the recorder is always set here.
    this.recorder.reset();
  }
}

class RecordedSidechainTracker extends ClaudeSidechainTracker {
  constructor(
    input: TrackerInput,
    private readonly recorder: ClaudeSubagentRecorder,
  ) {
    super(input);
  }

  override handleMessage(message: SDKMessage, parentToolUseId: string): AgentStreamEvent[] {
    const events = super.handleMessage(message, parentToolUseId);
    for (const event of events) {
      if (event.type === "provider_subagent" && event.event.type === "timeline")
        this.recorder.history(event.event.id, event.event.item);
    }
    return events;
  }

  override finishAll(status: "completed" | "failed" | "canceled"): AgentStreamEvent[] {
    this.recorder.lifecycle({ type: "finish_all" });
    return super.finishAll(status);
  }

  override clear(): void {
    this.recorder.lifecycle({ type: "clear" });
    super.clear();
  }
}
