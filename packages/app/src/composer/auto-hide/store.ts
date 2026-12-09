import {
  finishComposerReveal,
  INITIAL_COMPOSER_AUTO_HIDE_STATE,
  observeTimelineScroll,
  requestComposerReveal,
  setComposerPin,
  type ComposerAutoHideState,
  type ComposerPin,
  type ComposerVisibility,
  type TimelineScrollSample,
} from "./model";

/** What the pill asks of the composer it brings back. */
export interface ComposerAutoHideTarget {
  focus: () => void;
  startDictation: () => void;
}

export interface ComposerAutoHideSnapshot {
  visibility: ComposerVisibility;
  /** The composer slot's laid-out height; the timeline reserves it while the composer floats. */
  composerHeight: number;
}

/**
 * One chat's composer visibility. The timeline reports its scroll, the composer reports what pins
 * it, and the pill brings it back. Everything that lays out or draws differently while the
 * composer floats reads the same snapshot, so the floating layout and the timeline's reserved
 * space land in one commit.
 */
export interface ComposerAutoHideStore {
  getSnapshot: () => ComposerAutoHideSnapshot;
  subscribe: (listener: () => void) => () => void;
  observeScroll: (sample: TimelineScrollSample) => void;
  setPin: (pin: ComposerPin, active: boolean) => void;
  setComposerHeight: (height: number) => void;
  /** The slide back into view finished. */
  finishReveal: () => void;
  /** Puts the composer back in place at once, for when auto-hide turns off. */
  reset: () => void;
  attachComposer: (target: ComposerAutoHideTarget) => () => void;
  revealAndJumpToLatest: () => void;
  revealAndFocus: () => void;
  revealAndDictate: () => void;
}

export function createComposerAutoHideStore(input: {
  jumpToLatest: () => void;
  /** Runs after the composer is laid out below the timeline again. */
  afterLayout: (run: () => void) => void;
}): ComposerAutoHideStore {
  let state: ComposerAutoHideState = INITIAL_COMPOSER_AUTO_HIDE_STATE;
  let snapshot: ComposerAutoHideSnapshot = { visibility: state.visibility, composerHeight: 0 };
  let target: ComposerAutoHideTarget | null = null;
  let afterReveal: (() => void) | null = null;
  const listeners = new Set<() => void>();

  function publish(next: ComposerAutoHideSnapshot) {
    if (
      next.visibility === snapshot.visibility &&
      next.composerHeight === snapshot.composerHeight
    ) {
      return;
    }
    snapshot = next;
    for (const listener of listeners) listener();
  }

  function apply(next: ComposerAutoHideState) {
    state = next;
    if (state.visibility === "hidden") afterReveal = null;
    publish({ ...snapshot, visibility: state.visibility });
  }

  function reveal() {
    apply(requestComposerReveal(state));
  }

  return {
    getSnapshot: () => snapshot,
    subscribe: (listener) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    observeScroll: (sample) => apply(observeTimelineScroll(state, sample)),
    setPin: (pin, active) => apply(setComposerPin(state, pin, active)),
    setComposerHeight: (height) => {
      if (height > 0) publish({ ...snapshot, composerHeight: height });
    },
    finishReveal: () => {
      apply(finishComposerReveal(state));
      if (state.visibility !== "shown" || !afterReveal) return;
      const run = afterReveal;
      afterReveal = null;
      input.afterLayout(run);
    },
    reset: () => {
      afterReveal = null;
      apply({ ...INITIAL_COMPOSER_AUTO_HIDE_STATE, pins: state.pins });
    },
    attachComposer: (next) => {
      target = next;
      return () => {
        if (target === next) target = null;
      };
    },
    // The jump waits for the composer to take its place again: the timeline shrinks while it is
    // detached, which moves nothing, and only then scrolls to the end.
    revealAndJumpToLatest: () => {
      if (state.visibility === "shown") {
        input.jumpToLatest();
        return;
      }
      afterReveal = input.jumpToLatest;
      reveal();
    },
    revealAndFocus: () => {
      reveal();
      target?.focus();
    },
    revealAndDictate: () => {
      reveal();
      target?.startDictation();
    },
  };
}
