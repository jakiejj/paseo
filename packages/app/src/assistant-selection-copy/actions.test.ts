import { describe, expect, it, vi } from "vitest";
import { buildSelectionMenu, replySelectionFromEvent } from "./actions";

const event = (text: string, start = 0) => ({
  text,
  selection: { start, end: start + text.length },
});

describe("buildSelectionMenu", () => {
  it("offers nothing without actions", () => {
    expect(buildSelectionMenu(null, "m1", { quote: "Quote" })).toBeUndefined();
    expect(buildSelectionMenu({}, "m1", { quote: "Quote" })).toBeUndefined();
  });

  it("lists Quote and the five quick emojis in order", () => {
    const menu = buildSelectionMenu({ openQuote: vi.fn(), onReact: vi.fn() }, "m1", {
      quote: "Quote",
    });
    expect(menu?.map((item) => item.text)).toEqual(["Quote", "👍", "👎", "❓", "🤔", "✋"]);
  });

  it("reacts with the message id, the emoji and the selected text", () => {
    const onReact = vi.fn();
    const menu = buildSelectionMenu({ onReact }, "m1", { quote: "Quote" });
    menu?.[1]?.onPress?.(event("some text"));
    menu?.[0]?.onPress?.(event("   "));
    expect(onReact).toHaveBeenCalledTimes(1);
    expect(onReact).toHaveBeenCalledWith("m1", "👎", "some text", undefined);
  });

  it("reacts with the occurrence of the selection when the reply source is known", () => {
    const onReact = vi.fn();
    const source = "Say yes to **yes** and yes.\n\n- yes again";
    const menu = buildSelectionMenu({ onReact }, "m1", { quote: "Quote" }, source);
    menu?.[0]?.onPress?.(event("yes", 4));
    menu?.[0]?.onPress?.(event("yes", 19));
    expect(onReact).toHaveBeenNthCalledWith(1, "m1", "👍", "yes", 0);
    expect(onReact).toHaveBeenNthCalledWith(2, "m1", "👍", "yes", 2);
  });

  it("opens a quote draft under the message with the selected text", () => {
    const openQuote = vi.fn();
    const menu = buildSelectionMenu({ openQuote }, "m1", { quote: "Quote" });
    menu?.[0]?.onPress?.(event("some text"));
    menu?.[0]?.onPress?.(event("   "));
    expect(openQuote).toHaveBeenCalledTimes(1);
    expect(openQuote).toHaveBeenCalledWith("some text", "m1");
  });

  it("offers nothing where the message has no id, since a draft needs its row", () => {
    const menu = buildSelectionMenu({ openQuote: vi.fn(), onReact: vi.fn() }, undefined, {
      quote: "Quote",
    });
    expect(menu).toBeUndefined();
  });
});

describe("replySelectionFromEvent", () => {
  const rect = { x: 10, y: 300, width: 120, height: 40 };

  it("carries the selected text, the message and the window box", () => {
    const selection = replySelectionFromEvent(
      { text: "some text", selection: { start: 0, end: 9 }, rect },
      "m1",
    );
    expect(selection).toEqual({
      messageId: "m1",
      markdown: "some text",
      occurrence: undefined,
      range: { start: 0, end: 9 },
      rect,
    });
  });

  it("carries the occurrence of the selection when the reply source is known", () => {
    const source = "Say yes to **yes** and yes.";
    const selection = replySelectionFromEvent(
      { text: "yes", selection: { start: 19, end: 22 }, rect },
      "m1",
      source,
    );
    expect(selection?.occurrence).toBe(2);
  });

  it("is null for an empty, blank or unplaced selection", () => {
    const empty = { x: 0, y: 0, width: 0, height: 0 };
    expect(
      replySelectionFromEvent({ text: "", selection: { start: 0, end: 0 }, rect: empty }, "m1"),
    ).toBeNull();
    expect(
      replySelectionFromEvent({ text: "  ", selection: { start: 0, end: 2 }, rect }, "m1"),
    ).toBeNull();
    expect(
      replySelectionFromEvent({ text: "yes", selection: { start: 0, end: 3 }, rect: empty }, "m1"),
    ).toBeNull();
  });
});
