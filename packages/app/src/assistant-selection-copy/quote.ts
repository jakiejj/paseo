import type { ComposerFocusOptions } from "@/composer/model";

export type QuoteReplySendAction = "default" | "alternate";

function quotePressModifiers(event?: unknown) {
  const press = event as
    | {
        shiftKey?: boolean;
        metaKey?: boolean;
        ctrlKey?: boolean;
        nativeEvent?: { shiftKey?: boolean; metaKey?: boolean; ctrlKey?: boolean };
      }
    | null
    | undefined;
  const shiftKey = press?.shiftKey ?? press?.nativeEvent?.shiftKey ?? false;
  const metaKey = press?.metaKey ?? press?.nativeEvent?.metaKey;
  const ctrlKey = press?.ctrlKey ?? press?.nativeEvent?.ctrlKey;
  return { shiftKey, modKey: metaKey || ctrlKey };
}

export function quoteReplySendActionFromPress(event?: unknown): QuoteReplySendAction {
  const { shiftKey, modKey } = quotePressModifiers(event);
  return shiftKey || modKey ? "alternate" : "default";
}

export type QuoteEmojiAction = QuoteReplySendAction | "composer";

export function quoteEmojiActionFromPress(event?: unknown): QuoteEmojiAction {
  const { shiftKey, modKey } = quotePressModifiers(event);
  if (modKey) return "composer";
  return shiftKey ? "alternate" : "default";
}

export type SubmitQuoteReply = (
  reply: string,
  destination?: "composer",
  sendAction?: QuoteReplySendAction,
) => void | Promise<void>;
export type QuoteSelection = (
  markdown: string,
  reply?: string,
  destination?: "composer",
  sendAction?: QuoteReplySendAction,
) => void | Promise<void>;

/** The selection's Markdown as a blockquote: `> ` before every line, `>` alone on a blank one. */
export function formatQuote(markdown: string): string {
  const text = markdown.replace(/\r\n?/g, "\n").trim();
  if (!text) return "";
  return text
    .split("\n")
    .map((line) => (line.trim() ? `> ${line}` : ">"))
    .join("\n");
}

/**
 * The prompt with a quote of `markdown` appended, a blank line after it for the reply. A prompt
 * that already has text keeps it and gets a blank line before the quote, so quotes taken one
 * after another stack in the order they were taken.
 */
export function appendQuote(prompt: string, markdown: string): string {
  const quote = formatQuote(markdown);
  if (!quote) return prompt;
  const head = prompt.replace(/\s+$/, "");
  return `${head ? `${head}\n\n` : ""}${quote}\n\n`;
}

/**
 * `appendQuote` with the reply typed under the quote. Empty reply text is the bare quote, which is
 * what Quote alone appends; the reply's inner line breaks are kept.
 */
export function appendQuoteReply(prompt: string, markdown: string, reply: string): string {
  const quoted = appendQuote(prompt, markdown);
  if (!formatQuote(markdown)) return quoted;
  const text = reply.trim();
  return text ? `${quoted}${text}` : quoted;
}

/** The part of the composer a quote is appended to. */
export interface QuoteTarget {
  getState(): { prompt: string };
  setPrompt(prompt: string): void;
  focus(options: ComposerFocusOptions): Promise<unknown>;
}

/**
 * Appends a quote to the composer. A reply from the floating input (`reply` given, even empty)
 * leaves focus where it is, so Enter neither moves the caret nor raises the keyboard. Bare Quote
 * (no `reply`) focuses the composer at the end of the prompt.
 */
export function quoteIntoComposer(composer: QuoteTarget, markdown: string, reply?: string): void {
  const prompt = appendQuoteReply(composer.getState().prompt, markdown, reply ?? "");
  composer.setPrompt(prompt);
  if (reply !== undefined) return;
  // The composer may be mid-reveal; a quote that lands without focus is still in the draft.
  composer
    .focus({ selection: { start: prompt.length, end: prompt.length } })
    .catch(() => undefined);
}

/** The quick replies offered next to Quote when text of an agent's reply is selected. */
export const QUICK_EMOJIS: readonly string[] = ["👍", "👎", "❓", "🤔", "✋"];

/** What a quick reply sends: the quote, then the emoji as the reply body (a quote reply's shape). */
export function formatReactionReply(markdown: string, emoji: string): string {
  const quote = formatQuote(markdown);
  return quote ? `${quote}\n\n${emoji}` : emoji;
}

