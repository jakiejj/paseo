// Where a reply's reaction chips go, on every platform: after the last line of the span they quote,
// with the span's line boxes underlined. Each platform only measures the span's line boxes: web in
// the DOM (`components/assistant-reaction-anchors.web.ts`), native through the text view
// (`span-rects.ts`).

import type { ReplyReaction } from "@/types/stream";

// Room between a span's last character and what is placed after it: a reaction's chips or a quote's input.
export const ANCHOR_GAP = 4;

export interface AnchorRect {
  left: number;
  top: number;
  width: number;
  height: number;
  /** Native only: where the painted text of the box's line ends. */
  lineRight?: number;
}

/** The chips of one quoted span, and the span's line boxes. Positions are relative to the reply. */
export interface AnchoredReactionGroup {
  key: string;
  /** Just after the span's last line. */
  left: number;
  top: number;
  emojis: string[];
  highlights: AnchorRect[];
}

export interface AnchoredReactions {
  groups: AnchoredReactionGroup[];
  /** Reactions drawn in the chip row under the reply. */
  unplaced: ReplyReaction[];
}

/** The key a reaction's span is placed under: its occurrence and its quote. */
export function anchorKey(occurrence: number, quote: string): string {
  return `${occurrence}\u0000${quote}`;
}

/** The line a chip or a quote's input follows: the lowest, then the furthest right. */
export function lastAnchorLine(lines: readonly AnchorRect[]): AnchorRect | undefined {
  let last: AnchorRect | undefined;
  for (const line of lines) {
    const bottom = line.top + line.height;
    const right = line.left + line.width;
    if (
      !last ||
      bottom > last.top + last.height ||
      (bottom === last.top + last.height && right > last.left + last.width)
    ) {
      last = line;
    }
  }
  return last;
}

/** Line boxes of a span relative to the reply; empty or undefined when the span is not found. */
export type MeasureSpan = (
  quote: string,
  occurrence: number,
  key: string,
) => readonly AnchorRect[] | undefined;

/**
 * Keeps a group from running past the reply's right edge: `right` is the edge, `groupWidth` the
 * width of a group of `count` chips. Native passes it; a phone has no margin past the reply.
 */
export interface ReactionBounds {
  right: number;
  groupWidth: (count: number) => number;
}

/**
 * Places each anchored reaction after the last line of its span. Reactions on the same span share
 * one group: one row of chips and one underline per line. A reaction without an anchor, or whose
 * span cannot be measured, stays in the row under the reply.
 */
export function anchorReactions(
  reactions: readonly ReplyReaction[] | undefined,
  measure: MeasureSpan,
  bounds?: ReactionBounds,
): AnchoredReactions {
  const groups = new Map<string, AnchoredReactionGroup>();
  const missing = new Set<string>();
  const unplaced: ReplyReaction[] = [];
  for (const reaction of reactions ?? []) {
    const anchor = reaction.anchor;
    if (!anchor) {
      unplaced.push(reaction);
      continue;
    }
    const key = anchorKey(anchor.occurrence, anchor.quote);
    if (missing.has(key)) {
      unplaced.push(reaction);
      continue;
    }
    let group = groups.get(key);
    if (!group) {
      const lines = (measure(anchor.quote, anchor.occurrence, key) ?? []).filter(
        (line) => line.width > 0 && line.height > 0,
      );
      const last = lastAnchorLine(lines);
      if (!last) {
        missing.add(key);
        unplaced.push(reaction);
        continue;
      }
      group = {
        key,
        left: last.left + last.width + ANCHOR_GAP,
        top: last.top,
        emojis: [],
        highlights: lines,
      };
      groups.set(key, group);
    }
    if (!group.emojis.includes(reaction.emoji)) group.emojis.push(reaction.emoji);
  }
  const placed = [...groups.values()];
  if (bounds) {
    for (const group of placed) {
      const maxLeft = bounds.right - bounds.groupWidth(group.emojis.length);
      group.left = Math.max(0, Math.min(group.left, maxLeft));
    }
  }
  return { groups: placed, unplaced };
}
