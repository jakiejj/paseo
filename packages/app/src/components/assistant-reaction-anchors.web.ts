// Web: finds each reaction's quoted span in the rendered reply and places its chips after the
// span's last line. Layout runs when the reply's text changes and when the reply resizes, never per
// frame: a resize observer on the reply is the only other trigger.

import { useCallback, useEffect, useLayoutEffect, useState, type RefObject } from "react";
import type { View } from "react-native";
import { locateQuoteRange } from "@/assistant-selection-copy/reaction-anchor.web";
import type { ReplyReaction } from "@/types/stream";
import type {
  AnchorRect,
  AnchoredReactionGroup,
  AnchoredReactions,
} from "./assistant-reaction-anchors";

export type {
  AnchoredReactionGroup,
  AnchoredReactions,
  AnchorRect,
} from "./assistant-reaction-anchors";

// Room between the span's last character and its first chip.
const CHIP_GAP = 4;

function lineBoxes(range: Range): DOMRect[] {
  return Array.from(range.getClientRects()).filter((rect) => rect.width > 0 && rect.height > 0);
}

/** The line box a chip follows: the lowest, then the furthest right. */
function lastLine(lines: readonly DOMRect[]): DOMRect | undefined {
  let last: DOMRect | undefined;
  for (const line of lines) {
    if (
      !last ||
      line.bottom > last.bottom ||
      (line.bottom === last.bottom && line.right > last.right)
    ) {
      last = line;
    }
  }
  return last;
}

function measure(el: HTMLElement, reactions: readonly ReplyReaction[]): AnchoredReactions {
  const base = el.getBoundingClientRect();
  const groups = new Map<string, AnchoredReactionGroup>();
  const missing = new Set<string>();
  const unplaced: ReplyReaction[] = [];
  for (const reaction of reactions) {
    const anchor = reaction.anchor;
    if (!anchor) {
      unplaced.push(reaction);
      continue;
    }
    const key = `${anchor.occurrence}\u0000${anchor.quote}`;
    if (missing.has(key)) {
      unplaced.push(reaction);
      continue;
    }
    let group = groups.get(key);
    if (!group) {
      const range = locateQuoteRange(el, anchor.quote, anchor.occurrence);
      const lines = range ? lineBoxes(range) : [];
      const last = lastLine(lines);
      if (!last) {
        missing.add(key);
        unplaced.push(reaction);
        continue;
      }
      const highlights: AnchorRect[] = lines.map((line) => ({
        left: line.left - base.left,
        top: line.top - base.top,
        width: line.width,
        height: line.height,
      }));
      group = {
        key,
        left: last.right - base.left + CHIP_GAP,
        top: last.top - base.top,
        emojis: [],
        highlights,
      };
      groups.set(key, group);
    }
    if (!group.emojis.includes(reaction.emoji)) group.emojis.push(reaction.emoji);
  }
  return { groups: [...groups.values()], unplaced };
}

export function useAnchoredReactions(
  containerRef: RefObject<View | null>,
  reactions: readonly ReplyReaction[] | undefined,
  contentKey: string,
): AnchoredReactions {
  const [layout, setLayout] = useState<AnchoredReactions | null>(null);

  const place = useCallback(() => {
    const el = containerRef.current as unknown as HTMLElement | null;
    if (!el) return;
    setLayout(measure(el, reactions ?? []));
  }, [containerRef, reactions]);

  // Before the first layout the chips sit in the row, so nothing moves once the spans are found.
  useLayoutEffect(() => {
    place();
  }, [place, contentKey]);

  useEffect(() => {
    const el = containerRef.current as unknown as HTMLElement | null;
    if (!el || typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(() => place());
    observer.observe(el);
    return () => observer.disconnect();
  }, [containerRef, place]);

  if (layout) return layout;
  return { groups: [], unplaced: reactions ? [...reactions] : [] };
}
