import { describe, expect, it } from "vitest";
import type { AnchorRect } from "@/components/assistant-reaction-anchors";
import {
  lastAnchorLine,
  nativeSpanOffsets,
  placeAfterLine,
  placeReactions,
  relativeLineRects,
} from "./span-rects";
import {
  occurrenceAtOffset,
  QUICK_EMOJIS,
  appendQuote,
  appendQuoteReply,
  findQuoteSpans,
  formatQuote,
  formatReactionReply,
  locateQuoteSpan,
  openQuoteDraft,
  reduceQuoteDraft,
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

describe("appendQuoteReply", () => {
  it("puts the typed reply under the quote", () => {
    expect(appendQuoteReply("", "Hello", "why?")).toBe("> Hello\n\nwhy?");
  });

  it("keeps line breaks the reply was typed with", () => {
    expect(appendQuoteReply("", "Hello", "one\ntwo")).toBe("> Hello\n\none\ntwo");
  });

  it("appends a bare quote for an empty reply, as Quote does", () => {
    expect(appendQuoteReply("draft", "Hello", "  ")).toBe(appendQuote("draft", "Hello"));
  });

  it("stacks quotes in the order they were taken, each with its own reply", () => {
    const first = appendQuoteReply("", "one", "first reply");
    const second = appendQuoteReply(first, "two", "second reply");
    expect(second).toBe("> one\n\nfirst reply\n\n> two\n\nsecond reply");
  });

  it("leaves the prompt alone for an empty selection", () => {
    expect(appendQuoteReply("draft", "  ", "reply")).toBe("draft");
  });
});

describe("openQuoteDraft", () => {
  it("opens a draft for the selection under the message it came from", () => {
    expect(openQuoteDraft("Hello", "m1")).toEqual({ messageId: "m1", markdown: "Hello" });
  });

  it("opens nothing for an empty selection", () => {
    expect(openQuoteDraft(" \n ", "m1")).toBeNull();
  });

  it("keeps the selection's Markdown, so the composer gets the same quote as Quote", () => {
    const draft = openQuoteDraft("First\n\nsecond", "m1");
    expect(appendQuoteReply("", draft?.markdown ?? "", "why?")).toBe(
      "> First\n>\n> second\n\nwhy?",
    );
  });
});

describe("a quote draft submitted in turn", () => {
  it("is Enter appending the quote and reply, and stacks the next draft after it", () => {
    const first = openQuoteDraft("one", "m1");
    const second = openQuoteDraft("two", "m2");
    const prompt = appendQuoteReply("", first?.markdown ?? "", "first reply");
    expect(appendQuoteReply(prompt, second?.markdown ?? "", "second reply")).toBe(
      "> one\n\nfirst reply\n\n> two\n\nsecond reply",
    );
  });
});

describe("closing a quote draft", () => {
  // The composer is written only by a submit (`appendQuoteReply` through `onQuote`); the draft
  // reducer never reaches it, so a close here leaves the composer text where it was.
  const openDraft = () =>
    reduceQuoteDraft(null, { type: "open", markdown: "Hello", messageId: "m1" });

  it("an outside tap closes the open draft", () => {
    const draft = openDraft();
    expect(draft).toEqual({ messageId: "m1", markdown: "Hello" });
    expect(reduceQuoteDraft(draft, { type: "close" })).toBeNull();
  });

  it("the chat list starting to scroll closes the open draft", () => {
    const draft = openDraft();
    expect(reduceQuoteDraft(draft, { type: "close" })).toBeNull();
  });

  it("closing with no draft open stays closed", () => {
    expect(reduceQuoteDraft(null, { type: "close" })).toBeNull();
  });

  it("opening another draft replaces the open one", () => {
    const first = openDraft();
    const second = reduceQuoteDraft(first, {
      type: "open",
      markdown: "Other",
      messageId: "m2",
    });
    expect(second).toEqual({ messageId: "m2", markdown: "Other" });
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

describe("native span placement", () => {
  it("maps a quote to the offsets of the native text, without markdown syntax", () => {
    const markdown = "# Title\n\nUse the **cache** first.\n\nThen the cache.";
    // nativeReplyText keeps one line per source line and drops the heading and bold markers.
    expect(nativeSpanOffsets(markdown, "the cache", 0)).toEqual({ start: 11, end: 20 });
    expect(nativeSpanOffsets(markdown, "the cache", 1)).toEqual({ start: 34, end: 43 });
  });

  it("finds no offsets for an occurrence the reply does not have", () => {
    expect(nativeSpanOffsets("Use the cache.", "the cache", 1)).toBeNull();
  });

  it("turns native line boxes into positions relative to the row and drops empty boxes", () => {
    const lines = [
      { x: 110, y: 220, width: 200, height: 20 },
      { x: 100, y: 240, width: 0, height: 20 },
      { x: 100, y: 260, width: 90, height: 20 },
    ];
    expect(relativeLineRects(lines, { x: 100, y: 200 })).toEqual([
      { left: 10, top: 20, width: 200, height: 20 },
      { left: 0, top: 60, width: 90, height: 20 },
    ]);
  });

  it("follows the lowest line, then the furthest right", () => {
    const lines: AnchorRect[] = [
      { left: 0, top: 0, width: 300, height: 20 },
      { left: 0, top: 20, width: 40, height: 20 },
      { left: 50, top: 20, width: 10, height: 20 },
    ];
    expect(lastAnchorLine(lines)).toEqual({ left: 50, top: 20, width: 10, height: 20 });
    expect(lastAnchorLine([])).toBeUndefined();
  });

  it("pulls the quote input in when it would overhang the row", () => {
    const line: AnchorRect = { left: 200, top: 40, width: 100, height: 20 };
    expect(placeAfterLine(line, 360, 320)).toEqual({ left: 40, top: 40, width: 320 });
    expect(placeAfterLine(line, 1000, 320)).toEqual({ left: 304, top: 40, width: 320 });
    expect(placeAfterLine(line, 200, 320)).toEqual({ left: 0, top: 40, width: 200 });
  });

  it("keeps a reaction in the row when its span has no measured rects", () => {
    const reactions = [
      { emoji: "👍", anchor: { quote: "the cache", occurrence: 0 } },
      { emoji: "❓" },
    ];
    expect(placeReactions(reactions, {})).toEqual({ groups: [], unplaced: reactions });
  });

  it("places reactions on their span and groups the emojis of one span", () => {
    const rects = {
      [`0\u0000the cache`]: [{ left: 10, top: 20, width: 80, height: 20 }],
    };
    const placed = placeReactions(
      [
        { emoji: "👍", anchor: { quote: "the cache", occurrence: 0 } },
        { emoji: "❓", anchor: { quote: "the cache", occurrence: 0 } },
      ],
      rects,
    );
    expect(placed.unplaced).toEqual([]);
    expect(placed.groups).toEqual([
      {
        key: "0\u0000the cache",
        left: 94,
        top: 20,
        emojis: ["👍", "❓"],
        highlights: [{ left: 10, top: 20, width: 80, height: 20 }],
      },
    ]);
  });
});
