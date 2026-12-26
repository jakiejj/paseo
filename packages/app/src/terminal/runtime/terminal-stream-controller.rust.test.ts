import { Terminal } from "@xterm/headless";
import { describe, expect, it } from "vitest";
import type { TerminalReplayCommitResult } from "@/components/terminal-emulator-contract";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import {
  TerminalStreamController,
  type TerminalStreamControllerStatus,
  type TerminalStreamCursor,
} from "./terminal-stream-controller.rust";

interface OpenSub {
  params: unknown;
  handlers: TopicHandlers;
  from: number | undefined;
  closed: boolean;
}

const encode = (text: string) => new TextEncoder().encode(text);
const decode = (bytes: Uint8Array) => new TextDecoder().decode(bytes);

function setup(
  cursor: TerminalStreamCursor = { offset: null },
  emulator?: Terminal,
  commit: Promise<TerminalReplayCommitResult> = Promise.resolve("committed"),
) {
  const subs: OpenSub[] = [];
  const source: TopicSource = {
    subscribe(topic, params, handlers, options) {
      expect(topic).toBe("terminal.output");
      const sub: OpenSub = { params, handlers, from: options?.from, closed: false };
      subs.push(sub);
      return { close: () => (sub.closed = true) };
    },
    call: () => Promise.resolve(null),
  };
  const resizes: unknown[] = [];
  const client = {
    rustTopicSource: () => source,
    observeTerminal: () => {
      throw new Error("Rust builds read terminal.output directly");
    },
    sendTerminalInput: (terminalId: string, message: unknown) =>
      resizes.push({ terminalId, message }),
  };
  const output: string[] = [];
  const rawOutput: Uint8Array[] = [];
  const replay: string[] = [];
  const statuses: TerminalStreamControllerStatus[] = [];
  const exits: string[] = [];
  const controller = new TerminalStreamController({
    client: client as never,
    getPreferredSize: () => ({ rows: 24, cols: 80 }),
    onOutput: ({ data }) => {
      emulator?.write(data);
      output.push(decode(data));
      rawOutput.push(data.slice());
    },
    onReplay: ({ replay: event }) => {
      if (event.type === "begin" && emulator) {
        emulator.reset();
        if (event.cols && event.rows) emulator.resize(event.cols, event.rows);
      }
      if (event.type === "data") emulator?.write(event.data);
      replay.push(event.type === "data" ? `data:${decode(event.data)}` : event.type);
      return event.type === "end" ? commit : undefined;
    },
    onExit: (terminalId) => exits.push(terminalId),
    onStatusChange: (status) => statuses.push(status),
    getCursor: () => cursor,
  });
  const last = () => subs[subs.length - 1];
  return { controller, subs, last, output, rawOutput, replay, statuses, exits, resizes, cursor };
}

