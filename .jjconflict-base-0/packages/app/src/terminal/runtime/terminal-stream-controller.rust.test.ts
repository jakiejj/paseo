import { describe, expect, it } from "vitest";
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

function setup(cursor: TerminalStreamCursor = { offset: null }) {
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
  const replay: string[] = [];
  const statuses: TerminalStreamControllerStatus[] = [];
  const exits: string[] = [];
  const controller = new TerminalStreamController({
    client: client as never,
    getPreferredSize: () => ({ rows: 24, cols: 80 }),
    onOutput: ({ data }) => output.push(decode(data)),
    onReplay: ({ replay: event }) =>
      replay.push(event.type === "data" ? `data:${decode(event.data)}` : event.type),
    onExit: (terminalId) => exits.push(terminalId),
    onStatusChange: (status) => statuses.push(status),
    getCursor: () => cursor,
  });
  const last = () => subs[subs.length - 1];
  return { controller, subs, last, output, replay, statuses, exits, resizes, cursor };
}

describe("TerminalStreamController (Rust)", () => {
  it("replays a fresh snapshot, then counts output bytes into the cursor", () => {
    const t = setup();
    t.controller.setTerminal({ terminalId: "t1" });
    expect(t.resizes).toEqual([
      { terminalId: "t1", message: { type: "resize", rows: 24, cols: 80, intent: "claim" } },
    ]);
    expect(t.last()).toMatchObject({ params: { id: "t1" }, from: undefined });
    expect(t.statuses.at(-1)).toEqual({ terminalId: "t1", isAttaching: true, error: null });

    t.last().handlers.snapshot({ cols: 80, rows: 24, replay: "$ " }, { resumed: false, seq: 100 });
    expect(t.replay).toEqual(["begin", "data:$ ", "end"]);
    expect(t.statuses.at(-1)).toEqual({ terminalId: "t1", isAttaching: false, error: null });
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
    expect(next.statuses.at(-1)).toEqual({ terminalId: "t1", isAttaching: false, error: null });
    next.last().handlers.binary?.(encode(" world"));
    expect(next.output).toEqual([" world"]);
    expect(next.cursor.offset).toBe(11);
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
    expect(t.statuses.at(-1)).toEqual({
      terminalId: "t1",
      isAttaching: false,
      error: "Terminal exited",
    });

    t.controller.setTerminal({ terminalId: "t2" });
    t.last().handlers.closed(Object.assign(new Error("denied"), { code: "forbidden" }));
    expect(t.exits).toEqual(["t1"]);
    expect(t.statuses.at(-1)).toEqual({ terminalId: "t2", isAttaching: false, error: "denied" });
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
    expect(t.statuses.at(-1)).toEqual({ terminalId: null, isAttaching: false, error: null });
  });
});
