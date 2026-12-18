import { describe, expect, it } from "vitest";
import type { ReplyReaction, StreamItem, UserMessageImageAttachment } from "@/types/stream";
import { appendQuoteReply, formatReactionReply } from "./quote";
import {
  deriveQuoteReplies,
  indexAnswerQuotes,
  hasPendingReply,
  quoteCardEntries,
  quoteReplyChipLabel,
  parseQuoteReplies,
  reuseIdSet,
  reuseQuoteReplies,
  scanQuoteReplies,
} from "./quote-replies";

type UserItem = Extract<StreamItem, { kind: "user_message" }>;
const at = new Date(0);
const assistant = (
  messageId: string,
  text: string,
  reactions?: { emoji: string; anchor?: { quote: string; occurrence: number } }[],
): StreamItem => ({
  kind: "assistant_message",
  id: `a-${messageId}`,
  messageId,
  text,
  timestamp: at,
  reactions,
});
const user = (id: string, text: string, sender?: unknown): StreamItem =>
  ({
    kind: "user_message",
    id,
    text,
    timestamp: at,
    timelineCursor: { epoch: "e", seq: 1 },
    ...(sender ? { sender } : {}),
  }) as StreamItem;
const inTurn = (item: StreamItem, turnId: string): StreamItem => ({ ...item, turnId });

describe("parseQuoteReplies", () => {
  it("reads the quote and the reply the composer wrote", () => {
    const prompt = appendQuoteReply("", "the cache is **small**\nand shared", "Why shared?");
    expect(parseQuoteReplies(prompt)).toEqual([
      { quote: "the cache is **small**\nand shared", reply: "Why shared?" },
    ]);
  });

  it("reads stacked quotes in order and ignores text before the first quote", () => {
    const prompt = appendQuoteReply(
      appendQuoteReply("Two things.", "first", "one"),
      "second",
      "two",
    );
    expect(parseQuoteReplies(prompt)).toEqual([
      { quote: "first", reply: "one" },
      { quote: "second", reply: "two" },
    ]);
    expect(parseQuoteReplies("No quote here")).toEqual([]);
  });
});

describe("deriveQuoteReplies", () => {
  it("files a reply under the newest earlier reply that has the quote, matching rendered text", () => {
    const replies = deriveQuoteReplies([
      assistant("m1", "The cache is read first."),
      assistant("m2", "A miss falls back to the **database**."),
      user("u1", appendQuoteReply("", "falls back to the database", "Which database?")),
      assistant("m3", "Postgres."),
    ]);
    expect([...replies.keys()]).toEqual(["m2"]);
    expect(replies.get("m2")).toEqual([
      {
        id: "u1:0",
        promptId: "u1",
        quote: "falls back to the database",
        occurrence: 0,
        text: "Which database?",
        sentAt: at,
        responseId: "a-m3",
      },
    ]);
  });

  it("collects several replies to one reply, in the order they were sent", () => {
    const replies = deriveQuoteReplies([
      assistant("m1", "Keep the cache small, because the cache is shared."),
      user("u1", appendQuoteReply("", "Keep the cache small", "How small?")),
      user("u2", appendQuoteReply("", "the cache is shared", "By whom?")),
    ]);
    expect(replies.get("m1")?.map((reply) => reply.text)).toEqual(["How small?", "By whom?"]);
    // The list shows them newest first.
    expect(quoteCardEntries(replies.get("m1") ?? [], [], []).map((row) => row.id)).toEqual([
      "u2:0",
      "u1:0",
    ]);
  });

  it("leaves out reactions, bare quotes, agent messages and quotes no reply has", () => {
    const replies = deriveQuoteReplies([
      assistant("m1", "The cache is read first.", [
        { emoji: "🎉", anchor: { quote: "read first", occurrence: 0 } },
      ]),
      user("u1", formatReactionReply("The cache", "👍")),
      user("u2", formatReactionReply("read first", "🎉")),
      user("u3", appendQuoteReply("", "The cache", "")),
      user("u4", appendQuoteReply("", "The cache", "From another agent"), { agentId: "x" }),
      user("u5", appendQuoteReply("", "not in any reply", "Lost")),
    ]);
    expect(replies.size).toBe(0);
  });

  it("does not look at replies sent after the prompt", () => {
    const replies = deriveQuoteReplies([
      user("u1", appendQuoteReply("", "later text", "Too early")),
      assistant("m1", "later text"),
    ]);
    expect(replies.size).toBe(0);
  });
});

