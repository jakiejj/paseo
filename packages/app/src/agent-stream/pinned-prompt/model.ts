import { resolveReaderMovement, type TimelineScrollSample } from "@/composer/auto-hide/model";
import type { StreamItem, UserMessageItem } from "@/types/stream";

/** How long the pinned prompt stays after the reader stops scrolling. */
export const PINNED_PROMPT_LINGER_MS = 1500;

/** How long a prompt stays tinted after a jump to it. */
export const PROMPT_LANDING_MS = 1200;

// A row must keep this much on screen to count as visible, as the web reading line does.
const VISIBLE_ROW_MIN_PX = 8;

/** The first and last timeline rows on screen. */
export interface VisibleRows {
  first: string;
  last: string;
}

/**
 * Finds the rows on screen in a list that knows its row tops, walking from a row at or above the
 * viewport. `viewportTop` and `viewportBottom` share the row tops' coordinates.
 */
export function findVisibleRows(input: {
  rows: readonly { id: string }[];
  startIndex: number;
  topOf: (index: number) => number | undefined;
  viewportTop: number;
  viewportBottom: number;
}): VisibleRows | null {
  const { rows, topOf, viewportTop, viewportBottom } = input;
  let first = input.startIndex;
  while (first + 1 < rows.length) {
    const bottom = topOf(first + 1);
    if (bottom === undefined || bottom > viewportTop + VISIBLE_ROW_MIN_PX) break;
    first += 1;
  }
  let last = first;
  while (last + 1 < rows.length) {
    const top = topOf(last + 1);
    if (top === undefined || top >= viewportBottom) break;
    last += 1;
  }
  const firstRow = rows[first];
  const lastRow = rows[last];
  return firstRow && lastRow ? { first: firstRow.id, last: lastRow.id } : null;
}

/** Answers "which prompt is at or above this row" without walking a long turn on every scroll. */
export interface PromptRows {
  indexOf: (rowId: string) => number | undefined;
  promptAtOrBefore: (index: number) => UserMessageItem | null;
  length: number;
}

export function indexPromptRows(rows: readonly StreamItem[]): PromptRows {
  const indexById = new Map<string, number>();
  const prompts: (UserMessageItem | null)[] = [];
  let latest: UserMessageItem | null = null;
  rows.forEach((row, index) => {
    if (row.kind === "user_message") latest = row;
    indexById.set(row.id, index);
    prompts.push(latest);
  });
  return {
    indexOf: (rowId) => indexById.get(rowId),
    promptAtOrBefore: (index) => prompts[index] ?? null,
    length: rows.length,
  };
}

/** The last prompt above the viewport, or null while any prompt is on screen. */
export function resolvePinnedPrompt(input: {
  history: PromptRows;
  liveHead: PromptRows;
  visible: VisibleRows | null;
}): UserMessageItem | null {
  const { history, liveHead, visible } = input;
  if (!visible) return null;
  const locate = (rowId: string) => {
    const historyIndex = history.indexOf(rowId);
    if (historyIndex !== undefined) return historyIndex;
    const liveIndex = liveHead.indexOf(rowId);
    return liveIndex === undefined ? undefined : history.length + liveIndex;
  };
  const promptAt = (index: number) =>
    (index >= history.length ? liveHead.promptAtOrBefore(index - history.length) : null) ??
    history.promptAtOrBefore(Math.min(index, history.length - 1));
  const first = locate(visible.first);
  const last = locate(visible.last);
  if (first === undefined || last === undefined || first === 0) return null;
  const above = promptAt(first - 1);
  // A prompt on screen is a later one than the prompt above the first visible row.
  return above !== null && promptAt(last)?.id === above.id ? above : null;
}

export interface PinnedPromptController {
  subscribe: (listener: () => void) => () => void;
  /** The prompt to show now, or null. */
  get: () => UserMessageItem | null;
  setPrompt: (prompt: UserMessageItem | null) => void;
  noteScroll: (sample: TimelineScrollSample) => void;
  /** Hover, keyboard focus or an open prompt keeps it on screen. */
  setHeld: (held: boolean) => void;
  /** Marks the prompt a jump goes to. */
  land: (messageId: string) => void;
  landedId: () => string | null;
  dispose: () => void;
}

/**
 * Shows the prompt while the reader scrolls and hides it once they stop. Output that scrolls the
 * timeline while it follows the end is not the reader scrolling, so it shows nothing.
 */
export function createPinnedPromptController(): PinnedPromptController {
  const listeners = new Set<() => void>();
  let prompt: UserMessageItem | null = null;
  let awake = false;
  let held = false;
  let shown: UserMessageItem | null = null;
  let timer: ReturnType<typeof setTimeout> | null = null;
  let landed: string | null = null;
  let landingTimer: ReturnType<typeof setTimeout> | null = null;
  let last: { offsetY: number; endDistance: number } | null = null;

  const notify = () => {
    for (const listener of listeners) listener();
  };
  const publish = () => {
    const next = awake ? prompt : null;
    if (next === shown) return;
    shown = next;
    notify();
  };
  const setLanded = (messageId: string | null) => {
    if (landingTimer !== null) clearTimeout(landingTimer);
    landingTimer = null;
    landed = messageId;
    notify();
  };
  const clearTimer = () => {
    if (timer !== null) clearTimeout(timer);
    timer = null;
  };
  const restartTimer = () => {
    clearTimer();
    if (!awake || held) return;
    timer = setTimeout(() => {
      timer = null;
      awake = false;
      publish();
    }, PINNED_PROMPT_LINGER_MS);
  };

  return {
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    get: () => shown,
    setPrompt(next) {
      prompt = next;
      publish();
    },
    noteScroll(sample) {
      const endDistance = sample.contentHeight - sample.viewportHeight - sample.offsetY;
      const previous = last;
      last = { offsetY: sample.offsetY, endDistance };
      if (!previous) return;
      const movement = resolveReaderMovement({
        offsetDelta: sample.offsetY - previous.offsetY,
        endDistanceDelta: endDistance - previous.endDistance,
      });
      if (movement === 0) return;
      awake = true;
      restartTimer();
      publish();
    },
    setHeld(next) {
      if (held === next) return;
      held = next;
      restartTimer();
    },
    land(messageId) {
      setLanded(messageId);
      landingTimer = setTimeout(() => setLanded(null), PROMPT_LANDING_MS);
    },
    landedId: () => landed,
    dispose() {
      if (landingTimer !== null) clearTimeout(landingTimer);
      landed = null;
      clearTimer();
      awake = false;
      held = false;
    },
  };
}
