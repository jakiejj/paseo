import {
  parseHostWorkspaceRouteFromPathname,
  parseServerIdFromPathname,
} from "@/utils/host-routes";

/**
 * A place the user can go Back or Forward to. A workspace place names the focused
 * tab, so switching tabs inside a workspace is a move like switching workspaces.
 * A screen place is an app-wide route such as Settings, Sessions or a plugin screen.
 */
export type NavigationPlace =
  | { kind: "workspace"; serverId: string; workspaceId: string; tabId: string | null }
  | { kind: "screen"; pathname: string; serverId: string | null };

export interface NavigationHistoryState {
  entries: readonly NavigationPlace[];
  /** Index of the current place, or -1 while the history is empty. */
  index: number;
}

export interface NavigationTraversal {
  state: NavigationHistoryState;
  target: NavigationPlace | null;
}

export type NavigationDirection = "back" | "forward";

export const NAVIGATION_HISTORY_LIMIT = 50;

export const EMPTY_NAVIGATION_HISTORY: NavigationHistoryState = { entries: [], index: -1 };

export function isSameNavigationPlace(a: NavigationPlace, b: NavigationPlace): boolean {
  if (a.kind === "workspace" && b.kind === "workspace") {
    return a.serverId === b.serverId && a.workspaceId === b.workspaceId && a.tabId === b.tabId;
  }
  if (a.kind === "screen" && b.kind === "screen") {
    return a.pathname === b.pathname;
  }
  return false;
}

function isSameWorkspace(a: NavigationPlace, b: NavigationPlace): boolean {
  return (
    a.kind === "workspace" &&
    b.kind === "workspace" &&
    a.serverId === b.serverId &&
    a.workspaceId === b.workspaceId
  );
}

export function getCurrentNavigationPlace(state: NavigationHistoryState): NavigationPlace | null {
  return state.entries[state.index] ?? null;
}

/**
 * Records a move to `place`. Forward entries are dropped, a repeat of the current
 * place is ignored, and the oldest entries fall off past the limit.
 */
export function pushNavigationPlace(
  state: NavigationHistoryState,
  place: NavigationPlace,
  limit: number = NAVIGATION_HISTORY_LIMIT,
): NavigationHistoryState {
  const current = getCurrentNavigationPlace(state);
  if (current && isSameNavigationPlace(current, place)) {
    return state;
  }
  // A workspace opens before its layout knows the focused tab. Learning the tab
  // later is the same visit, not a second one.
  if (current && current.kind === "workspace" && current.tabId === null) {
    if (isSameWorkspace(current, place)) {
      return replaceCurrentNavigationPlace(state, place);
    }
  }
  const kept = state.entries.slice(0, state.index + 1);
  kept.push(place);
  const overflow = Math.max(0, kept.length - limit);
  const entries = overflow > 0 ? kept.slice(overflow) : kept;
  return { entries, index: entries.length - 1 };
}

/** Replaces the current entry, for when a Back or Forward landed somewhere else. */
export function replaceCurrentNavigationPlace(
  state: NavigationHistoryState,
  place: NavigationPlace,
): NavigationHistoryState {
  if (state.index < 0) {
    return pushNavigationPlace(state, place);
  }
  const entries = [...state.entries];
  entries[state.index] = place;
  return { entries, index: state.index };
}

/**
 * Settings is a place you step into from somewhere else, so Back always leaves it:
 * with nothing earlier in the history it goes to the last workspace.
 */
export function isSettingsPathname(pathname: string): boolean {
  return pathname === "/settings" || pathname.startsWith("/settings/");
}

export function isSettingsNavigationPlace(place: NavigationPlace | null): boolean {
  return place?.kind === "screen" && isSettingsPathname(place.pathname);
}

/**
 * Index of the nearest place at or before the current one that is not Settings and
 * is available, or null when there is none. Exit from Settings goes there.
 */
export function findPlaceBeforeSettingsIndex(
  state: NavigationHistoryState,
  isAvailable: (place: NavigationPlace) => boolean,
): number | null {
  for (let candidate = state.index; candidate >= 0; candidate -= 1) {
    const place = state.entries[candidate];
    if (place && !isSettingsNavigationPlace(place) && isAvailable(place)) return candidate;
  }
  return null;
}

