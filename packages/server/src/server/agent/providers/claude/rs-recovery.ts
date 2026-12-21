// Records the Claude worker's turn and session recovery decisions for the Rust daemon, which
// recomputes each from `input` and compares with `expected`. TypeScript stays in charge. Session,
// turn and child ids, models and prompt hashes become equality-preserving labels.
import { createHash } from "node:crypto";

type Receipt = { session: string; appendHash: string } | { session: string; detached: true };
type TurnEnd = "completed" | "failed" | "canceled";
type ExitOutcome = "ignored" | "clean" | "pump" | "failed";

interface TurnState {
  active: string | null;
  autonomous: boolean;
  cancelled: boolean;
  failure: boolean;
}

export type RecoveryTransition =
  | {
      input: { type: "open"; resuming: boolean; requested: string; storedModel: string | null };
      expected: { session: string | null; model: string | null };
    }
  | {
      input: {
        type: "launch";
        binding: "fresh" | "resume" | "none";
        session: string | null;
        receipt: Receipt | null;
        appendHash: string;
      };
      expected: { keepRecord: boolean; receipt: Receipt | null; unbound: boolean };
    }
  | {
      input: {
        type: "child";
        replay: boolean;
        child: string;
        remove: boolean;
        status: string | null;
      };
      expected: { applied: boolean; listed: string[] };
    }
  | { input: { type: "prompt_start" }; expected: TurnState }
  | { input: { type: "turn_start"; turn: string | null }; expected: TurnState }
  | {
      input: { type: "turn_end"; event: TurnEnd; turn: string | null; code: boolean };
      expected: TurnState & { applied: boolean; state: "completed" | "failed" | "stopped" | null };
    }
  | {
      input: {
        type: "prompt_end";
        outcome: "returned" | "threw";
        canceled: boolean;
        error: boolean;
      };
      expected: { stopReason: "cancelled" | "end_turn" | null; errorKind: boolean };
    }
  | {
      input: {
        type: "exit";
        current: boolean;
        clean: boolean;
        safe: boolean;
        notificationTurn: boolean;
        runningTasks: boolean;
        turnActive: boolean;
      };
      expected: { outcome: ExitOutcome };
    };

/** What the Claude session reports to the recorder. */
export interface ClaudeRecoveryObserver {
  launch(
    binding: { resume?: string; sessionId?: string },
    receipt:
      | { sessionId: string; appendHash: string }
      | { sessionId: string; detached: true }
      | null,
    appendHash: string,
    plan: {
      keepRecord: boolean;
      receipt:
        | { sessionId: string; appendHash: string }
        | { sessionId: string; detached: true }
        | null;
      unboundAppendHash: string | null;
    },
  ): void;
  exit(
    facts: Omit<Extract<RecoveryTransition["input"], { type: "exit" }>, "type">,
    outcome: ExitOutcome,
  ): void;
}

function bindingKind(binding: { resume?: string; sessionId?: string }) {
  if (binding.sessionId) return "fresh";
  return binding.resume ? "resume" : "none";
}

export class RecordedClaudeRecovery implements ClaudeRecoveryObserver {
  private readonly labels = new Map<string, string>();
  // Frames from opening a session reach Rust in the open response, before its session is live.
  private opening: RecoveryTransition[] | null = [];

  constructor(private readonly publish: (transition: RecoveryTransition) => void) {}

  label(value: string): string;
  label(value: string | null | undefined): string | null;
  label(value: string | null | undefined) {
    if (typeof value !== "string") return null;
    const key = createHash("sha256").update(value).digest("hex");
    let id = this.labels.get(key);
    if (!id) {
      id = "r" + (this.labels.size + 1);
      this.labels.set(key, id);
    }
    return id;
  }

  record(transition: RecoveryTransition) {
    if (this.opening) this.opening.push(transition);
    else this.publish(transition);
  }

  /** The frames recorded while the session opened. Later frames publish as they happen. */
  opened(): RecoveryTransition[] {
    const frames = this.opening ?? [];
    this.opening = null;
    return frames;
  }

  private receipt(
    receipt:
      | { sessionId: string; appendHash: string }
      | { sessionId: string; detached: true }
      | null,
  ): Receipt | null {
    if (!receipt) return null;
    const session = this.label(receipt.sessionId);
    return "appendHash" in receipt
      ? { session, appendHash: this.label(receipt.appendHash) }
      : { session, detached: true };
  }

  launch: ClaudeRecoveryObserver["launch"] = (binding, receipt, appendHash, plan) => {
    this.record({
      input: {
        type: "launch",
        binding: bindingKind(binding),
        session: this.label(binding.sessionId ?? binding.resume ?? null),
        receipt: this.receipt(receipt),
        appendHash: this.label(appendHash),
      },
      expected: {
        keepRecord: plan.keepRecord,
        receipt: this.receipt(plan.receipt),
        unbound: plan.unboundAppendHash !== null,
      },
    });
  };

  exit: ClaudeRecoveryObserver["exit"] = (facts, outcome) => {
    this.record({ input: { type: "exit", ...facts }, expected: { outcome } });
  };
}
