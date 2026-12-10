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
  /** Attachments in the composer, which fold away with it; the pill counts them. */
  attachmentCount: number;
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
  setAttachmentCount: (count: number) => void;
  /** The slide back into view finished. */
  finishReveal: () => void;
  /** Puts the composer back in place at once, for when auto-hide turns off. */
  reset: () => void;
  attachComposer: (target: ComposerAutoHideTarget) => () => void;
  /** The timeline's own return to the latest messages, the one its scroll-to-bottom button runs. */
  attachJumpToLatest: (jump: () => void) => () => void;
  revealAndJumpToLatest: () => void;
  revealAndFocus: () => void;
  revealAndDictate: () => void;
}

export function createComposerAutoHideStore(): ComposerAutoHideStore {
  let state: ComposerAutoHideState = INITIAL_COMPOSER_AUTO_HIDE_STATE;
  let snapshot: ComposerAutoHideSnapshot = {
    visibility: state.visibility,
    composerHeight: 0,
    attachmentCount: 0,
  };
  let target: ComposerAutoHideTarget | null = null;
  let jumpToLatest: (() => void) | null = null;
  const listeners = new Set<() => void>();

  function publish(next: ComposerAutoHideSnapshot) {
    if (
      next.visibility === snapshot.visibility &&
      next.composerHeight === snapshot.composerHeight &&
      next.attachmentCount === snapshot.attachmentCount
    ) {
      return;
    }
    snapshot = next;
    for (const listener of listeners) listener();
  }

  function apply(next: ComposerAutoHideState) {
    state = next;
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
    setAttachmentCount: (count) => publish({ ...snapshot, attachmentCount: count }),
    finishReveal: () => apply(finishComposerReveal(state)),
    reset: () => {
      apply({ ...INITIAL_COMPOSER_AUTO_HIDE_STATE, pins: state.pins });
    },
    attachComposer: (next) => {
      target = next;
      return () => {
        if (target === next) target = null;
      };
    },
    attachJumpToLatest: (next) => {
      jumpToLatest = next;
      return () => {
        if (jumpToLatest === next) jumpToLatest = null;
      };
    },
    // The jump starts at once and follows output from the end, as the scroll-to-bottom button does.
    // The composer slides back over the space the timeline keeps for it, and taking its place again
    // shrinks the timeline and that space together, so the end stays where it is.
    revealAndJumpToLatest: () => {
      jumpToLatest?.();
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
