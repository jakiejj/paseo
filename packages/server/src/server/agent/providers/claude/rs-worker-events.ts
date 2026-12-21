import type { AgentBackgroundWorkInput } from "../../background-work/index.js";
import type {
  AgentUsage,
  AgentStreamEvent,
  AgentTimelineItem,
  ToolCallDetail,
} from "../../agent-sdk-types.js";
import type {
  ProviderSubagentInputEvent,
  ProviderSubagentStatus,
} from "../../provider-subagents/store.js";
import type { RecordedClaudeRecovery } from "./rs-recovery.js";

interface WorkerTask {
  id: string;
  kind: "shell" | "monitor" | "other";
  description?: string;
  command?: string;
  startedAt: number;
  canStop: boolean;
  /** The task's label in paseo_claude_runtime_safety frames. */
  safetyId?: string;
}

interface WorkerChild {
  id: string;
  parent_subagent_id: string | null;
  tool_call_id: string | null;
  title: string | null;
  description: string | null;
  subtitle: string | null;
  status: ProviderSubagentStatus;
  created_at: number;
  updated_at: number;
}

export interface WorkerInventory {
  sessionUpdate: "paseo_background_tasks";
  tasks: WorkerTask[];
  subagents: WorkerChild[];
  canStopRuntime: boolean;
  /** canStopRuntime without the background-work veto, for a daemon that decides that itself. */
  idle: boolean;
  /** Set by a safety probe, so `idle` reflects the session; a hold until the next probe is not. */
  probed: boolean;
}

type Notify = (method: string, params: Record<string, unknown>) => void;

// The provider has already interpreted each tool. Preserve its structured fields instead
// of asking the receiving side to identify commands or background jobs in display text.
function toolFields(detail: ToolCallDetail) {
  switch (detail.type) {
    case "shell":
      return {
        kind: "execute",
        rawInput: { command: detail.command, cwd: detail.cwd },
        rawOutput: { output: detail.output, exitCode: detail.exitCode },
      };
    case "read":
      return {
        kind: "read",
        rawInput: { filePath: detail.filePath, offset: detail.offset, limit: detail.limit },
        rawOutput: { content: detail.content },
      };
    case "edit":
    case "write":
      return { kind: "edit", rawInput: detail };
    case "search":
      return {
        kind: "search",
        rawInput: { query: detail.query },
        rawOutput: {
          content: detail.content,
          toolName: detail.toolName,
          results: detail.webResults,
          annotations: detail.annotations,
        },
      };
    case "fetch":
      return {
        kind: "fetch",
        rawInput: { url: detail.url, prompt: detail.prompt },
        rawOutput: { result: detail.result },
      };
    case "plan":
      return { kind: "other", rawInput: { plan: detail.text } };
    case "sub_agent":
      return {
        kind: "other",
        rawInput: { subagent_type: detail.subAgentType, description: detail.description },
      };
    case "unknown":
      return { kind: "other", rawInput: detail.input, rawOutput: detail.output };
    case "plain_text":
      return { kind: "other", rawOutput: detail.text };
    case "worktree_setup":
      return { kind: "other", rawOutput: detail.log };
  }
}

const TURN_END_STATE = {
  turn_completed: "completed",
  turn_failed: "failed",
  turn_canceled: "stopped",
} as const;
const TOOL_STATUS = {
  running: "in_progress",
  completed: "completed",
  failed: "failed",
  canceled: "failed",
} as const;

export class ClaudeWorkerEvents {
  private readonly children = new Map<string, WorkerChild>();
  private readonly historicalChildren = new Set<string>();
  private tasks = new Map<string, WorkerTask>();
  private readonly canceledCalls = new Set<string>();
  private readonly openCalls = new Set<string>();
  private foreground = false;
  private turnId?: string;
  private promptCancelled = false;
  private autonomousId: string | undefined;
  private turnSequence = 0;
  private canStopRuntime: boolean | undefined;
  private idle: boolean | undefined;
  private probed = false;

  constructor(
    private readonly sessionId: string,
    private readonly notify: Notify,
    private readonly safetyId?: (item: AgentBackgroundWorkInput) => string,
    private readonly recovery?: RecordedClaudeRecovery,
  ) {}

  /** How the last turn terminal applied, for the RS recovery comparison. */
  lastTurnEnd: { applied: boolean; state: "completed" | "failed" | "stopped" | null } = {
    applied: false,
    state: null,
  };

  get autonomous(): boolean {
    return Boolean(this.autonomousId);
  }

  setForeground(foreground: boolean): void {
    this.foreground = foreground;
    if (foreground) this.promptCancelled = false;
  }

  get activeTurnId(): string | undefined {
    return this.turnId;
  }

