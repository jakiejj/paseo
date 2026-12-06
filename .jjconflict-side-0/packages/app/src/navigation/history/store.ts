import { createStore } from "zustand/vanilla";
import {
  EMPTY_NAVIGATION_HISTORY,
  findPlaceBeforeSettingsIndex,
  getCurrentNavigationPlace,
  isSameNavigationPlace,
  pushNavigationPlace,
  replaceCurrentNavigationPlace,
  traverseNavigationHistory,
  type NavigationDirection,
  type NavigationHistoryState,
  type NavigationPlace,
} from "./model";

/**
 * Redirects and startup restore move through several routes inside a frame or two.
 * A place is only recorded once the route has held still this long, so those hops
 * never become entries.
 */
export const NAVIGATION_SETTLE_MS = 250;

/**
 * How long after Back or Forward the next settled place is treated as where that
 * move landed instead of a new move.
 */
export const NAVIGATION_TRAVERSAL_LANDING_MS = 1500;

export interface NavigationHistoryStoreState {
  history: NavigationHistoryState;
}

interface NavigationHistoryTimers {
  now: () => number;
  setTimeout: (callback: () => void, ms: number) => unknown;
  clearTimeout: (handle: unknown) => void;
}

const defaultTimers: NavigationHistoryTimers = {
  now: () => Date.now(),
  setTimeout: (callback, ms) => setTimeout(callback, ms),
  clearTimeout: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>),
};

export function createNavigationHistoryStore(timers: NavigationHistoryTimers = defaultTimers) {
  const store = createStore<NavigationHistoryStoreState>(() => ({
    history: EMPTY_NAVIGATION_HISTORY,
  }));
  let pendingPlace: NavigationPlace | null = null;
  let pendingTimer: unknown = null;
  let traversalLandingDeadline: number | null = null;

  function setHistory(history: NavigationHistoryState) {
    if (history !== store.getState().history) {
      store.setState({ history });
    }
  }

  function commit(place: NavigationPlace) {
    const { history } = store.getState();
    const landing = traversalLandingDeadline !== null && timers.now() <= traversalLandingDeadline;
    traversalLandingDeadline = null;
    if (!landing) {
      setHistory(pushNavigationPlace(history, place));
      return;
    }
    const current = getCurrentNavigationPlace(history);
    if (current && isSameNavigationPlace(current, place)) return;
    setHistory(replaceCurrentNavigationPlace(history, place));
  }

  function flush() {
    if (pendingTimer !== null) {
      timers.clearTimeout(pendingTimer);
      pendingTimer = null;
    }
    const place = pendingPlace;
    pendingPlace = null;
    if (place) commit(place);
  }

  return {
    store,
    /** Reports where the user is now. `null` means a route that is not a place. */
    observe(place: NavigationPlace | null) {
      if (pendingTimer !== null) {
        timers.clearTimeout(pendingTimer);
        pendingTimer = null;
      }
      pendingPlace = place;
      if (!place) return;
      pendingTimer = timers.setTimeout(() => {
        pendingTimer = null;
        flush();
      }, NAVIGATION_SETTLE_MS);
    },
    /** Commits a place that has not settled yet, so Back starts from it. */
    flush,
    /**
     * Moves the pointer to the place before Settings and returns it, or null when
     * there is none. Settings entries stay ahead, so Forward returns to them.
     */
    exitSettings(isAvailable: (place: NavigationPlace) => boolean): NavigationPlace | null {
      flush();
      const { history } = store.getState();
      const index = findPlaceBeforeSettingsIndex(history, isAvailable);
      if (index === null) return null;
      setHistory({ entries: history.entries, index });
      traversalLandingDeadline = timers.now() + NAVIGATION_TRAVERSAL_LANDING_MS;
      return history.entries[index] ?? null;
    },
    /**
     * Moves the history pointer and returns the place to open, or null when there
     * is nowhere available to go.
     */
    traverse(
      direction: NavigationDirection,
      isAvailable: (place: NavigationPlace) => boolean,
    ): NavigationPlace | null {
      flush();
      const result = traverseNavigationHistory(store.getState().history, direction, isAvailable);
      setHistory(result.state);
      if (result.target) {
        traversalLandingDeadline = timers.now() + NAVIGATION_TRAVERSAL_LANDING_MS;
      }
      return result.target;
    },
  };
}

export type NavigationHistoryStore = ReturnType<typeof createNavigationHistoryStore>;

export const navigationHistoryStore = createNavigationHistoryStore();
