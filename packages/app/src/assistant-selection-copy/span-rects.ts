// Native placement of a reply's span: asks the text view where the span's line boxes are, and
// turns them into positions relative to the message row. Web measures the DOM instead
// (`reaction-anchor.web.ts`). Anything that cannot be measured yields no rects, and callers keep
// their under-the-reply fallback.

import { useEffect, useRef, useState, type RefObject } from "react";
import type { View } from "react-native";
import type { EnrichedMarkdownTextInstance, SpanLineRect } from "react-native-enriched-markdown";
import type {
  AnchoredReactionGroup,
  AnchoredReactions,
  AnchorRect,
} from "@/components/assistant-reaction-anchors";
import type { ReplyReaction } from "@/types/stream";
import { locateQuoteSpan, nativeReplyText, type QuoteSpan } from "./quote";

// Room between a span's last character and what is placed after it: a reaction's chips or a quote's input.
export const ANCHOR_GAP = 4;

/** A span to place: `key` names it in the result, `quote` and `occurrence` locate it in the reply. */
export interface SpanAnchor {
  key: string;
  quote: string;
  occurrence: number;
}

/** The span's offsets in the reply's native text, or null when the reply has no such match. */
export function nativeSpanOffsets(
  markdown: string,
  quote: string,
  occurrence: number,
): QuoteSpan | null {
  return locateQuoteSpan(nativeReplyText(markdown), quote, occurrence);
}

/** Native line boxes (window coordinates) as positions relative to `origin`, empty boxes dropped. */
export function relativeLineRects(
  lines: readonly SpanLineRect[],
  origin: { x: number; y: number },
): AnchorRect[] {
  return lines
    .filter((line) => line.width > 0 && line.height > 0)
    .map((line) => ({
      left: line.x - origin.x,
      top: line.y - origin.y,
      width: line.width,
      height: line.height,
    }));
}

/** The line a chip or a quote's input follows: the lowest, then the furthest right. */
export function lastAnchorLine(lines: readonly AnchorRect[]): AnchorRect | undefined {
  let last: AnchorRect | undefined;
  for (const line of lines) {
    const right = line.left + line.width;
    if (
      !last ||
      line.top + line.height > last.top + last.height ||
      (line.top + line.height === last.top + last.height && right > last.left + last.width)
    ) {
      last = line;
    }
  }
  return last;
}

function measureWindow(view: View): Promise<{ x: number; y: number } | null> {
  return new Promise((resolve) => {
    view.measureInWindow((x, y) => resolve({ x, y }));
  });
}

/**
 * The line boxes of each anchor's span, keyed by `SpanAnchor.key`, relative to `container`. An
 * anchor is absent when its span is not found, the text view has not laid it out yet, or a call
 * fails. Measures when the anchors, the reply text, or `layoutKey` (the row's size) change; the
 * result is stable across scrolling and keyboard changes because it is relative to the row.
 */
export function useSpanRects(
  container: RefObject<View | null>,
  text: RefObject<EnrichedMarkdownTextInstance | null>,
  markdown: string,
  anchors: readonly SpanAnchor[],
  layoutKey: string,
): Readonly<Record<string, AnchorRect[]>> {
  const [rects, setRects] = useState<Readonly<Record<string, AnchorRect[]>>>({});
  const generation = useRef(0);

  useEffect(() => {
    const current = ++generation.current;
    const handle = text.current;
    const view = container.current;
    if (!handle || !view || anchors.length === 0) {
      setRects({});
      return;
    }
    const spans = anchors.map((anchor) =>
      nativeSpanOffsets(markdown, anchor.quote, anchor.occurrence),
    );
    const measure = async () => {
      const lines = await Promise.all(
        spans.map((span) =>
          span ? handle.getSpanRects(span.start, span.end) : Promise.resolve<SpanLineRect[]>([]),
        ),
      );
      const origin = await measureWindow(view);
      if (current !== generation.current) return;
      const next: Record<string, AnchorRect[]> = {};
      if (origin) {
        anchors.forEach((anchor, index) => {
          const boxes = relativeLineRects(lines[index] ?? [], origin);
          if (boxes.length > 0) next[anchor.key] = boxes;
        });
      }
      setRects(next);
    };
    void measure();
  }, [anchors, container, layoutKey, markdown, text]);

  useEffect(
    () => () => {
      generation.current += 1;
    },
    [],
  );

  return rects;
}

/**
 * Where a box `width` wide goes after `line` in a row `rowWidth` wide: just after the line, pulled
 * in when it would overhang the row's right edge.
 */
export function placeAfterLine(
  line: AnchorRect,
  rowWidth: number,
  width: number,
): { left: number; top: number; width: number } {
  const boxWidth = Math.min(width, rowWidth);
  const left = Math.max(0, Math.min(line.left + line.width + ANCHOR_GAP, rowWidth - boxWidth));
  return { left, top: line.top, width: boxWidth };
}

/** The key a reaction's span is placed under: its occurrence and its quote. */
export function anchorKey(occurrence: number, quote: string): string {
  return `${occurrence}\u0000${quote}`;
}

/** Places each reaction on its span in `rects`; a reaction without measured rects stays unplaced. */
export function placeReactions(
  reactions: readonly ReplyReaction[] | undefined,
  rects: Readonly<Record<string, AnchorRect[]>>,
): AnchoredReactions {
  const groups = new Map<string, AnchoredReactionGroup>();
  const unplaced: ReplyReaction[] = [];
  for (const reaction of reactions ?? []) {
    const anchor = reaction.anchor;
    const key = anchor ? anchorKey(anchor.occurrence, anchor.quote) : undefined;
    const lines = key ? rects[key] : undefined;
    const last = lines ? lastAnchorLine(lines) : undefined;
    if (!key || !lines || !last) {
      unplaced.push(reaction);
      continue;
    }
    let group = groups.get(key);
    if (!group) {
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
  return { groups: [...groups.values()], unplaced };
}