  get cancelled(): boolean {
    return this.promptCancelled;
  }

  setCanStopRuntime(safe: boolean, idle = safe): void {
    // The worker probes after every event, including incremental text chunks.
    if (this.canStopRuntime === safe && this.idle === idle) return;
    this.canStopRuntime = safe;
    this.idle = idle;
    this.probed = true;
    this.publishInventory();
  }

  /** Hold the runtime until the next probe. */
  private hold(): void {
    this.canStopRuntime = false;
    this.idle = false;
    this.probed = false;
  }

  private update(update: object): void {
    this.notify("session/update", { sessionId: this.sessionId, update });
  }

  inventory(): WorkerInventory {
    const subagents = [...this.children.values()].filter(
      (child) => child.status !== "running" || !this.historicalChildren.has(child.id),
    );
    const idle =
      this.idle === true &&
      !this.autonomousId &&
      !subagents.some((child) => child.status === "running");
    return {
      sessionUpdate: "paseo_background_tasks",
      tasks: [...this.tasks.values()],
      subagents,
      canStopRuntime: idle && this.canStopRuntime === true && !this.tasks.size,
      idle,
      probed: this.probed,
    };
  }

  private publishInventory(): void {
    this.update(this.inventory());
  }

  private replay(event: AgentStreamEvent): void {
    // RS already saved the prompt on live sends. History needs both sides of the
    // conversation, but replayed task events cannot establish live ownership.
    if (event.type === "provider_subagent") {
      this.child(event.event, true);
    } else if (event.type === "timeline") {
      if (event.item.type === "user_message") {
        this.update({
          sessionUpdate: "user_message_chunk",
          content: { type: "text", text: event.item.text },
        });
      } else {
        this.timeline(event.item);
      }
    }
  }

  private replaceTasks(event: Extract<AgentStreamEvent, { type: "background_work" }>): void {
    const next = new Map<string, WorkerTask>();
    for (const item of event.items ?? []) {
      next.set(item.id, {
        id: item.id,
        kind: item.kind === "shell" || item.kind === "monitor" ? item.kind : "other",
        description: item.description ?? undefined,
        command: item.command,
        startedAt: this.tasks.get(item.id)?.startedAt ?? Date.now(),
        canStop: item.canStop === true,
        safetyId: this.safetyId?.(item),
      });
    }
    // A completion may already have queued another autonomous turn. The safety
    // probe after the SDK callback must confirm whether release is allowed.
    this.hold();
    this.tasks = next;
    this.publishInventory();
  }

  private publishUsage(usage: AgentUsage | undefined) {
    if (
      usage?.contextWindowUsedTokens !== undefined &&
      usage.contextWindowMaxTokens !== undefined
    ) {
      this.update({
        sessionUpdate: "usage_update",
        used: usage.contextWindowUsedTokens,
        size: usage.contextWindowMaxTokens,
        ...(usage.totalCostUsd !== undefined
          ? { cost: { amount: usage.totalCostUsd, currency: "USD" } }
          : {}),
      });
    }
  }

  observe(event: AgentStreamEvent, replay = false): void {
    if (replay) return this.replay(event);
    if (event.type === "usage_updated") this.publishUsage(event.usage);
    if (event.type === "session_metrics_updated") {
      this.update({ sessionUpdate: "paseo_session_metrics", metrics: event.metrics });
    }
    switch (event.type) {
      case "background_work":
        this.replaceTasks(event);
        break;
      case "provider_subagent":
        this.child(event.event, false);
        break;
      case "timeline":
        this.timeline(event.item);
        break;
      case "mode_changed":
        if (event.currentModeId)
          this.update({ sessionUpdate: "current_mode_update", currentModeId: event.currentModeId });
        break;
      case "turn_started":
        this.canceledCalls.clear();
        this.turnId = event.turnId;
        this.hold();
        if (!this.foreground && !this.autonomousId) {
          this.autonomousId = event.turnId ?? "autonomous-" + ++this.turnSequence;
          this.update({
            sessionUpdate: "async_task_spawned",
            asyncTaskId: this.autonomousId,
            name: "Claude is working",
            taskType: "turn",
            showInTranscript: false,
          });
        }
        break;
      case "turn_completed":
      case "turn_failed":
      case "turn_canceled":
        this.finishTurn(event);
        break;
    }
  }

