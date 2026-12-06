import { afterEach, describe, expect, it } from "vitest";
import type { ReplyReaction } from "@/types/stream";
import {
  addPendingReaction,
  clearPendingReactions,
  dropPendingReaction,
  mergeReactions,
  pendingReactions,
} from "./reaction-state";

const thumbsUp: ReplyReaction = { emoji: "👍" };
const question: ReplyReaction = { emoji: "❓" };
const thumbsDownOnCache: ReplyReaction = {
  emoji: "👎",
  anchor: { quote: "the cache", occurrence: 1 },
};

describe("mergeReactions", () => {
  it("is the daemon's chips when this device has none of its own", () => {
    const stored = [thumbsUp];
    expect(mergeReactions(stored, [])).toBe(stored);
    expect(mergeReactions(undefined, [])).toBeUndefined();
  });

  it("adds a tap the daemon has not sent back, after the daemon's chips", () => {
    expect(mergeReactions([thumbsUp], [question])).toEqual([thumbsUp, question]);
    expect(mergeReactions(undefined, [question])).toEqual([question]);
  });

  it("shows a chip once when the daemon's copy has arrived", () => {
    const stored = [thumbsUp, question];
    expect(mergeReactions(stored, [question])).toBe(stored);
  });

  it("keeps the same emoji on another span as a chip of its own", () => {
    const stored = [thumbsDownOnCache];
    expect(
      mergeReactions(stored, [{ emoji: "👎", anchor: { quote: "the cache", occurrence: 0 } }]),
    ).toEqual([thumbsDownOnCache, { emoji: "👎", anchor: { quote: "the cache", occurrence: 0 } }]);
    expect(mergeReactions(stored, [{ emoji: "👎" }])).toEqual([thumbsDownOnCache, { emoji: "👎" }]);
  });
});

describe("pending reactions", () => {
  afterEach(clearPendingReactions);

  it("add and drop are idempotent", () => {
    addPendingReaction("s", "a", "m", thumbsUp);
    addPendingReaction("s", "a", "m", thumbsUp);
    addPendingReaction("s", "a", "m", question);
    expect(pendingReactions("s", "a", "m")).toEqual([thumbsUp, question]);
    expect(pendingReactions("s", "a", "other")).toEqual([]);
    dropPendingReaction("s", "a", "m", thumbsUp);
    dropPendingReaction("s", "a", "m", thumbsUp);
    expect(pendingReactions("s", "a", "m")).toEqual([question]);
    dropPendingReaction("s", "a", "m", question);
    expect(pendingReactions("s", "a", "m")).toEqual([]);
  });

  it("keeps a tap on a span apart from the same emoji on the whole reply", () => {
    addPendingReaction("s", "a", "m", thumbsUp);
    addPendingReaction("s", "a", "m", { emoji: "👍", anchor: { quote: "x", occurrence: 0 } });
    expect(pendingReactions("s", "a", "m")).toHaveLength(2);
    dropPendingReaction("s", "a", "m", { emoji: "👍", anchor: { quote: "x", occurrence: 0 } });
    expect(pendingReactions("s", "a", "m")).toEqual([thumbsUp]);
  });
});
