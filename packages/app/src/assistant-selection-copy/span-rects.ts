// Native measurement of a reply's span: asks the text view where the span's line boxes are, and
// turns them into positions relative to the message row. Placement is shared with web
// (`reaction-placement.ts`). Anything that cannot be measured yields no rects, and callers keep
// their under-the-reply fallback.

import { useEffect, useRef, useState, type RefObject } from "react";
import type { View } from "react-native";
import type { EnrichedMarkdownTextInstance, SpanLineRect } from "react-native-enriched-markdown";
import { stripInlineMarkdown } from "./quote";
import type { AnchorRect } from "./reaction-placement";

/** A span to place: `key` names it in the result, `quote` and `occurrence` locate it in the reply. */
export interface SpanAnchor {
  key: string;
  quote: string;
  occurrence: number;
}

/** Native line boxes as positions relative to `origin`, empty boxes dropped. */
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
      lineRight: line.lineRight === undefined ? undefined : line.lineRight - origin.x,
    }));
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
    const measure = async () => {
      const lines = await Promise.all(
        anchors.map((anchor) =>
          // The text view matches rendered text; strip the Markdown a quote taken on web carries.
          handle.getSpanRects(stripInlineMarkdown(anchor.quote), anchor.occurrence),
        ),
      );
      const hostOffset = await handle.measureSpanHostLayout(view);
      if (current !== generation.current) return;
      const next: Record<string, AnchorRect[]> = {};
      if (hostOffset) {
        anchors.forEach((anchor, index) => {
          const boxes = relativeLineRects(lines[index] ?? [], {
            x: -hostOffset.x,
            y: -hostOffset.y,
          });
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
