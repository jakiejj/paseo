// Your replies to quoted text of an agent's reply. A quote reply is an ordinary prompt: the quote
// as a Markdown block quote, then the reply (`appendQuoteReply` in quote.ts). It reaches the agent
// and the stored timeline unchanged. The chat reads it back from its own history, shows a 💬 chip
// on the quoted text that lists it, and leaves the prompt out of the chat
// (docs/in-place-quoted-replies.md).

import { createContext, useContext } from "react";
import type { StreamItem } from "@/types/stream";
import { findQuoteSpans, nativeReplyText, normalizeQuoteText, QUICK_EMOJIS } from "./quote";

/** The chip a span with replies shows. Kept apart from reactions, so 💬 can also be a reaction. */
export const QUOTE_REPLY_CHIP = "💬";

/** One reply you sent to a quote of an agent's reply. */
export interface QuoteReply {
  /** The prompt's id and the quote's place in it. */
  id: string;
  /** The user message (or queued prompt) the reply was sent in. */
  promptId: string;
  quote: string;
  /** Which match of the quote in the reply it is placed on. */
  occurrence: number;
  text: string;
  /** When the prompt was sent, or queued. */
  sentAt?: Date;
  /** The agent's first message answering it, where the list jumps to. Unset until it answers. */
  responseId?: string;
  /** Queued, not yet echoed, or its turn is still running. */
  pending?: boolean;
}

/** The quotes and replies in a prompt, in order. Text before the first quote is not a reply. */
export function parseQuoteReplies(text: string): { quote: string; reply: string }[] {
  return parseQuotedPrompt(text).parts;
}

function parseQuotedPrompt(text: string): {
  lead: string;
  parts: { quote: string; reply: string }[];
} {
  const lines = text.replace(/\r\n?/g, "\n").split("\n");
  const lead: string[] = [];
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
    (parts[parts.length - 1]?.reply ?? lead).push(line);
  }
  return {
    lead: lead.join("\n").trim(),
    parts: parts
      .map((part) => ({ quote: part.quote.join("\n").trim(), reply: part.reply.join("\n").trim() }))
      .filter((part) => part.quote.length > 0),
  };
}

type AssistantItem = Extract<StreamItem, { kind: "assistant_message" }>;
type UserItem = Extract<StreamItem, { kind: "user_message" }>;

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

function sourceOf(sources: readonly AssistantItem[], quote: string): AssistantItem | undefined {
  for (let i = sources.length - 1; i >= 0; i -= 1) {
    if (findQuoteSpans(textOf(sources[i]!), quote).length > 0) return sources[i];
  }
  return undefined;
}

const QUOTE_LINE = /^\s{0,3}>/m;

export interface QuoteRepliesScan {
  /** Your replies, keyed by the agent reply they quote, in the order they were sent. */
  replies: ReadonlyMap<string, QuoteReply[]>;
  /** User messages the chat leaves out: they live in the chips on the quotes they answer. */
  hiddenPromptIds: ReadonlySet<string>;
}

export interface QuoteRepliesScanInput {
  /** The turn still running, whose quote replies are pending. */
  activeTurnId?: string | null;
  /** Prompts the daemon holds for a later turn; their quote replies show as pending. */
  queued?: readonly { id: string; text: string; created_at?: number }[];
}

const EMPTY_SCAN: QuoteRepliesScan = { replies: new Map(), hiddenPromptIds: new Set() };

/**
 * Reads your quote replies from the chat. Each quote is looked for in the agent's replies before
 * the prompt, newest first. A prompt is left out of the chat when it is only quote replies and
 * reactions, each found in an earlier reply, with nothing before the first quote and no images or
 * attachments; anything else stays in the chat, so no prompt disappears without a chip. Bare
 * quotes and reactions get no 💬.
 */