  private finishTurn(
    event: Extract<AgentStreamEvent, { type: keyof typeof TURN_END_STATE }>,
  ): void {
    // Match AgentManager.applyActiveTurnTerminal before applying any side effects.
    if (event.turnId && this.turnId && event.turnId !== this.turnId) {
      this.lastTurnEnd = { applied: false, state: null };
      return;
    }
    this.lastTurnEnd = {
      applied: true,
      state: this.autonomousId ? TURN_END_STATE[event.type] : null,
    };
    this.turnId = undefined;
    if (event.type === "turn_canceled") this.promptCancelled = true;
    if (event.type === "turn_completed") this.publishUsage(event.usage);
    // Foreground prompts end through the RPC result. Send the complete inventory first
    // for both paths, before Rust is free to consider releasing the idle runtime.
    this.hold();
    this.publishInventory();
    if (this.autonomousId) {
      this.update({
        sessionUpdate: "async_task_state_update",
        asyncTaskId: this.autonomousId,
        state: TURN_END_STATE[event.type],
      });
      this.autonomousId = undefined;
    }
    this.openCalls.clear();
  }

  private child(event: ProviderSubagentInputEvent, replay: boolean): void {
    // Child timeline rows belong only to the child's panel.
    if (event.type === "timeline") return;
    const applied = !(
      replay &&
      this.children.has(event.id) &&
      !this.historicalChildren.has(event.id)
    );
    if (applied) this.applyChild(event, replay);
    const recovery = this.recovery;
    if (!recovery) return;
    recovery.record({
      input: {
        type: "child",
        replay,
        child: recovery.label(event.id),
        remove: event.type === "remove",
        status: event.type === "upsert" ? (event.status ?? null) : null,
      },
      expected: {
        applied,
        listed: this.inventory().subagents.map((child) => recovery.label(child.id)),
      },
    });
  }

  private applyChild(
    event: Exclude<ProviderSubagentInputEvent, { type: "timeline" }>,
    replay: boolean,
  ): void {
    if (event.type === "remove") {
      this.children.delete(event.id);
      this.historicalChildren.delete(event.id);
    } else {
      if (replay) this.historicalChildren.add(event.id);
      else this.historicalChildren.delete(event.id);
      const previous = this.children.get(event.id);
      const parsed = event.timestamp ? Date.parse(event.timestamp) : NaN;
      const timestamp = Number.isFinite(parsed) ? parsed : Date.now();
      // Match ProviderSubagentStore.apply: an omitted field is sticky, an explicit null clears it.
      const sticky = (value: string | null | undefined, prior: string | null | undefined) =>
        value === undefined ? (prior ?? null) : value;
      this.children.set(event.id, {
        id: event.id,
        title: sticky(event.title, previous?.title),
        description: sticky(event.description, previous?.description),
        subtitle: sticky(event.subtitle, previous?.subtitle),
        parent_subagent_id: sticky(event.parentSubagentId, previous?.parent_subagent_id),
        tool_call_id: sticky(event.toolCallId, previous?.tool_call_id),
        status: event.status ?? previous?.status ?? "running",
        created_at: previous?.created_at ?? timestamp,
        updated_at: timestamp,
      });
    }
    if (!replay) {
      this.hold();
      this.publishInventory();
    }
  }

  private timeline(item: AgentTimelineItem): void {
    switch (item.type) {
      // RS saved the prompts it sent (the echo carries the worker's clientMessageId).
      // Others, such as a Claude Code plugin's prompt, reach the timeline only here.
      case "user_message":
        if (item.clientMessageId) return;
        this.update({
          sessionUpdate: "user_message_chunk",
          content: { type: "text", text: item.text },
        });
        break;
      case "assistant_message":
      case "reasoning":
        this.update({
          sessionUpdate: item.type === "reasoning" ? "agent_thought_chunk" : "agent_message_chunk",
          content: { type: "text", text: item.text },
        });
        break;
      case "todo":
        this.update({
          sessionUpdate: "plan",
          entries: item.items.map((task) => ({
            content: task.text,
            priority: "medium",
            status: task.status ?? (task.completed ? "completed" : "pending"),
          })),
        });
        break;
      case "tool_call": {
        // After canceling a pending approval the SDK can still deliver a denial.
        // RS has closed the turn and would append a second row for that call.
        if (this.canceledCalls.delete(item.callId) && item.status === "failed") return;
        if (item.status === "canceled") this.canceledCalls.add(item.callId);
        const running = item.status === "running";
        const failed = item.status === "failed" || item.status === "canceled";
        this.update({
          sessionUpdate: this.openCalls.has(item.callId) ? "tool_call_update" : "tool_call",
          toolCallId: item.callId,
          title: item.name,
          _meta: { claudeCode: { toolName: item.name } },
          status: TOOL_STATUS[item.status],
          ...toolFields(item.detail),
          ...(failed ? { rawOutput: item.error ?? "Canceled" } : {}),
        });
        if (running) this.openCalls.add(item.callId);
        else this.openCalls.delete(item.callId);
        break;
      }
    }
  }
}
