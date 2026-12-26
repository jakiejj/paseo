import { resolveReaderMovement, type TimelineScrollSample } from "@/composer/auto-hide/model";
import type { StreamItem, UserMessageItem } from "@/types/stream";

/** How long the pinned prompt stays solid after the reader stops scrolling. */
export const PINNED_PROMPT_SOLID_MS = 1500;

/** How long a prompt stays tinted after a jump to it. */
export const PROMPT_LANDING_MS = 1200;

/**
 * A prompt is pinned once its row starts this close to the top edge, as its first line goes under
 * the bar. The first row rests at least 32 below the edge, so the start of a chat never pins its
 * first prompt over itself.
 */
export const PINNED_PROMPT_LINE_PX = 30;

/** Room for the closed bar and a gap under it. A jump lands this far down, clear of the bar. */
export const PINNED_PROMPT_CLEARANCE_PX = 62;

/**
 * Finds the last row that starts above `line`, in a list that knows its row tops, walking from a
 * row near it. `line` shares the row tops' coordinates.
 */
export function findLastRowAbove(input: {
  rows: readonly { id: string }[];
  startIndex: number;
  topOf: (index: number) => number | undefined;
  line: number;
}): string | null {
  const { rows, topOf, line } = input;
  const isAbove = (index: number) => {
    const top = topOf(index);
    return top !== undefined && top < line;
  };
  let index = input.startIndex;
  while (index >= 0 && !isAbove(index)) index -= 1;
  while (index + 1 < rows.length && isAbove(index + 1)) index += 1;
  return rows[index]?.id ?? null;
}

/** Answers "which prompt is at or above this row" without walking a long turn on every scroll. */
export interface PromptRows {
  /** Each row's prompt, or null for a row above the first one. */
  promptByRowId: ReadonlyMap<string, UserMessageItem | null>;
  lastPrompt: UserMessageItem | null;
}

export function indexPromptRows(rows: readonly StreamItem[]): PromptRows {
  const promptByRowId = new Map<string, UserMessageItem | null>();
  let lastPrompt: UserMessageItem | null = null;
  for (const row of rows) {
    if (row.kind === "user_message") lastPrompt = row;
    promptByRowId.set(row.id, lastPrompt);
  }
  return { promptByRowId, lastPrompt };
}

/**
 * The last prompt that has gone under the top edge, whether or not a later one is on screen.
 * Undefined when the row has left the timeline: the viewport reports another one next.
 */
export function resolvePinnedPrompt(input: {
  history: PromptRows;
  liveHead: PromptRows;
  topRowId: string | null;
}): UserMessageItem | null | undefined {
  const { history, liveHead, topRowId } = input;
  if (topRowId === null) return null;
  const inLiveHead = liveHead.promptByRowId.get(topRowId);
  if (inLiveHead === undefined) return history.promptByRowId.get(topRowId);
  return inLiveHead ?? history.lastPrompt;
}

export interface PinnedPromptController {
  subscribe: (listener: () => void) => () => void;
  /** The prompt the reader is under, or null with none above. */
  get: () => UserMessageItem | null;
  /** The reader has left the bar alone, so it lets the timeline show through. */
  isDimmed: () => boolean;
  setPrompt: (prompt: UserMessageItem | null) => void;
  noteScroll: (sample: TimelineScrollSample) => void;
  /** Hover, keyboard focus or an open prompt keeps it solid. */
  setHeld: (held: boolean) => void;
  /** Marks the prompt a jump goes to. */
  land: (messageId: string) => void;
  landedId: () => string | null;
  dispose: () => void;
}

/**
 * Keeps the prompt up, solid while the reader scrolls and dimmed once they stop. Output that
 * scrolls the timeline while it follows the end is not the reader scrolling, so it stays dimmed.
 */
export function createPinnedPromptController(): PinnedPromptController {
  const listeners = new Set<() => void>();
  let prompt: UserMessageItem | null = null;
  let held = false;
  let dimmed = true;
  let dimTimer: ReturnType<typeof setTimeout> | null = null;
  let landed: string | null = null;
  let landingTimer: ReturnType<typeof setTimeout> | null = null;
  let last: { offsetY: number; endDistance: number } | null = null;

  const notify = () => {
    for (const listener of listeners) listener();
  };
  const setLanded = (messageId: string | null) => {
    if (landingTimer !== null) clearTimeout(landingTimer);
    landingTimer = null;
    landed = messageId;
    notify();
  };
  const setDimmed = (next: boolean) => {
    if (dimmed === next) return;
    dimmed = next;
    notify();
  };
  const clearDimTimer = () => {
    if (dimTimer !== null) clearTimeout(dimTimer);
    dimTimer = null;
  };
  const solidify = () => {
    clearDimTimer();
    if (!held) dimTimer = setTimeout(() => setDimmed(true), PINNED_PROMPT_SOLID_MS);
    setDimmed(false);
  };

  return {
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    get: () => prompt,
    isDimmed: () => dimmed,
    setPrompt(next) {
      if (prompt === next) return;
      prompt = next;
      notify();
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
      if (movement !== 0) solidify();
    },
    setHeld(next) {
      if (held === next) return;
      held = next;
      solidify();
    },
    land(messageId) {
      setLanded(messageId);
      landingTimer = setTimeout(() => setLanded(null), PROMPT_LANDING_MS);
    },
    landedId: () => landed,
    dispose() {
      if (landingTimer !== null) clearTimeout(landingTimer);
      landed = null;
      clearDimTimer();
      dimmed = true;
      held = false;
    },
  };
}
