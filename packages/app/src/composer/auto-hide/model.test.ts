import { describe, expect, it } from "vitest";
import {
  finishComposerReveal,
  HIDE_SCROLL_DISTANCE,
  INITIAL_COMPOSER_AUTO_HIDE_STATE,
  observeTimelineScroll,
  requestComposerReveal,
  resolveReaderMovement,
  setComposerPin,
  type ComposerAutoHideState,
  type ComposerPin,
} from "./model";

const VIEWPORT = 700;
const CONTENT = 10_000;
const END = CONTENT - VIEWPORT;

function scrollTo(
  state: ComposerAutoHideState,
  offsetY: number,
  contentHeight = CONTENT,
): ComposerAutoHideState {
  return observeTimelineScroll(state, { offsetY, contentHeight, viewportHeight: VIEWPORT });
}

/** Scrolls through each offset in turn, as a gesture delivers them. */
function scrollThrough(state: ComposerAutoHideState, offsets: number[]): ComposerAutoHideState {
  return offsets.reduce((current, offset) => scrollTo(current, offset), state);
}

function pinned(...pins: ComposerPin[]): ComposerAutoHideState {
  return pins.reduce(
    (state, pin) => setComposerPin(state, pin, true),
    INITIAL_COMPOSER_AUTO_HIDE_STATE,
  );
}

function hiddenAt(offsetY: number): ComposerAutoHideState {
  const state = scrollThrough(INITIAL_COMPOSER_AUTO_HIDE_STATE, [END, END - 100, offsetY]);
  expect(state.visibility).toBe("hidden");
  return state;
}

describe("resolveReaderMovement", () => {
  it("counts a scroll toward the end as positive and away from it as negative", () => {
    expect(resolveReaderMovement({ offsetDelta: 30, endDistanceDelta: -30 })).toBe(30);
    expect(resolveReaderMovement({ offsetDelta: -30, endDistanceDelta: 30 })).toBe(-30);
  });

  it("ignores content that lands at the end below the reader", () => {
    expect(resolveReaderMovement({ offsetDelta: 0, endDistanceDelta: 400 })).toBe(0);
  });

  it("ignores the offset correction for history inserted above the reader", () => {
    expect(resolveReaderMovement({ offsetDelta: 2_000, endDistanceDelta: 0 })).toBe(0);
  });

  it("keeps only the scroll when content lands during it", () => {
    expect(resolveReaderMovement({ offsetDelta: -50, endDistanceDelta: 250 })).toBe(-50);
  });
});

describe("hiding", () => {
  it("stays shown for scrolls shorter than the hide distance", () => {
    const state = scrollThrough(INITIAL_COMPOSER_AUTO_HIDE_STATE, [END, END - 40, END - 89]);
    expect(state.visibility).toBe("shown");
  });

  it("hides after a short deliberate scroll away from the latest messages", () => {
    const state = scrollThrough(INITIAL_COMPOSER_AUTO_HIDE_STATE, [
      END,
      END - 30,
      END - 60,
      END - HIDE_SCROLL_DISTANCE,
    ]);
    expect(HIDE_SCROLL_DISTANCE).toBe(90);
    expect(state.visibility).toBe("hidden");
  });

  it("starts counting again after the reader moves back toward the latest messages", () => {
    const state = scrollThrough(INITIAL_COMPOSER_AUTO_HIDE_STATE, [
      END,
      END - 60,
      END - 55,
      END - 140,
    ]);
    expect(state.visibility).toBe("shown");
  });

  it("does not hide while output streams in below the reader", () => {
    const state = [CONTENT, CONTENT + 1_000, CONTENT + 3_000].reduce(
      (current, contentHeight) => scrollTo(current, END - 100, contentHeight),
      scrollTo(INITIAL_COMPOSER_AUTO_HIDE_STATE, END - 100),
    );
    expect(state.visibility).toBe("shown");
  });

  it("does not hide when older history loads above the reader", () => {
    const start = scrollThrough(INITIAL_COMPOSER_AUTO_HIDE_STATE, [END, END - 50]);
    const state = observeTimelineScroll(start, {
      offsetY: END - 50 + 4_000,
      contentHeight: CONTENT + 4_000,
      viewportHeight: VIEWPORT,
    });
    expect(state.visibility).toBe("shown");
    expect(state.awayDistance).toBe(50);
  });
});

describe("never hiding", () => {
  it.each<ComposerPin>(["focus", "draft", "dictation", "needs-input"])(
    "stays shown while pinned by %s",
    (pin) => {
      const state = scrollThrough(pinned(pin), [END, END - 800, END - 2_000, END - 3_000]);
      expect(state.visibility).toBe("shown");
    },
  );

  it("can hide again once every pin is released", () => {
    const released = setComposerPin(
      setComposerPin(pinned("focus", "draft"), "focus", false),
      "draft",
      false,
    );
    const state = scrollThrough(released, [END, END - 800]);
    expect(state.visibility).toBe("hidden");
  });

  it("does not count movement made while pinned", () => {
    const whilePinned = scrollThrough(pinned("focus"), [END, END - 650]);
    const released = setComposerPin(whilePinned, "focus", false);
    expect(scrollTo(released, END - 700).visibility).toBe("shown");
    expect(scrollTo(released, END - 740).visibility).toBe("hidden");
  });
});

describe("showing again", () => {
  it("reveals on a small scroll back toward the latest messages", () => {
    const state = scrollThrough(hiddenAt(END - 800), [END - 790, END - 770]);
    expect(state.visibility).toBe("revealing");
  });

  it("ignores a jitter or a settling fling smaller than the reveal distance", () => {
    const state = scrollThrough(hiddenAt(END - 800), [END - 790, END - 900, END - 895]);
    expect(state.visibility).toBe("hidden");
  });

  it("reveals on reaching the latest messages", () => {
    const state = scrollTo(hiddenAt(END - 800), END - 4);
    expect(state.visibility).toBe("revealing");
  });

  it("reveals when the agent needs input", () => {
    const state = setComposerPin(hiddenAt(END - 800), "needs-input", true);
    expect(state.visibility).toBe("revealing");
  });

  it("reveals when the pill asks for the composer", () => {
    expect(requestComposerReveal(hiddenAt(END - 800)).visibility).toBe("revealing");
  });

  it("lays the composer out again only when the slide finishes", () => {
    const revealing = requestComposerReveal(hiddenAt(END - 800));
    expect(finishComposerReveal(revealing).visibility).toBe("shown");
    expect(finishComposerReveal(hiddenAt(END - 800)).visibility).toBe("hidden");
  });

  it("hides again if the reader scrolls away during the slide", () => {
    const revealing = requestComposerReveal(hiddenAt(END - 800));
    const state = scrollThrough(revealing, [END - 1_200, END - 1_600]);
    expect(state.visibility).toBe("hidden");
  });
});
