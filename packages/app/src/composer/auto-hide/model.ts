/**
 * When the compact composer gets out of the way of reading.
 *
 * `shown` lays the composer out below the timeline. `hidden` and `revealing` float it over the
 * timeline while it slides out of and back into view, so the timeline keeps one size for the whole
 * motion and the reader's rows never move. `revealing` becomes `shown` when the slide finishes.
 */
export type ComposerVisibility = "shown" | "hidden" | "revealing";

/** Conditions under which the composer stays on screen. */
export type ComposerPin = "focus" | "draft" | "dictation" | "needs-input";

/** One scroll position of the timeline, in content pixels. */
export interface TimelineScrollSample {
  offsetY: number;
  contentHeight: number;
  viewportHeight: number;
}

export interface ComposerAutoHideState {
  visibility: ComposerVisibility;
  pins: ReadonlySet<ComposerPin>;
  /** Movement away from the latest messages since the reader last moved toward them. */
  awayDistance: number;
  /** Movement toward the latest messages since the reader last moved away. */
  towardDistance: number;
  last: { offsetY: number; distanceFromEnd: number } | null;
}

/**
 * A short deliberate scroll away from the latest messages hides the composer. Movement toward them
 * starts the count again, so a jitter or a settling fling never adds up to it.
 */
export const HIDE_SCROLL_DISTANCE = 90;
/** A short scroll back toward the latest messages brings the composer back. */
export const REVEAL_SCROLL_DISTANCE = 24;
/** The reader has reached the latest messages. */
export const AT_END_DISTANCE = 8;

export const INITIAL_COMPOSER_AUTO_HIDE_STATE: ComposerAutoHideState = {
  visibility: "shown",
  pins: new Set(),
  awayDistance: 0,
  towardDistance: 0,
  last: null,
};

function distanceFromEnd(sample: TimelineScrollSample): number {
  return sample.contentHeight - sample.viewportHeight - sample.offsetY;
}

/**
 * How far the reader moved, positive toward the latest messages.
 *
 * A scroll moves the offset and the distance from the end by the same amount. Content landing at
 * the end changes only the distance, and history inserted above the reader (with its offset
 * correction) changes only the offset, so neither counts as the reader moving.
 */
export function resolveReaderMovement(input: {
  offsetDelta: number;
  endDistanceDelta: number;
}): number {
  const towardEnd = input.offsetDelta;
  const closerToEnd = -input.endDistanceDelta;
  if (towardEnd === 0 || closerToEnd === 0 || Math.sign(towardEnd) !== Math.sign(closerToEnd)) {
    return 0;
  }
  return Math.sign(towardEnd) * Math.min(Math.abs(towardEnd), Math.abs(closerToEnd));
}

function reveal(state: ComposerAutoHideState): ComposerAutoHideState {
  if (state.visibility !== "hidden") return state;
  return { ...state, visibility: "revealing", awayDistance: 0, towardDistance: 0 };
}

export function observeTimelineScroll(
  state: ComposerAutoHideState,
  sample: TimelineScrollSample,
): ComposerAutoHideState {
  const endDistance = distanceFromEnd(sample);
  const last = { offsetY: sample.offsetY, distanceFromEnd: endDistance };
  if (!state.last) return { ...state, last };
  const movement = resolveReaderMovement({
    offsetDelta: sample.offsetY - state.last.offsetY,
    endDistanceDelta: endDistance - state.last.distanceFromEnd,
  });
  const next: ComposerAutoHideState = { ...state, last };
  if (endDistance <= AT_END_DISTANCE) {
    return reveal({ ...next, awayDistance: 0, towardDistance: 0 });
  }
  if (movement === 0) return next;
  if (movement > 0) {
    next.awayDistance = 0;
    next.towardDistance = state.towardDistance + movement;
    return next.towardDistance >= REVEAL_SCROLL_DISTANCE ? reveal(next) : next;
  }
  next.towardDistance = 0;
  next.awayDistance = state.awayDistance - movement;
  const canHide = state.visibility !== "hidden" && state.pins.size === 0;
  if (canHide && next.awayDistance >= HIDE_SCROLL_DISTANCE) {
    return { ...next, visibility: "hidden", awayDistance: 0 };
  }
  return next;
}

export function setComposerPin(
  state: ComposerAutoHideState,
  pin: ComposerPin,
  active: boolean,
): ComposerAutoHideState {
  if (state.pins.has(pin) === active) return state;
  const pins = new Set(state.pins);
  if (active) pins.add(pin);
  else pins.delete(pin);
  const next = { ...state, pins, awayDistance: 0 };
  return active ? reveal(next) : next;
}

/** The pill brings the composer back. */
export function requestComposerReveal(state: ComposerAutoHideState): ComposerAutoHideState {
  return reveal(state);
}

/** The slide back into view finished; the composer takes its place below the timeline again. */
export function finishComposerReveal(state: ComposerAutoHideState): ComposerAutoHideState {
  if (state.visibility !== "revealing") return state;
  return { ...state, visibility: "shown" };
}
