import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { StreamItem, UserMessageItem } from "@/types/stream";
import {
  createPinnedPromptController,
  findVisibleRows,
  indexPromptRows,
  PINNED_PROMPT_LINGER_MS,
  resolvePinnedPrompt,
} from "./model";

const timestamp = new Date("2026-12-23T15:00:00Z");
const prompt = (id: string): UserMessageItem => ({
  kind: "user_message",
  id,
  text: `Text of ${id}`,
  timestamp,
});
const thought = (id: string): StreamItem => ({
  kind: "thought",
  id,
  text: id,
  timestamp,
  status: "ready",
});

describe("resolvePinnedPrompt", () => {
  const history = indexPromptRows([
    prompt("p1"),
    thought("a"),
    thought("b"),
    prompt("p2"),
    thought("c"),
  ]);
  const liveHead = indexPromptRows([thought("d"), prompt("p3"), thought("e")]);
  const pinned = (first: string, last: string) =>
    resolvePinnedPrompt({ history, liveHead, visible: { first, last } })?.id ?? null;

  it("pins the last prompt above the rows on screen", () => {
    expect(pinned("a", "b")).toBe("p1");
    expect(pinned("c", "c")).toBe("p2");
    expect(pinned("e", "e")).toBe("p3");
  });

  it("finds a history prompt from the live head", () => {
    expect(pinned("d", "d")).toBe("p2");
    expect(pinned("c", "d")).toBe("p2");
  });

  it("pins nothing while a prompt is on screen", () => {
    expect(pinned("p1", "a")).toBeNull();
    expect(pinned("b", "p2")).toBeNull();
    expect(pinned("p2", "c")).toBeNull();
    expect(pinned("d", "e")).toBeNull();
  });

  it("pins nothing without a prompt above or for unknown rows", () => {
    const promptless = indexPromptRows([thought("x"), thought("y")]);
    expect(
      resolvePinnedPrompt({ history: promptless, liveHead, visible: { first: "y", last: "y" } }),
    ).toBeNull();
    expect(pinned("gone", "c")).toBeNull();
    expect(resolvePinnedPrompt({ history, liveHead, visible: null })).toBeNull();
  });
});

describe("findVisibleRows", () => {
  const rows = [{ id: "a" }, { id: "b" }, { id: "c" }, { id: "d" }];
  const find = (viewportTop: number, viewportBottom: number) =>
    findVisibleRows({
      rows,
      startIndex: 0,
      topOf: (index) => index * 100,
      viewportTop,
      viewportBottom,
    });

  it("returns the first and last row on screen", () => {
    expect(find(50, 250)).toEqual({ first: "a", last: "c" });
    expect(find(120, 200)).toEqual({ first: "b", last: "b" });
    expect(find(350, 900)).toEqual({ first: "d", last: "d" });
  });

  it("drops a row with only a sliver left at the top", () => {
    expect(find(95, 180)).toEqual({ first: "b", last: "b" });
  });
});

describe("pinned prompt visibility", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  function mount() {
    const controller = createPinnedPromptController();
    controller.setPrompt(prompt("p1"));
    controller.noteScroll({ offsetY: 500, contentHeight: 2000, viewportHeight: 500 });
    return {
      controller,
      shown: () => controller.get()?.id ?? null,
      scrollTo: (offsetY: number, contentHeight = 2000) =>
        controller.noteScroll({ offsetY, contentHeight, viewportHeight: 500 }),
    };
  }

  it("shows while the reader scrolls and hides after they stop", () => {
    const { shown, scrollTo } = mount();
    expect(shown()).toBeNull();
    scrollTo(400);
    expect(shown()).toBe("p1");
    vi.advanceTimersByTime(PINNED_PROMPT_LINGER_MS - 1);
    scrollTo(300);
    vi.advanceTimersByTime(PINNED_PROMPT_LINGER_MS - 1);
    expect(shown()).toBe("p1");
    vi.advanceTimersByTime(1);
    expect(shown()).toBeNull();
  });

  it("stays while held and hides after release", () => {
    const { controller, shown, scrollTo } = mount();
    scrollTo(400);
    controller.setHeld(true);
    vi.advanceTimersByTime(PINNED_PROMPT_LINGER_MS * 3);
    expect(shown()).toBe("p1");
    controller.setHeld(false);
    vi.advanceTimersByTime(PINNED_PROMPT_LINGER_MS);
    expect(shown()).toBeNull();
  });

  it("ignores output scrolling the timeline and history landing above", () => {
    const { shown, scrollTo } = mount();
    scrollTo(600, 2100);
    expect(shown()).toBeNull();
  });
});
