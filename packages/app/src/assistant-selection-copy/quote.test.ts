import type { ComposerFocusOptions } from "@/composer/model";
import { quoteReplyScrollTarget } from "./quote-reply-visibility";
import { describe, expect, it, vi } from "vitest";
import {
  anchorReactions,
  lastAnchorLine,
  REPLY_COUNT_WIDTH,
  type AnchorRect,
} from "./reaction-placement";
import { relativeLineRects } from "./span-rects";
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
  quoteIntoComposer,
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

  it("keeps a replacement draft open when the previous send completes", () => {
    const first = openQuoteDraft("Same quote", "m1");
    const next = openQuoteDraft("Same quote", "m1");
    if (!first || !next) throw new Error("Expected both quote drafts to open");
    expect(reduceQuoteDraft(next, { type: "submitted", draft: first })).toBe(next);
    expect(reduceQuoteDraft(next, { type: "submitted", draft: next })).toBeNull();
  });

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

describe("quoteIntoComposer", () => {
  function fakeComposer(prompt = "") {
    const state = { prompt, focusedAt: [] as number[], dictating: false };
    const composer = {
      getState: () => ({ prompt: state.prompt }),
      setPrompt: (next: string) => {
        state.prompt = next;
      },
      focus: async (options: ComposerFocusOptions) => {
        if (options.selection) state.focusedAt.push(options.selection.end);
        state.dictating = options.startDictation === true;
      },
    };
    return { composer, state };
  }

  it("a reply from the floating input appends the quote and reply and leaves focus alone", () => {
    const { composer, state } = fakeComposer();
    quoteIntoComposer(composer, "the cache", "agreed");
    expect(state.prompt).toBe("> the cache\n\nagreed");
    expect(state.focusedAt).toEqual([]);
  });

  it("an empty reply from the floating input appends the bare quote and leaves focus alone", () => {
    const { composer, state } = fakeComposer();
    quoteIntoComposer(composer, "the cache", "");
    expect(state.prompt).toBe("> the cache\n\n");
    expect(state.focusedAt).toEqual([]);
  });

  it("bare Quote appends the quote and focuses the composer at the end", () => {
    const { composer, state } = fakeComposer("hi");
    quoteIntoComposer(composer, "the cache");
    expect(state.prompt).toBe("hi\n\n> the cache\n\n");
    expect(state.focusedAt).toEqual([state.prompt.length]);
  });

  it("preserves the existing prompt and starts dictation after focusing the appended reply", () => {
    const { composer, state } = fakeComposer("earlier draft");
    quoteIntoComposer(composer, "the cache", "typed reply", "dictate");
    expect(state.prompt).toBe("earlier draft\n\n> the cache\n\ntyped reply");
    expect(state.focusedAt).toEqual([state.prompt.length]);
    expect(state.dictating).toBe(true);
  });

  it("stacks replies in the order taken, and none of them moves focus", () => {
    const { composer, state } = fakeComposer();
    quoteIntoComposer(composer, "first", "one");
    quoteIntoComposer(composer, "second", "two");
    expect(state.prompt).toBe("> first\n\none\n\n> second\n\ntwo");
    expect(state.focusedAt).toEqual([]);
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

  it("keeps a reaction in the row when it has no anchor or its span has no measured rects", () => {
    const reactions = [
      { emoji: "👍", anchor: { quote: "the cache", occurrence: 0 } },
      { emoji: "❓" },
    ];
    expect(anchorReactions(reactions, () => undefined)).toEqual({
      groups: [],
      unplaced: reactions,
      unplacedReplies: [],
    });
    expect(anchorReactions(reactions, () => [{ left: 0, top: 0, width: 0, height: 20 }])).toEqual({
      groups: [],
      unplaced: reactions,
      unplacedReplies: [],
    });
  });
});

describe("reaction placement (shared by web and native)", () => {
  const twoLines: AnchorRect[] = [
    { left: 110, top: 0, width: 190, height: 20 },
    { left: 10, top: 20, width: 80, height: 20 },
  ];

  it("puts the chips just after the span's last line, over any text that follows it", () => {
    const placed = anchorReactions(
      [{ emoji: "👍", anchor: { quote: "the cache", occurrence: 0 } }],
      () => twoLines,
    );
    expect(placed.groups).toEqual([
      {
        key: "0\u0000the cache",
        left: 94,
        top: 20,
        emojis: ["👍"],
        reactions: [{ emoji: "👍", anchor: { quote: "the cache", occurrence: 0 } }],
        replies: [],
        highlights: twoLines,
      },
    ]);
  });

  it("gives reactions on one span one group: one row of chips and one underline per line", () => {
    const measure = vi.fn(() => twoLines);
    const anchor = { quote: "the cache", occurrence: 0 };
    const placed = anchorReactions(
      [
        { emoji: "👍", anchor },
        { emoji: "❓", anchor },
        { emoji: "👍", anchor },
      ],
      measure,
    );
    expect(measure).toHaveBeenCalledTimes(1);
    expect(placed.unplaced).toEqual([]);
    expect(placed.groups).toHaveLength(1);
    expect(placed.groups[0]).toMatchObject({ emojis: ["👍", "❓"], highlights: twoLines });
  });

  it("places spans that end on the same line separately, each after its own end", () => {
    const rects: Record<string, AnchorRect[]> = {
      "0\u0000alpha": [{ left: 0, top: 0, width: 40, height: 20 }],
      "0\u0000beta": [{ left: 100, top: 0, width: 30, height: 20 }],
    };
    const placed = anchorReactions(
      [
        { emoji: "👍", anchor: { quote: "alpha", occurrence: 0 } },
        { emoji: "🤔", anchor: { quote: "beta", occurrence: 0 } },
      ],
      (_quote, _occurrence, key) => rects[key],
    );
    expect(placed.groups.map((group) => [group.emojis, group.left, group.top])).toEqual([
      [["👍"], 44, 0],
      [["🤔"], 134, 0],
    ]);
  });

  it("puts your replies to a span in the group of its reactions, as one 💬 chip", () => {
    const anchor = { quote: "the cache", occurrence: 0 };
    const reply = { id: "u1:0", promptId: "u1", quote: "the cache", occurrence: 0, text: "Why?" };
    const lost = { id: "u2:0", promptId: "u2", quote: "gone", occurrence: 0, text: "Hm" };
    const placed = anchorReactions(
      [{ emoji: "👍", anchor }],
      (quote) => (quote === "the cache" ? twoLines : undefined),
      { right: 200, groupWidth: (count: number) => count * 36 + (count - 1) * 4 },
      [reply, lost],
    );
    expect(placed.groups).toHaveLength(1);
    expect(placed.groups[0]).toMatchObject({ emojis: ["👍"], replies: [reply], top: 20 });
    // Two chips (👍 and 💬) keep 76 px inside the 200 px reply.
    expect(placed.groups[0]?.left).toBe(94);
    expect(placed.unplacedReplies).toEqual([lost]);
  });

  it("keeps a group inside the reply when it is given the reply's edge (native)", () => {
    const anchor = { quote: "end of line", occurrence: 0 };
    const atEdge = [{ left: 200, top: 40, width: 150, height: 20 }];
    const bounds = { right: 360, groupWidth: (count: number) => count * 36 + (count - 1) * 4 };
    const one = anchorReactions([{ emoji: "👍", anchor }], () => atEdge, bounds);
    expect(one.groups[0]).toMatchObject({ left: 324, top: 40 });
    const two = anchorReactions(
      [
        { emoji: "👍", anchor },
        { emoji: "👎", anchor },
      ],
      () => atEdge,
      bounds,
    );
    expect(two.groups[0]?.left).toBe(284);
    expect(anchorReactions([{ emoji: "👍", anchor }], () => atEdge).groups[0]?.left).toBe(354);

    // "💬 2" is wider than one emoji chip.
    const reply = (n: number) => ({
      id: `u${n}:0`,
      promptId: `u${n}`,
      quote: "end of line",
      occurrence: 0,
      text: "Why?",
    });
    const counted = anchorReactions([], () => atEdge, bounds, [reply(1), reply(2)]);
    expect(counted.groups[0]?.left).toBe(324 - REPLY_COUNT_WIDTH);
  });
});

describe("quote reply visibility", () => {
  it("leaves a fully visible quote row alone", () => {
    expect(
      quoteReplyScrollTarget({ rowBottom: 240, viewportBottom: 250, offset: 200, maxOffset: 500 }),
    ).toBeUndefined();
  });

  it("scrolls just enough to clear the composer and respects the end of the list", () => {
    const geometry = { rowBottom: 278, viewportBottom: 250, offset: 200, maxOffset: 500 };
    expect(quoteReplyScrollTarget(geometry)).toBe(236);
    expect(quoteReplyScrollTarget({ ...geometry, maxOffset: 225 })).toBe(225);
  });
});
