// Your replies to quoted text of an agent's reply. A quote reply is an ordinary prompt: the quote
// as a Markdown block quote, then the reply (`appendQuoteReply` in quote.ts). It reaches the agent
// and the stored timeline unchanged. The chat reads it back from its own history, shows a 💬 chip
// on the quoted text that lists it, and leaves the prompt out of the chat
// (docs/in-place-quoted-replies.md).

import { createContext, useContext, type RefObject } from "react";
import type { View } from "react-native";
import type { ReplyReaction, StreamItem } from "@/types/stream";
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

/**
 * An emoji you sent on a quote (`agent.reaction.add` sends the quote and the emoji as a prompt).
 * The reply's chip says which emoji; this says when it was sent and where the agent answered it.
 */
export interface QuoteReaction {
  id: string;
  promptId: string;
  quote: string;
  emoji: string;
  sentAt?: Date;
  /** The agent's first message answering it. Unset until it answers, or when it never did. */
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
  /** The emoji you sent on quotes, keyed the same way, in the order they were sent. */
  reactions: ReadonlyMap<string, QuoteReaction[]>;
  /** User messages the chat leaves out: they live in the chips on the quotes they answer. */
  hiddenPromptIds: ReadonlySet<string>;
}

export interface QuoteRepliesScanInput {
  /** The turn still running, whose quote replies are pending. */
  activeTurnId?: string | null;
  /** Prompts the daemon holds for a later turn; their quote replies show as pending. */
  queued?: readonly { id: string; text: string; created_at?: number }[];
}

function indexSteerAnswers(items: readonly StreamItem[]) {
  // The adapter can stream the answer before the steer RPC returns and writes its user row.
  const steerAnswers = new Map<string, string>();
  for (const item of items) {
    if (item.kind !== "assistant_message" || !item.answerToSteers) continue;
    for (const id of item.answerToSteers) {
      if (!steerAnswers.has(id)) steerAnswers.set(id, item.id);
    }
  }
  return steerAnswers;
}

const EMPTY_SCAN: QuoteRepliesScan = {
  replies: new Map(),
  reactions: new Map(),
  hiddenPromptIds: new Set(),
};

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
  const steerAnswers = indexSteerAnswers(items);
  const sources: AssistantItem[] = [];
  const replies = new Map<string, QuoteReply[]>();
  const reactions = new Map<string, QuoteReaction[]>();
  const hiddenPromptIds = new Set<string>();
  // Replies and reactions still waiting for the agent's first message after their prompt.
  let awaiting: (QuoteReply | QuoteReaction)[] = [];
  let awaitingTurn: string | undefined;

  const add = <T>(map: Map<string, T[]>, messageId: string, entry: T) => {
    const list = map.get(messageId) ?? [];
    list.push(entry);
    map.set(messageId, list);
  };

  const readPrompt = (prompt: UserItem) => {
    const { lead, parts } = parseQuotedPrompt(prompt.text);
    const pending =
      prompt.timelineCursor === undefined ||
      (input.activeTurnId != null && prompt.turnId === input.activeTurnId);
    let hides = parts.length > 0 && !lead && !prompt.images?.length && !prompt.attachments?.length;
    const sent: (QuoteReply | QuoteReaction)[] = [];
    parts.forEach(({ quote, reply }, index) => {
      const source = sourceOf(sources, quote);
      if (!source || !reply) {
        hides = false;
        return;
      }
      const base = {
        id: `${prompt.id}:${index}`,
        promptId: prompt.id,
        quote,
        sentAt: prompt.timestamp,
        ...(pending ? { pending } : {}),
      };
      if (isReaction(source, quote, reply)) {
        const entry: QuoteReaction = { ...base, emoji: reply };
        add(reactions, source.messageId!, entry);
        sent.push(entry);
        return;
      }
      const entry: QuoteReply = { ...base, occurrence: 0, text: reply };
      add(replies, source.messageId!, entry);
      sent.push(entry);
    });
    if (hides) hiddenPromptIds.add(prompt.id);
    if (prompt.steerId) {
      const responseId = steerAnswers.get(prompt.steerId);
      if (responseId) for (const entry of sent) entry.responseId = responseId;
      return;
    }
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
      if (!source || !reply) return;
      const base = {
        id: `queued:${prompt.id}:${index}`,
        promptId: prompt.id,
        quote,
        ...(prompt.created_at !== undefined ? { sentAt: new Date(prompt.created_at) } : {}),
        pending: true,
      };
      if (isReaction(source, quote, reply)) {
        add(reactions, source.messageId!, { ...base, emoji: reply });
      } else {
        add(replies, source.messageId!, { ...base, occurrence: 0, text: reply });
      }
    });
  }
  return { replies, reactions, hiddenPromptIds };
}

