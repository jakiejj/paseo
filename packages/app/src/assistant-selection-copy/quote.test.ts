import { describe, expect, it } from "vitest";
import {
  occurrenceAtOffset,
  QUICK_EMOJIS,
  appendQuote,
  appendQuoteReply,
  appendDictatedReplyText,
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

describe("appendDictatedReplyText", () => {
  it("appends dictation to existing reply text with a separator", () => {
    expect(appendDictatedReplyText("typed reply", "spoken words")).toBe("typed reply spoken words");
  });

  it("keeps an existing trailing separator and ignores an empty transcript", () => {
    expect(appendDictatedReplyText("typed reply\n", " spoken words ")).toBe(
      "typed reply\nspoken words",
    );
    expect(appendDictatedReplyText("typed reply", "  ")).toBe("typed reply");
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

describe("quoteIntoComposer", () => {
  function fakeComposer(prompt = "") {
    const state = { prompt, focusedAt: [] as number[] };
    const composer = {
      getState: () => ({ prompt: state.prompt }),
      setPrompt: (next: string) => {
        state.prompt = next;
      },
      focus: async (options: { selection: { start: number; end: number } }) => {
        state.focusedAt.push(options.selection.end);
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
