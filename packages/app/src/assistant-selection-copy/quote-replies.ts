// Your replies to quoted text of an agent's reply. A quote reply is an ordinary prompt: the quote
// as a Markdown block quote, then the reply (`appendQuoteReply` in quote.ts). The chat reads them
// back from its own history, so they survive a reload and show on every device, and places a 💬
// chip on the quoted text that opens them (docs/in-place-quoted-replies.md).

import { createContext, useContext } from "react";
import type { StreamItem } from "@/types/stream";
import { findQuoteSpans, nativeReplyText, normalizeQuoteText, QUICK_EMOJIS } from "./quote";

/** The chip a span with replies shows. Kept apart from reactions, so 💬 can also be a reaction. */
export const QUOTE_REPLY_CHIP = "💬";

/** One reply you sent to a quote of an agent's reply. */
export interface QuoteReply {
  /** The user message's id and the quote's place in it. */
  id: string;
  quote: string;
  /** Which match of the quote in the reply it is placed on. */
  occurrence: number;
  text: string;
}

/** The quotes and replies in a prompt, in order. Text before the first quote is not a reply. */
export function parseQuoteReplies(text: string): { quote: string; reply: string }[] {
  const lines = text.replace(/\r\n?/g, "\n").split("\n");
  const parts: { quote: string[]; reply: string[] }[] = [];
  let inQuote = false;
  for (const line of lines) {
    const quoted = /^\s{0,3}>/.exec(line);
    if (quoted) {
      if (!inQuote) parts.push({ quote: [], reply: [] });
      inQuote = true;
      parts[parts.length - 1]!.quote.push(line.slice(quoted[0].length).replace(/^ /, ""));
      continue;
    }
    inQuote = false;
    parts[parts.length - 1]?.reply.push(line);
  }
  return parts
    .map((part) => ({ quote: part.quote.join("\n").trim(), reply: part.reply.join("\n").trim() }))
    .filter((part) => part.quote.length > 0);
}

type AssistantItem = Extract<StreamItem, { kind: "assistant_message" }>;

// The rendered text of a reply, kept per item: streaming re-derives the replies on every update.
const renderedText = new WeakMap<AssistantItem, string>();

function textOf(item: AssistantItem): string {
  let text = renderedText.get(item);
  if (text === undefined) {
    text = nativeReplyText(item.text);
    renderedText.set(item, text);
  }
  return text;
}

/** A reply that is only a quick emoji, or one of the reactions on the span, is a reaction. */
function isReaction(source: AssistantItem, quote: string, reply: string): boolean {
  if (QUICK_EMOJIS.includes(reply)) return true;
  const key = normalizeQuoteText(quote);
  return (source.reactions ?? []).some(
    (reaction) =>
      reaction.emoji === reply &&
      reaction.anchor !== undefined &&
      normalizeQuoteText(reaction.anchor.quote) === key,
  );
}

const QUOTE_LINE = /^\s{0,3}>/m;
const EMPTY: ReadonlyMap<string, QuoteReply[]> = new Map();

/**
 * Your replies to quoted text, keyed by the agent reply they quote. Each quote is looked for in the
 * agent's replies before the prompt, newest first; a quote found in none is not shown. Bare quotes
 * (no reply text) and quick-emoji reactions are left out.
 */
export function deriveQuoteReplies(
  items: readonly StreamItem[],
): ReadonlyMap<string, QuoteReply[]> {
  if (!items.some((item) => item.kind === "user_message" && QUOTE_LINE.test(item.text))) {
    return EMPTY;
  }
  const sources: AssistantItem[] = [];
  const replies = new Map<string, QuoteReply[]>();
  for (const item of items) {
    if (item.kind === "assistant_message") {
      if (item.messageId) sources.push(item);
      continue;
    }
    if (item.kind !== "user_message" || item.sender || !QUOTE_LINE.test(item.text)) continue;
    parseQuoteReplies(item.text).forEach(({ quote, reply }, index) => {
      if (!reply) return;
      for (let i = sources.length - 1; i >= 0; i -= 1) {
        const source = sources[i]!;
        if (findQuoteSpans(textOf(source), quote).length === 0) continue;
        if (isReaction(source, quote, reply)) return;
        const messageId = source.messageId!;
        const list = replies.get(messageId) ?? [];
        list.push({ id: `${item.id}:${index}`, quote, occurrence: 0, text: reply });
        replies.set(messageId, list);
        return;
      }
    });
  }
  return replies;
}

function sameReplies(a: readonly QuoteReply[], b: readonly QuoteReply[]): boolean {
  return (
    a.length === b.length &&
    a.every((reply, i) => {
      const other = b[i]!;
      return reply.id === other.id && reply.quote === other.quote && reply.text === other.text;
    })
  );
}

/**
 * `next` with every list equal to the one in `previous` replaced by it, and `previous` itself when
 * nothing changed, so a streaming update does not re-place the chips of replies it did not touch.
 */
export function reuseQuoteReplies(
  previous: ReadonlyMap<string, QuoteReply[]> | null,
  next: ReadonlyMap<string, QuoteReply[]>,
): ReadonlyMap<string, QuoteReply[]> {
  if (!previous) return next;
  let changed = previous.size !== next.size;
  const merged = new Map<string, QuoteReply[]>();
  for (const [messageId, list] of next) {
    const old = previous.get(messageId);
    if (old && sameReplies(old, list)) merged.set(messageId, old);
    else {
      merged.set(messageId, list);
      changed = true;
    }
  }
  return changed ? merged : previous;
}

const NO_REPLIES: readonly QuoteReply[] = [];

export const QuoteRepliesContext = createContext<ReadonlyMap<string, QuoteReply[]> | null>(null);

/** Your replies to quotes of the agent reply `messageId`. */
export function useQuoteReplies(messageId: string | undefined): readonly QuoteReply[] {
  const replies = useContext(QuoteRepliesContext);
  return (messageId ? replies?.get(messageId) : undefined) ?? NO_REPLIES;
}
