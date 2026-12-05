import { describe, expect, it, vi } from "vitest";
import { buildSelectionMenu } from "./actions";

const event = (text: string) => ({
  text,
  selection: { start: 0, end: text.length },
});

describe("buildSelectionMenu", () => {
  it("offers nothing without actions", () => {
    expect(buildSelectionMenu(null, "m1", { quote: "Quote" })).toBeUndefined();
    expect(buildSelectionMenu({}, "m1", { quote: "Quote" })).toBeUndefined();
  });

  it("lists Quote and the five quick emojis in order", () => {
    const menu = buildSelectionMenu({ onQuote: vi.fn(), onReact: vi.fn() }, "m1", {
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
    expect(onReact).toHaveBeenCalledWith("m1", "👎", "some text");
  });

  it("leaves the emojis out where the message has no id", () => {
    const menu = buildSelectionMenu({ onQuote: vi.fn(), onReact: vi.fn() }, undefined, {
      quote: "Quote",
    });
    expect(menu?.map((item) => item.text)).toEqual(["Quote"]);
  });
});
