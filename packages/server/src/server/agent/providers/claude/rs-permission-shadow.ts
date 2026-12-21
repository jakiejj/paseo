// Records each permission decision for the Rust daemon, which recomputes it from these frames
// and counts how it compared with `expected`. TypeScript stays authoritative. A frame carries
// the values the decision reads; strings longer than LONG (a file the agent writes, say) are
// replaced by a digest, the same way everywhere in the frame, so pass-through still compares.
import { createHash } from "node:crypto";
import type { CanUseTool, PermissionResult } from "@anthropic-ai/claude-agent-sdk";
import type { AgentPermissionRequest, AgentPermissionResponse } from "../../agent-sdk-types.js";

type SdkOptions = Parameters<CanUseTool>[2];

/** What the Claude session decided from one SDK ask. */
export interface PermissionAsk {
  mode: string | null;
  planResumeMode: string | null;
  toolName: string;
  input: Record<string, unknown>;
  options: SdkOptions;
  mcpServerNames: string[];
}

export type PermissionOutcome = { result: PermissionResult; mode?: string } | { error: string };

/** The Claude session's side: each ask, and each answer it turned into the SDK's result. */
export interface ClaudePermissionObserver {
  /** `request` is null when bypass approved the ask without a prompt. */
  asked(ask: PermissionAsk, request: AgentPermissionRequest | null): void;
  responded(requestId: string, planResumeMode: string | null, outcome: PermissionOutcome): void;
}

interface Frame {
  input: Record<string, unknown>;
  expected: Record<string, unknown>;
}

const LONG = 16_384;

// Digest long strings everywhere but `command`, which the session grant reads.
function compact(value: unknown, key?: string): unknown {
  if (typeof value === "string") {
    if (value.length <= LONG || key === "command") return value;
    return "sha256:" + createHash("sha256").update(value).digest("hex");
  }
  if (Array.isArray(value)) return value.map((item) => compact(item));
  if (value && typeof value === "object") {
    return Object.fromEntries(
      Object.entries(value)
        .filter(([, v]) => v !== undefined)
        .map(([k, v]) => [k, compact(v, k)]),
    );
  }
  return value;
}

const OPTION_FIELDS = [
  "toolUseID",
  "suggestions",
  "decisionReason",
  "decisionReasonType",
  "decisionReasonCode",
  "matchedAskRule",
  "requiresUserInteraction",
  "suppressAlwaysAllowRule",
] as const;

function options(sdk: SdkOptions) {
  const out: Record<string, unknown> = {};
  const source = sdk as Record<string, unknown>;
  for (const field of OPTION_FIELDS) {
    if (source[field] !== undefined) out[field] = source[field];
  }
  if (sdk.mcpServer) out.mcpServer = sdk.mcpServer.name;
  return out;
}

export class RecordedClaudePermissions implements ClaudePermissionObserver {
  private readonly asks = new Map<string, Record<string, unknown>>();
  private readonly answers = new Map<string, { result: unknown; response: unknown }>();
  /** Commands the session granted for itself ("Allow this command for this session"). */
  private readonly granted = new Set<string>();

  constructor(private readonly publish: (frame: Frame) => void) {}

  private retained(ask: PermissionAsk) {
    return (
      ask.toolName === "Bash" &&
      typeof ask.input.command === "string" &&
      this.granted.has(ask.input.command)
    );
  }

  asked(ask: PermissionAsk, request: AgentPermissionRequest | null) {
    const input = {
      type: "ask",
      mode: ask.mode,
      planResumeMode: ask.planResumeMode,
      toolName: ask.toolName,
      input: ask.input,
      options: options(ask.options),
      mcpServerNames: ask.mcpServerNames,
    };
    const retained = this.retained(ask);
    if (!request) {
      this.emit({ input, expected: { bypass: true, retained } });
      return;
    }
    // The prompt follows from the worker in the same tick.
    const { detail: _detail, ...shown } = request;
    this.asks.set(request.id, { input: { ...input, id: request.id }, request: shown, retained });
  }

  /** The worker's ACP request for an ask, or null when it could not show one. */
  prompted(id: string, prompt: { method: string; params: Record<string, unknown> } | null) {
    const ask = this.asks.get(id);
    if (!ask) return;
    this.asks.delete(id);
    const { sessionId: _sessionId, ...params } = prompt?.params ?? {};
    this.emit({
      input: ask.input as Record<string, unknown>,
      expected: {
        bypass: false,
        retained: ask.retained,
        request: ask.request,
        prompt: prompt ? { method: prompt.method, params } : null,
      },
    });
  }

  /** The user's ACP reply and the worker's response from it. */
  answering(id: string, result: unknown, response: AgentPermissionResponse) {
    this.answers.set(id, { result, response });
  }

  responded(requestId: string, planResumeMode: string | null, outcome: PermissionOutcome) {
    const answer = this.answers.get(requestId);
    this.answers.delete(requestId);
    if ("result" in outcome && outcome.result.behavior === "allow") {
      for (const update of outcome.result.updatedPermissions ?? []) {
        if (
          update.type !== "addRules" ||
          update.behavior !== "allow" ||
          update.destination !== "session"
        )
          continue;
        for (const rule of update.rules) {
          if (rule.toolName === "Bash" && rule.ruleContent) this.granted.add(rule.ruleContent);
        }
      }
    }
    this.emit({
      input: {
        type: "answer",
        id: requestId,
        planResumeMode,
        ...(answer ? { result: answer.result } : {}),
      },
      expected: {
        response: answer?.response ?? { behavior: "deny" },
        outcome,
      },
    });
  }

  private emit(frame: Frame) {
    this.publish(compact(frame) as Frame);
  }
}