describe("reuseQuoteReplies", () => {
  it("keeps the previous map and lists while nothing changed", () => {
    const items = [
      assistant("m1", "The cache is read first."),
      user("u1", appendQuoteReply("", "read first", "Why?")),
      assistant("m2", "Because."),
    ];
    const first = deriveQuoteReplies(items);
    expect(reuseQuoteReplies(first, deriveQuoteReplies(items))).toBe(first);
    const grown = reuseQuoteReplies(
      first,
      deriveQuoteReplies([...items, user("u2", appendQuoteReply("", "Because", "ok?"))]),
    );
    expect(grown).not.toBe(first);
    expect(grown.get("m1")).toBe(first.get("m1"));
  });
});

describe("scanQuoteReplies hiding", () => {
  const source = assistant("m1", "Keep the cache small, because the cache is shared.");

  it("leaves a prompt of only quote replies out of the chat", () => {
    const scan = scanQuoteReplies([
      source,
      user("u1", appendQuoteReply("", "the cache is shared", "By whom?")),
      user(
        "u2",
        appendQuoteReply(
          appendQuoteReply("", "Keep the cache small", "How small?"),
          "the cache is shared",
          "Why?",
        ),
      ),
    ]);
    expect([...scan.hiddenPromptIds]).toEqual(["u1", "u2"]);
    expect(scan.replies.get("m1")?.map((reply) => reply.text)).toEqual([
      "By whom?",
      "How small?",
      "Why?",
    ]);
  });

  it("hides a reaction prompt, which its emoji chip already shows", () => {
    const scan = scanQuoteReplies([
      source,
      user("u1", formatReactionReply("the cache is shared", "👍")),
    ]);
    expect([...scan.hiddenPromptIds]).toEqual(["u1"]);
    expect(scan.replies.size).toBe(0);
  });

  it("records when each emoji was sent on a quote, and the agent's answer to it", () => {
    const scan = scanQuoteReplies(
      [
        inTurn(source, "t0"),
        inTurn(user("u1", formatReactionReply("the cache is shared", "👍")), "t1"),
        { ...assistant("m2", "Glad it helps."), turnId: "t1" },
        inTurn(user("u2", formatReactionReply("the cache is shared", "❓")), "t2"),
      ],
      {
        activeTurnId: "t2",
        queued: [
          { id: "q1", text: formatReactionReply("the cache is shared", "👍"), created_at: 9 },
        ],
      },
    );
    expect(scan.replies.size).toBe(0);
    expect(
      scan.reactions.get("m1")?.map(({ id, emoji, responseId, pending }) => ({
        id,
        emoji,
        responseId,
        pending,
      })),
    ).toEqual([
      { id: "u1:0", emoji: "👍", responseId: "a-m2", pending: undefined },
      { id: "u2:0", emoji: "❓", responseId: undefined, pending: true },
      { id: "queued:q1:0", emoji: "👍", responseId: undefined, pending: true },
    ]);
  });

  it("keeps a prompt in the chat when any of it would have nowhere to show", () => {
    const withImage = {
      ...(user("u3", appendQuoteReply("", "the cache is shared", "See this")) as UserItem),
      images: [{} as UserMessageImageAttachment],
    };
    const scan = scanQuoteReplies([
      source,
      // Text before the first quote.
      user("u1", appendQuoteReply("Also, a question.", "the cache is shared", "By whom?")),
      // A bare quote with no reply.
      user("u2", appendQuoteReply("", "the cache is shared", "")),
      withImage,
      // A quote no earlier reply has, next to one that resolves.
      user(
        "u4",
        appendQuoteReply(
          appendQuoteReply("", "not in any reply", "Lost"),
          "the cache is shared",
          "Found",
        ),
      ),
      // Another agent's message.
      user("u5", appendQuoteReply("", "the cache is shared", "From an agent"), { agentId: "x" }),
    ]);
    expect(scan.hiddenPromptIds.size).toBe(0);
    // A visible prompt still lists its resolved replies on the chip.
    expect(scan.replies.get("m1")?.map((reply) => reply.promptId)).toEqual(["u1", "u3", "u4"]);
  });

  it("links each reply to the agent's first message answering it", () => {
    const scan = scanQuoteReplies([
      inTurn(source, "t0"),
      inTurn(user("u1", appendQuoteReply("", "the cache is shared", "By whom?")), "t1"),
      { ...assistant("m2", "Other turn"), turnId: "t0" },
      { ...assistant("m3", "Every worker."), turnId: "t1" },
      { ...assistant("m4", "And more."), turnId: "t1" },
    ]);
    expect(scan.replies.get("m1")?.[0]).toMatchObject({ promptId: "u1", responseId: "a-m3" });
    expect(scan.replies.get("m1")?.[0]?.pending).toBeUndefined();
  });

  it("waits for echoed steers and skips output from the previous model call", () => {
    const steer = (id: string, text: string): UserItem => ({
      ...(user(id, appendQuoteReply("", "the cache is shared", text)) as UserItem),
      steered: true,
      steerId: id,
    });
    const rows = [
      source,
      steer("s1", "where is it"),
      assistant("late", "Still streaming"),
      steer("s2", "how big?"),
    ];
    const pending = scanQuoteReplies(rows);
    expect(indexAnswerQuotes(pending.replies, pending.reactions).size).toBe(0);
    const answer = { ...assistant("answer", "In the shared folder"), answerToSteers: ["s1", "s2"] };
    const scan = scanQuoteReplies([...rows, answer, assistant("later", "More")]);
    expect(scan.replies.get("m1")?.map((reply) => reply.responseId)).toEqual([
      "a-answer",
      "a-answer",
    ]);
    const raced = scanQuoteReplies([source, answer, steer("s1", "where is it")]);
    expect(raced.replies.get("m1")?.[0]?.responseId).toBe("a-answer");
  });

  it("marks replies pending while unsent, running or queued", () => {
    const unsent = { ...user("u1", appendQuoteReply("", "Keep the cache small", "How small?")) };
    delete (unsent as { timelineCursor?: unknown }).timelineCursor;
    const scan = scanQuoteReplies(
      [
        source,
        unsent,
        inTurn(user("u2", appendQuoteReply("", "the cache is shared", "By whom?")), "t2"),
      ],
      {
        activeTurnId: "t2",
        queued: [
          {
            id: "q1",
            text: appendQuoteReply("", "the cache is shared", "Later?"),
            created_at: 5000,
          },
          { id: "q2", text: "No quote" },
        ],
      },
    );
    const replies = scan.replies.get("m1") ?? [];
    expect(replies.map((reply) => [reply.id, reply.pending])).toEqual([
      ["u1:0", true],
      ["u2:0", true],
      ["queued:q1:0", true],
    ]);
    expect(hasPendingReply(replies)).toBe(true);
    expect(replies[2]?.sentAt).toEqual(new Date(5000));
    expect(replies.every((reply) => reply.responseId === undefined)).toBe(true);
    // A queued prompt is not in the chat yet, so there is nothing to hide.
    expect([...scan.hiddenPromptIds]).toEqual(["u1", "u2"]);
  });

  it("settles once the turn ends", () => {
    const items = [
      source,
      inTurn(user("u1", appendQuoteReply("", "the cache is shared", "By whom?")), "t1"),
      { ...assistant("m2", "Every worker."), turnId: "t1" },
    ];
    const running = scanQuoteReplies(items, { activeTurnId: "t1" }).replies.get("m1") ?? [];
    const done = scanQuoteReplies(items, { activeTurnId: null }).replies.get("m1") ?? [];
    expect(hasPendingReply(running)).toBe(true);
    expect(hasPendingReply(done)).toBe(false);
    expect(reuseQuoteReplies(new Map([["m1", running]]), new Map([["m1", done]])).get("m1")).toBe(
      done,
    );
  });
});