/** Your replies to quoted text, keyed by the agent reply they quote. */
export function deriveQuoteReplies(
  items: readonly StreamItem[],
  input?: QuoteRepliesScanInput,
): ReadonlyMap<string, QuoteReply[]> {
  return scanQuoteReplies(items, input).replies;
}

type SentEntry = QuoteReply | QuoteReaction;

function sameEntries(a: readonly SentEntry[], b: readonly SentEntry[]): boolean {
  return (
    a.length === b.length &&
    a.every((entry, i) => {
      const other = b[i]!;
      return (
        entry.id === other.id &&
        entry.quote === other.quote &&
        ("text" in entry ? entry.text : entry.emoji) ===
          ("text" in other ? other.text : other.emoji) &&
        entry.sentAt?.getTime() === other.sentAt?.getTime() &&
        entry.responseId === other.responseId &&
        entry.pending === other.pending
      );
    })
  );
}

/**
 * `next` with every list equal to the one in `previous` replaced by it, and `previous` itself when
 * nothing changed, so a streaming update does not re-place the chips of replies it did not touch.
 * Takes replies or reactions.
 */
export function reuseQuoteReplies<T extends SentEntry>(
  previous: ReadonlyMap<string, T[]> | null,
  next: ReadonlyMap<string, T[]>,
): ReadonlyMap<string, T[]> {
  if (!previous) return next;
  let changed = previous.size !== next.size;
  const merged = new Map<string, T[]>();
  for (const [messageId, list] of next) {
    const old = previous.get(messageId);
    if (old && sameEntries(old, list)) merged.set(messageId, old);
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

/** Where a reply or reaction on a quote stands with the agent. */
export type AnswerState =
  /** Queued, not yet echoed, or its turn is still running. */
  | "pending"
  /** The agent answered it: the card jumps there. */
  | "answered"
  /** Its turn ended with no message from the agent. */
  | "unanswered"
  /** A reaction chip with no prompt behind it in the chat (removed from the queue before it ran). */
  | "unsent";

/** One row of the card a quote's chip opens: one reply, or one reaction you sent. */
export interface QuoteCardEntry {
  id: string;
  kind: "reply" | "reaction";
  /** The reply's text, or the emoji. */
  text: string;
  /** Who reacted, when it was not you. */
  by?: string;
  sentAt?: Date;
  /** The agent's message answering it; set only when `state` is "answered". */
  responseId?: string;
  state: AnswerState;
}

function answerState(entry: { pending?: boolean; responseId?: string }): AnswerState {
  if (entry.pending) return "pending";
  return entry.responseId ? "answered" : "unanswered";
}

function entryOf(
  kind: QuoteCardEntry["kind"],
  entry: SentEntry,
  text: string,
  by: string | undefined,
): QuoteCardEntry {
  const state = answerState(entry);
  return {
    id: entry.id,
    kind,
    text,
    ...(by ? { by } : {}),
    ...(entry.sentAt ? { sentAt: entry.sentAt } : {}),
    ...(state === "answered" ? { responseId: entry.responseId } : {}),
    state,
  };
}

/**
 * The rows of a quote's card, newest first: your replies, and every time an emoji on the quote was
 * sent. `chips` are the reactions on the quote; `sent` the emoji prompts read from the chat
 * (`QuoteRepliesScan.reactions`) for the whole reply. A chip whose prompt is not in the chat still
 * gets a row, so hovering any chip explains it. A row not yet sent to the daemon counts as newest.
 */
export function quoteCardEntries(
  replies: readonly QuoteReply[],
  chips: readonly ReplyReaction[],
  sent: readonly QuoteReaction[],
): QuoteCardEntry[] {
  const rows = replies.map((reply) => entryOf("reply", reply, reply.text, undefined));
  const used = new Set<string>();
  for (const chip of chips) {
    const key = chip.anchor ? normalizeQuoteText(chip.anchor.quote) : undefined;
    const matches = sent.filter(
      (reaction) =>
        !used.has(reaction.id) &&
        reaction.emoji === chip.emoji &&
        normalizeQuoteText(reaction.quote) === key,
    );
    for (const reaction of matches) {
      used.add(reaction.id);
      rows.push(entryOf("reaction", reaction, chip.emoji, chip.by));
    }
    if (matches.length > 0) continue;
    rows.push({
      id: `chip:${chip.emoji}:${chip.anchor?.occurrence ?? 0}:${chip.anchor?.quote ?? ""}`,
      kind: "reaction",
      text: chip.emoji,
      ...(chip.by ? { by: chip.by } : {}),
      ...(chip.at ? { sentAt: chip.at } : {}),
      state: chip.pending ? "pending" : "unsent",
    });
  }
  const time = (row: QuoteCardEntry) => row.sentAt?.getTime() ?? Number.POSITIVE_INFINITY;
  return rows
    .map((row, index) => ({ row, index }))
    .sort((a, b) => time(b.row) - time(a.row) || b.index - a.index)
    .map(({ row }) => row);
}

/** Whether any row still waits for the agent. */
export function hasPendingEntry(entries: readonly QuoteCardEntry[]): boolean {
  return entries.some((entry) => entry.state === "pending");
}

const NO_REPLIES: readonly QuoteReply[] = [];
const NO_REACTIONS: readonly QuoteReaction[] = [];

/** Something the card can jump to: the agent's message answering a reply or a reaction. */
export interface QuoteJumpTarget {
  responseId?: string;
}

export interface AnswerQuote {
  sourceMessageId: string;
  reply: Pick<QuoteReply, "id" | "quote" | "text">;
}

/** The scan groups by source. Restore the order of quotes within each prompt for its answer. */
export function indexAnswerQuotes(
  replies: ReadonlyMap<string, QuoteReply[]>,
  reactions: ReadonlyMap<string, QuoteReaction[]>,
) {
  const answers = new Map<string, AnswerQuote[]>();
  for (const sources of [replies, reactions]) {
    for (const [sourceMessageId, entries] of sources) {
      for (const entry of entries) {
        if (!entry.responseId) continue;
        const group = answers.get(entry.responseId) ?? [];
        const reply =
          "text" in entry ? entry : { id: entry.id, quote: entry.quote, text: entry.emoji };
        group.push({ sourceMessageId, reply });
        answers.set(entry.responseId, group);
      }
    }
  }
  const position = (entry: AnswerQuote) => Number(entry.reply.id.split(":").at(-1));
  for (const group of answers.values()) group.sort((a, b) => position(a) - position(b));
  return answers;
}

export interface QuoteRepliesValue {
  answers?: ReadonlyMap<string, AnswerQuote[]>;
  jumpToOriginal?: (quote: AnswerQuote) => void;
  original?: { replyId: string; line: RefObject<View | null> } | null;
  /** Your replies, keyed by the agent reply they quote. */
  replies: ReadonlyMap<string, QuoteReply[]>;
  /** The emoji you sent on quotes, keyed the same way. */
  reactions?: ReadonlyMap<string, QuoteReaction[]>;
  /** Scroll the chat to the agent's answer to a reply or reaction. */
  jumpToReply: (target: QuoteJumpTarget) => void;
}

export const QuoteRepliesContext = createContext<QuoteRepliesValue | null>(null);

/** Your replies to quotes of the agent reply `messageId`. */
export function useQuoteReplies(messageId: string | undefined): readonly QuoteReply[] {
  const value = useContext(QuoteRepliesContext);
  return (messageId ? value?.replies.get(messageId) : undefined) ?? NO_REPLIES;
}

/** The emoji you sent on quotes of the agent reply `messageId`. */
export function useQuoteReactions(messageId: string | undefined): readonly QuoteReaction[] {
  const value = useContext(QuoteRepliesContext);
  return (messageId ? value?.reactions?.get(messageId) : undefined) ?? NO_REACTIONS;
}

/** Jumps to the answer to a reply or reaction; undefined outside a chat. */
export function useJumpToQuoteReply(): ((target: QuoteJumpTarget) => void) | undefined {
  return useContext(QuoteRepliesContext)?.jumpToReply;
}