export function canGoBackFromNavigationPlace(state: NavigationHistoryState): boolean {
  return (
    canTraverseNavigationHistory(state, "back") ||
    isSettingsNavigationPlace(getCurrentNavigationPlace(state))
  );
}

export function canTraverseNavigationHistory(
  state: NavigationHistoryState,
  direction: NavigationDirection,
): boolean {
  if (state.index < 0) return false;
  return direction === "back" ? state.index > 0 : state.index < state.entries.length - 1;
}

/**
 * Moves one available place Back or Forward. Stale entries passed over on the way
 * are removed, so a later Back does not try them again; when every entry in that
 * direction is stale they are all removed and the target is null.
 */
export function traverseNavigationHistory(
  state: NavigationHistoryState,
  direction: NavigationDirection,
  isAvailable: (place: NavigationPlace) => boolean,
): NavigationTraversal {
  if (state.index < 0) {
    return { state, target: null };
  }
  const step = direction === "back" ? -1 : 1;
  let candidate = state.index + step;
  while (candidate >= 0 && candidate < state.entries.length) {
    const place = state.entries[candidate];
    if (place && isAvailable(place)) {
      break;
    }
    candidate += step;
  }

  const found = candidate >= 0 && candidate < state.entries.length;
  if (direction === "back") {
    // Drop the stale run strictly between the target and the current entry.
    const start = found ? candidate + 1 : 0;
    const entries = [...state.entries.slice(0, start), ...state.entries.slice(state.index)];
    const index = found ? candidate : 0;
    return {
      state: { entries, index },
      target: found ? (entries[index] ?? null) : null,
    };
  }
  const end = found ? candidate : state.entries.length;
  const entries = [...state.entries.slice(0, state.index + 1), ...state.entries.slice(end)];
  const index = found ? state.index + 1 : state.index;
  return {
    state: { entries, index },
    target: found ? (entries[index] ?? null) : null,
  };
}

const SCREEN_PREFIXES = ["/settings/", "/sessions", "/schedules"] as const;

function isScreenPathname(pathname: string): boolean {
  if (/^\/h\/[^/]+\/plugin\//.test(pathname)) return true;
  return SCREEN_PREFIXES.some(
    (prefix) =>
      pathname === prefix || pathname.startsWith(prefix.endsWith("/") ? prefix : `${prefix}/`),
  );
}

function parseSettingsHostServerId(pathname: string): string | null {
  const match = pathname.match(/^\/settings\/(?:device-)?hosts\/([^/]+)(?:\/|$)/);
  if (!match?.[1]) return null;
  try {
    return decodeURIComponent(match[1]);
  } catch {
    return match[1];
  }
}

/**
 * Maps the current route to a history place. Routes that only redirect or bootstrap
 * (`/`, `/welcome`, `/new`, open project, the host index, agent links) are not
 * places, so startup restore and redirects never add entries of their own.
 */
export function resolveNavigationPlace(input: {
  pathname: string;
  focusedTabId: string | null;
  /** On wide layouts `/settings` redirects to a section; on compact it is the list. */
  isCompact: boolean;
}): NavigationPlace | null {
  const pathname =
    input.pathname.length > 1 && input.pathname.endsWith("/")
      ? input.pathname.slice(0, -1)
      : input.pathname;
  const workspace = parseHostWorkspaceRouteFromPathname(pathname);
  if (workspace) {
    return {
      kind: "workspace",
      serverId: workspace.serverId,
      workspaceId: workspace.workspaceId,
      tabId: input.focusedTabId,
    };
  }
  if (pathname === "/settings") {
    return input.isCompact ? { kind: "screen", pathname, serverId: null } : null;
  }
  if (!isScreenPathname(pathname)) {
    return null;
  }
  return {
    kind: "screen",
    pathname,
    serverId: parseServerIdFromPathname(pathname) ?? parseSettingsHostServerId(pathname),
  };
}