describe("reuseIdSet", () => {
  it("keeps the previous set while the ids are the same", () => {
    const first = new Set(["a", "b"]);
    expect(reuseIdSet(first, new Set(["b", "a"]))).toBe(first);
    const grown = new Set(["a", "b", "c"]);
    expect(reuseIdSet(first, grown)).toBe(grown);
    expect(reuseIdSet(null, first)).toBe(first);
  });
});

describe("quoteReplyChipLabel", () => {
  it("shows 💬 for one reply and adds the count for more", () => {
    const one = deriveQuoteReplies([
      assistant("m1", "The cache is read first."),
      user("u1", appendQuoteReply("", "read first", "Why?")),
    ]).get("m1")!;
    expect(quoteReplyChipLabel(one)).toBe("💬");
    expect(quoteReplyChipLabel([...one, ...one])).toBe("💬 2");
  });
});

describe("quoteCardEntries", () => {
  const quote = "the cache is shared";
  const chip = (emoji: string, extra: Partial<ReplyReaction> = {}): ReplyReaction => ({
    emoji,
    anchor: { quote, occurrence: 0 },
    ...extra,
  });
  const minute = (n: number) => new Date(2026, 11, 9, 10, n);

  it("lists replies and every sent emoji newest first, with where each stands", () => {
    const rows = quoteCardEntries(
      [
        {
          id: "u1:0",
          promptId: "u1",
          quote,
          occurrence: 0,
          text: "Why?",
          sentAt: minute(1),
          responseId: "a1",
        },
      ],
      [chip("👍", { by: "laptop", at: minute(2) }), chip("❓", { at: minute(4) })],
      [
        { id: "u2:0", promptId: "u2", quote, emoji: "👍", sentAt: minute(2), responseId: "a2" },
        // Sent again later: the chip stays one, the card shows both.
        { id: "u3:0", promptId: "u3", quote, emoji: "👍", sentAt: minute(3) },
        { id: "u4:0", promptId: "u4", quote, emoji: "❓", sentAt: minute(4), pending: true },
        // Another quote's emoji is not this card's.
        { id: "u5:0", promptId: "u5", quote: "other", emoji: "👍", sentAt: minute(5) },
      ],
    );
    expect(
      rows.map(({ id, kind, text, by, state, responseId }) => ({
        id,
        kind,
        text,
        by,
        state,
        responseId,
      })),
    ).toEqual([
      {
        id: "u4:0",
        kind: "reaction",
        text: "❓",
        by: undefined,
        state: "pending",
        responseId: undefined,
      },
      {
        id: "u3:0",
        kind: "reaction",
        text: "👍",
        by: "laptop",
        state: "unanswered",
        responseId: undefined,
      },
      {
        id: "u2:0",
        kind: "reaction",
        text: "👍",
        by: "laptop",
        state: "answered",
        responseId: "a2",
      },
      {
        id: "u1:0",
        kind: "reply",
        text: "Why?",
        by: undefined,
        state: "answered",
        responseId: "a1",
      },
    ]);
  });

  it("explains a chip whose emoji never reached the agent, and one still being added", () => {
    const rows = quoteCardEntries(
      [],
      [chip("👍", { at: minute(1) }), chip("🎉", { pending: true })],
      [],
    );
    expect(rows.map(({ text, state, sentAt }) => ({ text, state, sentAt }))).toEqual([
      // Not stored yet: no time, so it counts as newest.
      { text: "🎉", state: "pending", sentAt: undefined },
      { text: "👍", state: "unsent", sentAt: minute(1) },
    ]);
    expect(rows.every((row) => row.responseId === undefined)).toBe(true);
  });

  it("matches a sent emoji to its chip whatever the quote's line breaks", () => {
    const rows = quoteCardEntries(
      [],
      [{ emoji: "👍", anchor: { quote: "the cache\nis shared", occurrence: 0 } }],
      [
        {
          id: "u1:0",
          promptId: "u1",
          quote: "the cache is  shared",
          emoji: "👍",
          responseId: "a1",
        },
      ],
    );
    expect(rows).toMatchObject([{ id: "u1:0", state: "answered", responseId: "a1" }]);
  });
});

it("links the first answer to the matching sources in prompt order including reactions", () => {
  const { replies, reactions } = scanQuoteReplies([
    assistant("one", "First passage"),
    assistant("two", "Second passage"),
    inTurn(
      user(
        "u:1",
        "> Second passage\n\nWhy?\n\n> First passage\n\nWhen?\n\n> Second passage\n\nHow?\n\n> First passage\n\n👍",
      ),
      "t",
    ),
    inTurn(assistant("answer", "Answer"), "t"),
    inTurn(assistant("followup", "More"), "t"),
    inTurn(user("pending", "> First passage\n\nLater?"), "later"),
  ]);
  const answers = indexAnswerQuotes(replies, reactions);
  expect([...answers.keys()]).toEqual(["a-answer"]);
  expect(
    answers.get("a-answer")?.map(({ sourceMessageId, reply }) => [sourceMessageId, reply.text]),
  ).toEqual([
    ["two", "Why?"],
    ["one", "When?"],
    ["two", "How?"],
    ["one", "👍"],
  ]);
});
