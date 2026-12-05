import { describe, expect, it } from "vitest";
import {
  occurrenceAtOffset,
  QUICK_EMOJIS,
  appendQuote,
  findQuoteSpans,
  formatQuote,
  formatReactionReply,
  locateQuoteSpan,
} from "./quote";

describe("formatQuote", () => {
  it("prefixes every line and keeps blank lines inside the quote", () => {
    expect(formatQuote("First line\n\n- item\r\nlast\n")).toBe("> First line\n>\n> - item\n> last");
  });

  it("is empty for whitespace", () => {
    expect(formatQuote(" \n ")).toBe("");
  });
});

describe("appendQuote", () => {
  it("starts an empty prompt with the quote and a blank line for the reply", () => {
    expect(appendQuote("", "Hello")).toBe("> Hello\n\n");
  });

  it("stacks a second quote after the first", () => {
    const once = appendQuote("", "one");
    expect(appendQuote(once, "two")).toBe("> one\n\n> two\n\n");
  });

  it("keeps typed text and separates it from the quote", () => {
    expect(appendQuote("Why is this?\n", "because")).toBe("Why is this?\n\n> because\n\n");
  });

  it("leaves the prompt alone for an empty selection", () => {
    expect(appendQuote("draft", "  ")).toBe("draft");
  });
});

describe("formatReactionReply", () => {
  it("is the quote with the emoji as the reply body", () => {
    expect(formatReactionReply("First\n\nsecond", "👍")).toBe("> First\n>\n> second\n\n👍");
  });

  it("is the emoji alone without a quote", () => {
    expect(formatReactionReply(" ", "❓")).toBe("❓");
  });
});

describe("QUICK_EMOJIS", () => {
  it("offers the five quick replies in order", () => {
    expect(QUICK_EMOJIS).toEqual(["👍", "👎", "❓", "🤔", "✋"]);
  });
});

describe("findQuoteSpans", () => {
  const sliceAll = (raw: string, quote: string) =>
    findQuoteSpans(raw, quote).map((span) => raw.slice(span.start, span.end));

  it("finds every occurrence, so an occurrence index picks the one the user quoted", () => {
    const raw = "Use the cache. Use the cache again, then use the CACHE.";
    expect(sliceAll(raw, "Use the cache")).toEqual(["Use the cache", "Use the cache"]);
    expect(locateQuoteSpan(raw, "Use the cache", 1)).toEqual({ start: 15, end: 28 });
    expect(locateQuoteSpan(raw, "Use the cache", 2)).toBeNull();
  });

  it("matches across line breaks and runs of whitespace in the rendered text", () => {
    const raw = "first line\n\n  second   line";
    expect(sliceAll(raw, "first line second line")).toEqual(["first line\n\n  second   line"]);
    expect(sliceAll(raw, "first\nline")).toEqual(["first line"]);
  });

  it("matches a quote taken from the source against the rendered text", () => {
    expect(sliceAll("This is bold text.", "This is **bold** text.")).toEqual([
      "This is bold text.",
    ]);
    expect(sliceAll("Run npm install now", "Run `npm install` now")).toEqual([
      "Run npm install now",
    ]);
    expect(sliceAll("See the docs here", "See [the docs](https://x.test) here")).toEqual([
      "See the docs here",
    ]);
    expect(sliceAll("snake_case stays", "snake_case")).toEqual(["snake_case"]);
  });

  it("finds nothing when the quote is edited or empty", () => {
    expect(findQuoteSpans("The reply says yes.", "says no")).toEqual([]);
    expect(findQuoteSpans("The reply says yes.", "  ")).toEqual([]);
  });
});

describe("occurrenceAtOffset", () => {
  it("counts the matches that start at or after the selection's offset", () => {
    const source = "Say yes to **yes** and yes.\n\n- yes again";
    expect(occurrenceAtOffset(source, "yes", 0)).toBe(0);
    expect(occurrenceAtOffset(source, "yes", 5)).toBe(1);
    expect(occurrenceAtOffset(source, "yes", 20)).toBe(3);
    expect(occurrenceAtOffset(source, "yes", 26)).toBeUndefined();
  });

  it("ignores block markers and inline syntax the native view does not show", () => {
    expect(occurrenceAtOffset("# Title\n\n> **bold** text", "bold text", 0)).toBe(0);
    expect(occurrenceAtOffset("# Title\n\n> **bold** text", "bold text", 8)).toBeUndefined();
  });
});