export function scanQuoteReplies(
  items: readonly StreamItem[],
  input: QuoteRepliesScanInput = {},
): QuoteRepliesScan {
  const queued = (input.queued ?? []).filter((prompt) => QUOTE_LINE.test(prompt.text));
  if (
    queued.length === 0 &&
    !items.some((item) => item.kind === "user_message" && QUOTE_LINE.test(item.text))
  ) {
    return EMPTY_SCAN;
  }
  const sources: AssistantItem[] = [];
  const replies = new Map<string, QuoteReply[]>();
  const hiddenPromptIds = new Set<string>();
  // Replies still waiting for the agent's first message after their prompt.
  let awaiting: QuoteReply[] = [];
  let awaitingTurn: string | undefined;

  const add = (messageId: string, reply: QuoteReply) => {
    const list = replies.get(messageId) ?? [];
    list.push(reply);
    replies.set(messageId, list);
  };

  const readPrompt = (prompt: UserItem) => {
    const { lead, parts } = parseQuotedPrompt(prompt.text);
    const pending =
      prompt.timelineCursor === undefined ||
      (input.activeTurnId != null && prompt.turnId === input.activeTurnId);
    let hides = parts.length > 0 && !lead && !prompt.images?.length && !prompt.attachments?.length;
    const sent: QuoteReply[] = [];
    parts.forEach(({ quote, reply }, index) => {
      const source = sourceOf(sources, quote);
      if (!source || !reply) {
        hides = false;
        return;
      }
      if (isReaction(source, quote, reply)) return;
      const entry: QuoteReply = {
        id: `${prompt.id}:${index}`,
        promptId: prompt.id,
        quote,
        occurrence: 0,
        text: reply,
        sentAt: prompt.timestamp,
        ...(pending ? { pending } : {}),
      };
      add(source.messageId!, entry);
      sent.push(entry);
    });
    if (hides) hiddenPromptIds.add(prompt.id);
    awaiting = sent;
    awaitingTurn = prompt.turnId;
  };

  for (const item of items) {
    if (item.kind === "assistant_message") {
      if (awaiting.length > 0 && (awaitingTurn === undefined || item.turnId === awaitingTurn)) {
        for (const reply of awaiting) reply.responseId = item.id;
        awaiting = [];
      }
      if (item.messageId) sources.push(item);
      continue;
    }
    if (item.kind !== "user_message" || item.sender) continue;
    if (QUOTE_LINE.test(item.text)) readPrompt(item);
    else awaiting = [];
  }

  for (const prompt of queued) {
    parseQuotedPrompt(prompt.text).parts.forEach(({ quote, reply }, index) => {
      const source = sourceOf(sources, quote);
      if (!source || !reply || isReaction(source, quote, reply)) return;
      add(source.messageId!, {
        id: `queued:${prompt.id}:${index}`,
        promptId: prompt.id,
        quote,
        occurrence: 0,
        text: reply,
        ...(prompt.created_at !== undefined ? { sentAt: new Date(prompt.created_at) } : {}),
        pending: true,
      });
    });
  }
  return { replies, hiddenPromptIds };
}

/** Your replies to quoted text, keyed by the agent reply they quote. */
export function deriveQuoteReplies(
  items: readonly StreamItem[],
  input?: QuoteRepliesScanInput,
): ReadonlyMap<string, QuoteReply[]> {
  return scanQuoteReplies(items, input).replies;
}

function sameReplies(a: readonly QuoteReply[], b: readonly QuoteReply[]): boolean {
  return (
    a.length === b.length &&
    a.every((reply, i) => {
      const other = b[i]!;
      return (
        reply.id === other.id &&
        reply.quote === other.quote &&
        reply.text === other.text &&
        reply.sentAt?.getTime() === other.sentAt?.getTime() &&
        reply.responseId === other.responseId &&
        reply.pending === other.pending
      );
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

/** `next`, or `previous` when it holds the same ids, so presentation can keep its rows. */
export function reuseIdSet(
  previous: ReadonlySet<string> | null,
  next: ReadonlySet<string>,
): ReadonlySet<string> {
  if (!previous || previous.size !== next.size) return next;
  for (const id of next) if (!previous.has(id)) return next;
  return previous;
}

/** Whether any of the replies still waits for the agent: its chip shows as pending. */
export function hasPendingReply(replies: readonly QuoteReply[]): boolean {
  return replies.some((reply) => reply.pending);
}

/** The 💬 chip's label: the emoji, and the count when there is more than one reply. */
export function quoteReplyChipLabel(replies: readonly QuoteReply[]): string {
  return replies.length > 1 ? `${QUOTE_REPLY_CHIP} ${replies.length}` : QUOTE_REPLY_CHIP;
}

/** Newest first: the order the replies list shows them in. */
export function newestFirst(replies: readonly QuoteReply[]): QuoteReply[] {
  return replies.toReversed();
}

const NO_REPLIES: readonly QuoteReply[] = [];

export interface QuoteRepliesValue {
  /** Your replies, keyed by the agent reply they quote. */
  replies: ReadonlyMap<string, QuoteReply[]>;
  /** Scroll the chat to the agent's response to a reply. */
  jumpToReply: (reply: QuoteReply) => void;
}

export const QuoteRepliesContext = createContext<QuoteRepliesValue | null>(null);

/** Your replies to quotes of the agent reply `messageId`. */
export function useQuoteReplies(messageId: string | undefined): readonly QuoteReply[] {
  const value = useContext(QuoteRepliesContext);
  return (messageId ? value?.replies.get(messageId) : undefined) ?? NO_REPLIES;
}

/** Jumps to a reply's response; undefined outside a chat. */
export function useJumpToQuoteReply(): ((reply: QuoteReply) => void) | undefined {
  return useContext(QuoteRepliesContext)?.jumpToReply;
}