describe("TerminalStreamController (Rust)", () => {
  it("replays a fresh snapshot, then counts output bytes into the cursor", async () => {
    const t = setup();
    t.controller.setTerminal({ terminalId: "t1" });
    expect(t.resizes).toEqual([
      { terminalId: "t1", message: { type: "resize", rows: 24, cols: 80, intent: "claim" } },
    ]);
    expect(t.last()).toMatchObject({ params: { id: "t1" }, from: undefined });
    expect(t.statuses.at(-1)).toEqual({ status: "attaching", terminalId: "t1" });

    t.last().handlers.snapshot({ cols: 80, rows: 24, replay: "$ " }, { resumed: false, seq: 100 });
    expect(t.replay).toEqual(["begin", "data:$ ", "end"]);
    expect(t.statuses.at(-1)).toEqual({ status: "attaching", terminalId: "t1" });
    await Promise.resolve();
    expect(t.statuses.at(-1)).toEqual({ status: "attached", terminalId: "t1" });
    expect(t.cursor.offset).toBe(100);

    t.last().handlers.binary?.(encode("ls\r\n"));
    expect(t.output).toEqual(["ls\r\n"]);
    expect(t.cursor.offset).toBe(104);
  });

  it("resumes the next controller from the pane's cursor without a replay", () => {
    const first = setup();
    first.controller.setTerminal({ terminalId: "t1" });
    first.last().handlers.snapshot({ replay: "$ " }, { resumed: false, seq: 0 });
    first.last().handlers.binary?.(encode("hello"));
    first.controller.dispose();
    expect(first.last().closed).toBe(true);

    const next = setup(first.cursor);
    next.controller.setTerminal({ terminalId: "t1" });
    expect(next.last().from).toBe(5);
    next.last().handlers.snapshot(undefined, { resumed: true, seq: 5 });
    expect(next.replay).toEqual([]);
    expect(next.statuses.at(-1)).toEqual({ status: "attached", terminalId: "t1" });
    next.last().handlers.binary?.(encode(" world"));
    expect(next.output).toEqual([" world"]);
    expect(next.cursor.offset).toBe(11);
  });

  it("restores the uninterrupted grid and input modes after resume or an expired offset", async () => {
    const prefix = "\x1b[?2004h\x1b[?1hprompt ";
    const bytes = encode("界!\r\nnext");
    const play = async (mode: "continuous" | "resume" | "expired") => {
      const emulator = new Terminal({ allowProposedApi: true });
      const drain = () => new Promise<void>((resolve) => emulator.write("", resolve));
      let t = setup({ offset: null }, emulator);
      try {
        t.controller.setTerminal({ terminalId: "t1" });
        const seq = encode(prefix).length;
        t.last().handlers.snapshot({ cols: 80, rows: 24, replay: prefix }, { resumed: false, seq });
        t.last().handlers.binary?.(bytes.slice(0, 2));
        await drain();
        if (mode !== "continuous") {
          const old = t;
          old.controller.dispose();
          t = setup(old.cursor, emulator);
          t.controller.setTerminal({ terminalId: "t1" });
          expect(t.last().from).toBe(seq + 2);
          old.last().handlers.binary?.(encode("late"));
          if (mode === "resume")
            t.last().handlers.snapshot(undefined, { resumed: true, seq: seq + 2 });
          else
            t.last().handlers.snapshot(
              { cols: 80, rows: 24, replay: prefix + "界" },
              { resumed: false, seq: seq + 3 },
            );
        }
        t.last().handlers.binary?.(bytes.slice(mode === "expired" ? 3 : 2));
        await drain();
        expect(t.subs).toHaveLength(1);
        expect(t.resizes).toEqual([
          { terminalId: "t1", message: { type: "resize", intent: "claim", cols: 80, rows: 24 } },
        ]);
        const grid = emulator.buffer.active;
        return {
          rows: Array.from({ length: emulator.rows }, (_, i) =>
            grid.getLine(i)?.translateToString(true),
          ),
          cursor: [grid.cursorX, grid.cursorY],
          modes: emulator.modes,
          offset: t.cursor.offset,
        };
      } finally {
        t.controller.dispose();
        emulator.dispose();
      }
    };
    const expected = await play("continuous");
    expect(expected.rows.slice(0, 2)).toEqual(["prompt 界!", "next"]);
    expect(expected.modes).toMatchObject({
      bracketedPasteMode: true,
      applicationCursorKeysMode: true,
    });
    expect(await play("resume")).toEqual(expected);
    expect(await play("expired")).toEqual(expected);
  });

  it("forwards UTF-8 split across frames without decoding or losing byte offsets", () => {
    const t = setup();
    t.controller.setTerminal({ terminalId: "t1" });
    t.last().handlers.snapshot({ replay: "" }, { resumed: false, seq: 0 });
    const bytes = encode("界");

    t.last().handlers.binary?.(bytes.slice(0, 2));
    t.last().handlers.binary?.(bytes.slice(2));

    expect(t.rawOutput).toEqual([bytes.slice(0, 2), bytes.slice(2)]);
    expect(t.cursor.offset).toBe(bytes.byteLength);
  });

  it("replays again when the daemon no longer has the bytes after the cursor", () => {
    const t = setup({ offset: 5 });
    t.controller.setTerminal({ terminalId: "t1" });
    expect(t.last().from).toBe(5);
    t.last().handlers.snapshot({ replay: "screen" }, { resumed: false, seq: 900 });
    expect(t.replay).toEqual(["begin", "data:screen", "end"]);
    expect(t.cursor.offset).toBe(900);
  });

  it("exits on not_found and forgets the cursor; other closes fail the attach", () => {
    const t = setup();
    t.controller.setTerminal({ terminalId: "t1" });
    t.last().handlers.snapshot({ replay: "" }, { resumed: false, seq: 3 });
    t.last().handlers.closed(Object.assign(new Error("gone"), { code: "not_found" }));
    expect(t.exits).toEqual(["t1"]);
    expect(t.cursor.offset).toBeNull();
    expect(t.statuses.at(-1)).toEqual({ status: "exited", terminalId: "t1" });

    t.controller.setTerminal({ terminalId: "t2" });
    t.last().handlers.closed(Object.assign(new Error("denied"), { code: "forbidden" }));
    expect(t.exits).toEqual(["t1"]);
    expect(t.statuses.at(-1)).toEqual({ status: "failed", terminalId: "t2", error: "denied" });
  });

  it("stays attaching when the emulator discarded the replay", async () => {
    const t = setup({ offset: null }, undefined, Promise.resolve("discarded"));
    t.controller.setTerminal({ terminalId: "t1" });
    t.last().handlers.snapshot({ replay: "$ " }, { resumed: false, seq: 2 });
    await Promise.resolve();
    expect(t.statuses.at(-1)).toEqual({ status: "attaching", terminalId: "t1" });
  });

  it("ignores a released stream and closes it when the terminal changes", () => {
    const t = setup();
    t.controller.setTerminal({ terminalId: "t1" });
    const first = t.last();
    t.controller.setTerminal({ terminalId: "t2" });
    expect(first.closed).toBe(true);
    first.handlers.binary?.(encode("late"));
    expect(t.output).toEqual([]);
    t.controller.setTerminal({ terminalId: null });
    expect(t.last().closed).toBe(true);
    expect(t.statuses.at(-1)).toEqual({ status: "idle" });
  });
});
