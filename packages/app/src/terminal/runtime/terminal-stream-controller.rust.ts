// Rust builds: a terminal's output straight from the daemon's `terminal.output` topic, replacing the
// adapter's `observeTerminal` emulation. The topic's seq is a byte offset into the terminal's output,
// so a stream that comes back (a reconnect, a daemon restart with the pty-holder keeping the shell,
// a pane that re-attaches) resumes from the last byte the emulator holds instead of replaying.
//
// The byte offset lives in the pane's `cursor`, which belongs to the emulator, not to this controller:
// the pane disposes the controller whenever the connection drops, and the next one resumes from it.
// Bytes go to the emulator as they arrive; nothing here buffers or coalesces them, so the latency and
// backpressure rules in docs/terminal-performance.md stay with the daemon and the emulator.

import type { TerminalReplayEvent } from "@getpaseo/client";
import type { TerminalReplayCommitResult } from "@/components/terminal-emulator-contract";
import { i18n } from "@/i18n/i18next";
import { sendHostTerminalInput } from "@/terminal/commands";
import { getTopicSource, type TopicHandle } from "@/subscriptions/source";
import type {
  TerminalStreamControllerOptions,
  TerminalStreamCursor,
} from "./terminal-stream-controller";

export type {
  TerminalStreamControllerClient,
  TerminalStreamControllerOptions,
  TerminalStreamControllerSize,
  TerminalStreamControllerStatus,
  TerminalStreamCursor,
} from "./terminal-stream-controller";

interface TerminalOutputSnapshot {
  cols?: number;
  rows?: number;
  replay?: string;
}

function isNotFound(error: unknown): boolean {
  return (
    typeof error === "object" &&
    error !== null &&
    "code" in error &&
    (error as { code?: unknown }).code === "not_found"
  );
}

export class TerminalStreamController {
  private handle: TopicHandle | null = null;
  private terminalId: string | null = null;
  private disposed = false;
  /** Used when the pane passes no cursor: the offset then lasts as long as this controller. */
  private readonly ownCursor: TerminalStreamCursor = { offset: null };

  constructor(private readonly options: TerminalStreamControllerOptions) {}

  private cursor(): TerminalStreamCursor {
    return this.options.getCursor?.() ?? this.ownCursor;
  }

  private close(): void {
    this.handle?.close();
    this.handle = null;
  }

  setTerminal(input: { terminalId: string | null }): void {
    if (this.disposed || input.terminalId === this.terminalId) {
      return;
    }
    const terminalId = input.terminalId;
    this.terminalId = terminalId;
    this.close();
    if (!terminalId) {
      this.options.onStatusChange?.({ status: "idle" });
      return;
    }
    this.options.onStatusChange?.({ status: "attaching", terminalId });
    const source = getTopicSource(this.options.client);
    if (!source) {
      this.failAttach(terminalId, new Error("This host has no terminal stream"));
      return;
    }
    const cursor = this.cursor();
    let attaching = true;
    const attached = () => {
      if (!attaching) return;
      attaching = false;
      this.options.onStatusChange?.({ status: "attached", terminalId });
    };
    const current = () => !this.disposed && this.terminalId === terminalId;
    try {
      const restore = this.options.getRestoreOptions?.();
      const preferredSize = restore?.size ?? this.options.getPreferredSize();
      if (preferredSize) {
        sendHostTerminalInput(this.options.client, terminalId, {
          type: "resize",
          ...preferredSize,
          intent: "claim",
        });
      }
      const handle = source.subscribe(
        "terminal.output",
        { id: terminalId },
        {
          snapshot: (value, info) => {
            if (!current()) return;
            // Resumed: the daemon still had every byte after the cursor, and they follow as binary.
            if (!info.resumed) {
              const snapshot = (value ?? {}) as TerminalOutputSnapshot;
              this.replay(terminalId, { type: "begin", rows: snapshot.rows, cols: snapshot.cols });
              if (snapshot.replay) {
                this.replay(terminalId, {
                  type: "data",
                  data: new TextEncoder().encode(snapshot.replay),
                });
              }
              const committed = this.replay(terminalId, { type: "end" });
              cursor.offset = info.seq ?? null;
              // Attached once the emulator shows the replay. One it discarded leaves this pending,
              // like `terminal-stream-controller.ts`.
              void committed?.then(
                (result) => {
                  if (result === "committed" && current() && this.handle === handle) attached();
                  return result;
                },
                () => {},
              );
              if (!this.options.onReplay) attached();
              return;
            }
            attached();
          },
          delta: () => {},
          binary: (payload) => {
            if (!current()) return;
            if (cursor.offset !== null) cursor.offset += payload.length;
            if (payload.length > 0) this.options.onOutput({ terminalId, data: payload });
          },
          closed: (error) => {
            if (!current()) return;
            this.handle = null;
            if (isNotFound(error)) this.handleTerminalExit({ terminalId });
            else this.failAttach(terminalId, error);
          },
        },
        cursor.offset !== null ? { from: cursor.offset } : undefined,
      );
      this.handle = handle;
    } catch (error) {
      this.failAttach(terminalId, error);
    }
  }

  private replay(
    terminalId: string,
    replay: TerminalReplayEvent,
  ): Promise<TerminalReplayCommitResult> | void {
    return this.options.onReplay?.({ terminalId, replay });
  }

  private failAttach(terminalId: string, error: unknown): void {
    this.terminalId = null;
    // The emulator keeps its output, so the cursor stays for the next attach.
    this.close();
    this.options.onStatusChange?.({
      status: "failed",
      terminalId,
      error:
        error instanceof Error ? error.message : i18n.t("workspace.terminal.unableToSubscribe"),
    });
  }

  handleTerminalExit(input: { terminalId: string }): void {
    if (this.disposed || input.terminalId !== this.terminalId) {
      return;
    }
    // The pane clears the emulator on exit, so nothing is left to resume.
    this.cursor().offset = null;
    this.options.onExit?.(input.terminalId);
    this.terminalId = null;
    this.close();
    this.options.onStatusChange?.({ status: "exited", terminalId: input.terminalId });
  }

  dispose(): void {
    if (this.disposed) {
      return;
    }
    this.disposed = true;
    this.terminalId = null;
    this.close();
    this.options.onStatusChange?.({ status: "idle" });
  }
}
