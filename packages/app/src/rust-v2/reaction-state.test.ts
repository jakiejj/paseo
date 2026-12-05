import { afterEach, describe, expect, it } from "vitest";
import {
  addPendingReaction,
  clearPendingReactions,
  dropPendingReaction,
  mergeReactions,
  pendingReactions,
} from "./reaction-state";

describe("mergeReactions", () => {
  it("is the daemon's chips when this device has none of its own", () => {
    const stored = ["👍"];
    expect(mergeReactions(stored, [])).toBe(stored);
    expect(mergeReactions(undefined, [])).toBeUndefined();
  });

  it("adds a tap the daemon has not sent back, after the daemon's chips", () => {
    expect(mergeReactions(["👍"], ["❓"])).toEqual(["👍", "❓"]);
    expect(mergeReactions(undefined, ["🤔"])).toEqual(["🤔"]);
  });

  it("shows an emoji once when the daemon's copy has arrived", () => {
    const stored = ["👍", "❓"];
    expect(mergeReactions(stored, ["❓"])).toBe(stored);
  });
});

describe("pending reactions", () => {
  afterEach(clearPendingReactions);

  it("add and drop are idempotent", () => {
    addPendingReaction("s", "a", "m", "👍");
    addPendingReaction("s", "a", "m", "👍");
    addPendingReaction("s", "a", "m", "❓");
    expect(pendingReactions("s", "a", "m")).toEqual(["👍", "❓"]);
    expect(pendingReactions("s", "a", "other")).toEqual([]);
    dropPendingReaction("s", "a", "m", "👍");
    dropPendingReaction("s", "a", "m", "👍");
    expect(pendingReactions("s", "a", "m")).toEqual(["❓"]);
    dropPendingReaction("s", "a", "m", "❓");
    expect(pendingReactions("s", "a", "m")).toEqual([]);
  });
});
