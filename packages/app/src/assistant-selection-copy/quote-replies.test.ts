import { describe, expect, it } from "vitest";
import type { StreamItem } from "@/types/stream";
import { appendQuoteReply, formatReactionReply } from "./quote";
import { deriveQuoteReplies, parseQuoteReplies, reuseQuoteReplies } from "./quote-replies";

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
  ({ kind: "user_message", id, text, timestamp: at, ...(sender ? { sender } : {}) }) as StreamItem;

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
      { id: "u1:0", quote: "falls back to the database", occurrence: 0, text: "Which database?" },
    ]);
  });

  it("collects several replies to one reply, in the order they were sent", () => {
    const replies = deriveQuoteReplies([
      assistant("m1", "Keep the cache small, because the cache is shared."),
      user("u1", appendQuoteReply("", "Keep the cache small", "How small?")),
      user("u2", appendQuoteReply("", "the cache is shared", "By whom?")),
    ]);
    expect(replies.get("m1")?.map((reply) => reply.text)).toEqual(["How small?", "By whom?"]);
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
    ];
    const first = deriveQuoteReplies(items);
    expect(reuseQuoteReplies(first, deriveQuoteReplies(items))).toBe(first);
    const grown = reuseQuoteReplies(
      first,
      deriveQuoteReplies([
        ...items,
        assistant("m2", "Because."),
        user("u2", appendQuoteReply("", "Because", "ok?")),
      ]),
    );
    expect(grown).not.toBe(first);
    expect(grown.get("m1")).toBe(first.get("m1"));
  });
});
