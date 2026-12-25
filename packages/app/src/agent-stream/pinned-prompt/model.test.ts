import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { StreamItem, UserMessageItem } from "@/types/stream";
import {
  createPinnedPromptController,
  findLastRowAbove,
  indexPromptRows,
  PINNED_PROMPT_SOLID_MS,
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
    thought("start"),
    prompt("p1"),
    thought("a"),
    prompt("p2"),
    thought("b"),
  ]);
  const liveHead = indexPromptRows([thought("c"), prompt("p3"), thought("d")]);
  const pinned = (topRowId: string | null) => {
    const resolved = resolvePinnedPrompt({ history, liveHead, topRowId });
    return resolved && resolved.id;
  };

  it("pins the last prompt at or above the top row", () => {
    expect(pinned("p1")).toBe("p1");
    expect(pinned("a")).toBe("p1");
    expect(pinned("p2")).toBe("p2");
    expect(pinned("b")).toBe("p2");
    expect(pinned("d")).toBe("p3");
  });

  it("finds a history prompt from the live head", () => {
    expect(pinned("c")).toBe("p2");
  });

  it("pins nothing with no prompt above", () => {
    expect(pinned("start")).toBeNull();
    expect(pinned(null)).toBeNull();
  });

  it("leaves the choice open for a row that left the timeline", () => {
    expect(pinned("gone")).toBeUndefined();
  });
});

describe("findLastRowAbove", () => {
  const rows = [{ id: "a" }, { id: "b" }, { id: "c" }, { id: "d" }];
  const find = (startIndex: number, line: number) =>
    findLastRowAbove({ rows, startIndex, topOf: (index) => index * 100, line });

  it("finds the last row that starts above the line from any row", () => {
    for (const startIndex of [0, 1, 2, 3]) {
      expect(find(startIndex, 50)).toBe("a");
      expect(find(startIndex, 201)).toBe("c");
      expect(find(startIndex, 900)).toBe("d");
    }
  });

  it("leaves out a row that starts on the line", () => {
    expect(find(0, 200)).toBe("b");
    expect(find(0, 0)).toBeNull();
  });
});

describe("pinned prompt", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  function mount() {
    const controller = createPinnedPromptController();
    controller.setPrompt(prompt("p1"));
    controller.noteScroll({ offsetY: 500, contentHeight: 2000, viewportHeight: 500 });
    return {
      controller,
      isDimmed: () => controller.isDimmed(),
      scrollTo: (offsetY: number, contentHeight = 2000) =>
        controller.noteScroll({ offsetY, contentHeight, viewportHeight: 500 }),
    };
  }

  it("stays up, dimmed, while the reader is not scrolling", () => {
    const { controller, isDimmed } = mount();
    vi.advanceTimersByTime(PINNED_PROMPT_SOLID_MS * 10);
    expect(controller.get()?.id).toBe("p1");
    expect(isDimmed()).toBe(true);
  });

  it("turns solid while the reader scrolls and dims after they stop", () => {
    const { controller, isDimmed, scrollTo } = mount();
    scrollTo(400);
    expect(isDimmed()).toBe(false);
    vi.advanceTimersByTime(PINNED_PROMPT_SOLID_MS - 1);
    scrollTo(300);
    vi.advanceTimersByTime(PINNED_PROMPT_SOLID_MS - 1);
    expect(isDimmed()).toBe(false);
    vi.advanceTimersByTime(1);
    expect(isDimmed()).toBe(true);
    expect(controller.get()?.id).toBe("p1");
  });

  it("is solid while held and dims after release", () => {
    const { controller, isDimmed } = mount();
    controller.setHeld(true);
    vi.advanceTimersByTime(PINNED_PROMPT_SOLID_MS * 3);
    expect(isDimmed()).toBe(false);
    controller.setHeld(false);
    expect(isDimmed()).toBe(false);
    vi.advanceTimersByTime(PINNED_PROMPT_SOLID_MS);
    expect(isDimmed()).toBe(true);
  });

  it("stays dimmed while output scrolls the timeline", () => {
    const { isDimmed, scrollTo } = mount();
    scrollTo(600, 2100);
    expect(isDimmed()).toBe(true);
  });
});