/** Markdown inline syntax a quote may carry, removed so the quote matches the rendered text. */
export function stripInlineMarkdown(text: string): string {
  return text
    .replace(/\[([^\]\n]*)\]\([^)\n]*\)/g, "$1")
    .replace(/`+/g, "")
    .replace(/(^|[^\p{L}\p{N}])(\*{1,3}|_{1,3}|~~)(?=\S)/gu, "$1")
    .replace(/(?<=\S)(\*{1,3}|_{1,3}|~~)(?![\p{L}\p{N}])/gu, "");
}

/** Collapses whitespace runs to one space and trims: the form quotes and rendered text compare in. */
export function normalizeQuoteText(text: string): string {
  return text.replace(/\s+/g, " ").trim();
}

/** A span of the raw text, `end` exclusive. */
export interface QuoteSpan {
  start: number;
  end: number;
}

/**
 * Every non-overlapping place `quote` occurs in `raw`, in reading order. Whitespace and Markdown
 * syntax in the quote are ignored, so a quote taken from the source (`**bold**`) finds its rendered
 * text (`bold`). Offsets index `raw`, not the normalized text.
 */
export function findQuoteSpans(raw: string, quote: string): QuoteSpan[] {
  const key = normalizeQuoteText(stripInlineMarkdown(quote));
  if (!key) return [];
  const text: string[] = [];
  const rawIndex: number[] = [];
  for (let i = 0; i < raw.length; i += 1) {
    const char = raw.charAt(i);
    if (/\s/.test(char)) {
      if (text.length === 0 || text[text.length - 1] === " ") continue;
      text.push(" ");
    } else {
      text.push(char);
    }
    rawIndex.push(i);
  }
  if (text[text.length - 1] === " ") {
    text.pop();
    rawIndex.pop();
  }
  const flat = text.join("");
  const spans: QuoteSpan[] = [];
  for (let from = flat.indexOf(key); from >= 0; from = flat.indexOf(key, from + key.length)) {
    spans.push({ start: rawIndex[from] ?? 0, end: (rawIndex[from + key.length - 1] ?? 0) + 1 });
  }
  return spans;
}

/** The span of the `occurrence`th (0-based) match of `quote` in `raw`, or null when there is none. */
export function locateQuoteSpan(raw: string, quote: string, occurrence: number): QuoteSpan | null {
  return findQuoteSpans(raw, quote)[occurrence] ?? null;
}

/**
 * The reply's text as the native text view lays it out: block markers and inline syntax removed,
 * one line per source line. A native selection's offsets index this text.
 */
export function nativeReplyText(markdown: string): string {
  return markdown
    .replace(/\r\n?/g, "\n")
    .split("\n")
    .map((line) =>
      stripInlineMarkdown(line.replace(/^\s{0,3}(?:#{1,6}\s+|>\s?|(?:[-*+]|\d+[.)])\s+)/, "")),
    )
    .join("\n");
}

/**
 * The occurrence of `quote` that a native selection starting at `offset` of the reply's text is,
 * counted the way the web surface counts it. Undefined when no match starts at or after `offset`.
 */
export function occurrenceAtOffset(
  markdown: string,
  quote: string,
  offset: number,
): number | undefined {
  const index = findQuoteSpans(nativeReplyText(markdown), quote).findIndex(
    (span) => span.start >= offset,
  );
  return index >= 0 ? index : undefined;
}

/** A quote whose reply is being typed under the message it was taken from. One is open at a time. */
export interface QuoteDraft {
  messageId: string;
  markdown: string;
  /** Opened from the bar's mic: the reply input starts recording at once. */
  dictate?: boolean;
}

/** The draft a quote of `markdown` in the message `messageId` opens; null for an empty selection. */
export function openQuoteDraft(
  markdown: string,
  messageId: string,
  dictate = false,
): QuoteDraft | null {
  if (!formatQuote(markdown)) return null;
  return dictate ? { messageId, markdown, dictate } : { messageId, markdown };
}

export type QuoteDraftAction =
  | { type: "open"; markdown: string; messageId: string; dictate?: boolean }
  /** A tap outside the draft's input, or the chat list starting to scroll. Appends nothing. */
  | { type: "close" }
  | { type: "submitted"; draft: QuoteDraft };

/** The draft after `action`. Closing drops the draft; the composer is never written to here. */
export function reduceQuoteDraft(
  draft: QuoteDraft | null,
  action: QuoteDraftAction,
): QuoteDraft | null {
  if (action.type === "open") {
    return openQuoteDraft(action.markdown, action.messageId, action.dictate);
  }
  if (action.type === "submitted" && action.draft !== draft) return draft;
  return null;
}
