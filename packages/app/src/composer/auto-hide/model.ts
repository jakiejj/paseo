/**
 * When the compact composer gets out of the way of reading.
 *
 * `shown` lays the composer out below the timeline. `hidden` floats it over its reserved
 * space at the end of the timeline, where it moves with the scroll. `revealing` slides it back
 * into place for an explicit action while reading older messages.
 */
export type ComposerVisibility = "shown" | "hidden" | "revealing";

/** Conditions under which the composer stays on screen. */
export type ComposerPin = "focus" | "dictation" | "needs-input";

/** One scroll position of the timeline, in content pixels. */
export interface TimelineScrollSample {
  offsetY: number;
  contentHeight: number;
  viewportHeight: number;
}

export interface ComposerAutoHideState {
  visibility: ComposerVisibility;
  pins: ReadonlySet<ComposerPin>;
  last: { offsetY: number; distanceFromEnd: number } | null;
}

/** The reader has reached the latest messages. */
export const AT_END_DISTANCE = 8;

export const INITIAL_COMPOSER_AUTO_HIDE_STATE: ComposerAutoHideState = {
  visibility: "shown",
  pins: new Set(),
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
  return { ...state, visibility: "revealing" };
}

export function observeTimelineScroll(
  state: ComposerAutoHideState,
  sample: TimelineScrollSample,
): ComposerAutoHideState {
  const endDistance = distanceFromEnd(sample);
  const last = { offsetY: sample.offsetY, distanceFromEnd: endDistance };
  const next = { ...state, last };
  if (endDistance <= AT_END_DISTANCE) {
    return state.visibility === "hidden" ? { ...next, visibility: "shown" } : next;
  }
  if (state.pins.size > 0 || state.visibility === "hidden") return next;

  const movement = state.last
    ? resolveReaderMovement({
        offsetDelta: sample.offsetY - state.last.offsetY,
        endDistanceDelta: endDistance - state.last.distanceFromEnd,
      })
    : 0;
  return movement < 0 ? { ...next, visibility: "hidden" } : next;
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
  const next = { ...state, pins };
  if (active) return reveal(next);
  return pins.size === 0 && state.last && state.last.distanceFromEnd > AT_END_DISTANCE
    ? { ...next, visibility: "hidden" }
    : next;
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
